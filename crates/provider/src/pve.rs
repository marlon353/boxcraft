//! A second kind of remote host: a node that answers `pvesh`, the command line of Proxmox VE.
//!
//! BoxCraft is not installed on such a node. Over the user's own SSH configuration it runs the
//! node's documented command with JSON output and reads the answer as untrusted input.
//!
//! Written from the published documentation only, version 9.3.1 of 2026-11-25: the `pvesh(1)` and
//! `qm(1)` manual pages and the API viewer's descriptions of `GET /version`, `GET /nodes`,
//! `GET /nodes/{node}/qemu`, `GET /nodes/{node}/qemu/{vmid}/status/current` and
//! `POST /nodes/{node}/qemu/{vmid}/status/{start,shutdown,stop,reset,suspend,resume}`
//! (<https://pve.proxmox.com/pve-docs/>). No source code was read. It has not been run against a
//! real node: every test here uses JSON written by hand from those field descriptions.
use crate::{
    Destination, Error, Failure, MAX_REPLY, Power, RemoteControl, RemoteError, TIMEOUT, capture_stderr, classify,
    collected, exited,
};
use serde::Serialize;
use serde_json::Value;
use std::{
    fmt,
    io::Read,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    str::FromStr,
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

/// What this slice does not do, for the CLI's host report and the desktop page.
pub const NOT_OFFERED: &[&str] = &[
    "containers",
    "consoles and displays",
    "storage",
    "snapshots",
    "creating or deleting machines",
    "clusters with several nodes",
    "API tokens and HTTPS",
];

const MAX_MACHINES: usize = 1024;
const MAX_NAME: usize = 255;

/// A VM number as the documentation bounds it: 100 to 999999999.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct VmId(u32);

impl VmId {
    const MIN: u64 = 100;
    const MAX: u64 = 999_999_999;

    fn new(value: u64) -> Option<Self> {
        (Self::MIN..=Self::MAX).contains(&value).then(|| u32::try_from(value).ok().map(Self)).flatten()
    }
}

impl fmt::Display for VmId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl FromStr for VmId {
    type Err = &'static str;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        // Digits only: no sign, space or leading zero can reach the remote command.
        let plain = value.len() <= 9 && !value.starts_with('0') && value.bytes().all(|c| c.is_ascii_digit());
        plain
            .then(|| value.parse().ok().and_then(Self::new))
            .flatten()
            .ok_or("Supply a VM number from 100 to 999999999.")
    }
}

/// A node name stricter than any host name needs: letters, digits and inner hyphens, 63 at most.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NodeName(String);

impl NodeName {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for NodeName {
    type Err = &'static str;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        let edge = |c: Option<u8>| c.is_some_and(|c| c.is_ascii_alphanumeric());
        let bytes = value.as_bytes();
        if bytes.len() <= 63
            && edge(bytes.first().copied())
            && edge(bytes.last().copied())
            && bytes.iter().all(|c| c.is_ascii_alphanumeric() || *c == b'-')
        {
            Ok(Self(value.to_owned()))
        } else {
            Err("The node reported a name BoxCraft does not accept: letters, digits and inner hyphens only.")
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Running,
    Paused,
    Off,
}

impl State {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Paused => "paused",
            Self::Off => "off",
        }
    }
}

/// One VM as the node lists it. A member the node did not send, or sent in a form this code
/// does not recognise, is `None`: nothing is filled in.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct NodeMachine {
    pub id: VmId,
    pub name: Option<String>,
    pub state: Option<State>,
    pub cpus: Option<u32>,
    pub memory_mib: Option<u64>,
    pub template: bool,
    /// The node's configuration lock, such as `backup`. `unrecognized` stands for text this code
    /// would not show; a lock is never dropped, because it withholds the desktop's controls.
    pub lock: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct NodeVersion {
    pub version: String,
    pub release: Option<String>,
}

fn json(bytes: &[u8]) -> Result<Value, Error> {
    serde_json::from_slice(bytes).map_err(|_| "The node's answer is not valid JSON.".into())
}

// Perl-style JSON may spell a number as a string, and a boolean as 0 or 1.
fn integer(value: Option<&Value>) -> Option<u64> {
    match value? {
        Value::Number(number) => number
            .as_u64()
            .or_else(|| number.as_f64().filter(|f| f.fract() == 0. && (0. ..=9e15).contains(f)).map(|f| f as u64)),
        Value::String(text) if text.len() <= 20 && !text.is_empty() && text.bytes().all(|c| c.is_ascii_digit()) => {
            text.parse().ok()
        }
        _ => None,
    }
}

fn flag(value: Option<&Value>) -> bool {
    match value {
        Some(Value::Bool(set)) => *set,
        other => integer(other) == Some(1),
    }
}

fn label(value: Option<&Value>, max: usize) -> Option<String> {
    let text = value?.as_str()?;
    (!text.is_empty() && text.len() <= max && !text.chars().any(char::is_control)).then(|| text.to_owned())
}

fn token(value: Option<&Value>) -> Option<String> {
    let text = value?.as_str()?;
    let plain = |c: u8| c.is_ascii_alphanumeric() || b".-_+~".contains(&c);
    (!text.is_empty() && text.len() <= 64 && text.bytes().all(plain)).then(|| text.to_owned())
}

pub fn parse_version(bytes: &[u8]) -> Result<NodeVersion, Error> {
    let value = json(bytes)?;
    let version = token(value.get("version")).ok_or("The node's answer has no usable version.")?;
    Ok(NodeVersion { version, release: token(value.get("release")) })
}

/// The one node of a standalone host. A cluster is refused, not guessed at: `pvesh` forwards a
/// request to whichever member is named, and choosing among them is not part of this slice.
pub fn parse_single_node(bytes: &[u8]) -> Result<NodeName, Error> {
    let value = json(bytes)?;
    let nodes = value.as_array().ok_or("The node's answer is not a list of nodes.")?;
    match nodes.as_slice() {
        [] => Err("The host lists no node.".into()),
        [node] => Ok(node.get("node").and_then(Value::as_str).ok_or("The host's node has no name.")?.parse()?),
        _ => Err("This host belongs to a cluster with several nodes, which BoxCraft does not offer yet.".into()),
    }
}

fn machine(value: &Value) -> Result<NodeMachine, Error> {
    let id = integer(value.get("vmid")).and_then(VmId::new).ok_or("The node listed a VM without a valid number.")?;
    let state = match (value.get("status").and_then(Value::as_str), value.get("qmpstatus").and_then(Value::as_str)) {
        (Some("stopped"), _) => Some(State::Off),
        // `status: "running"` covers both running and paused VMs in Proxmox VE; without `qmpstatus`
        // the list cannot distinguish them, so leave the state absent rather than guessing running.
        (Some("running"), Some("running")) => Some(State::Running),
        (Some("running"), Some("paused")) => Some(State::Paused),
        _ => None,
    };
    let lock = value.get("lock").filter(|lock| !lock.is_null()).map(|lock| {
        let known = lock.as_str().filter(|text| {
            !text.is_empty() && text.len() <= 32 && text.bytes().all(|c| c.is_ascii_lowercase() || c == b'-')
        });
        known.unwrap_or("unrecognized").to_owned()
    });
    Ok(NodeMachine {
        id,
        name: label(value.get("name"), MAX_NAME),
        state,
        cpus: integer(value.get("cpus")).filter(|n| (1..=8192).contains(n)).and_then(|n| u32::try_from(n).ok()),
        memory_mib: integer(value.get("maxmem")).map(|bytes| bytes / (1024 * 1024)).filter(|mib| *mib > 0),
        template: flag(value.get("template")),
        lock,
    })
}

pub fn parse_list(bytes: &[u8]) -> Result<Vec<NodeMachine>, Error> {
    let value = json(bytes)?;
    let items = value.as_array().ok_or("The node's answer is not a list of VMs.")?;
    if items.len() > MAX_MACHINES {
        return Err("The node lists more VMs than BoxCraft reads from one host.".into());
    }
    let mut machines = items.iter().map(machine).collect::<Result<Vec<_>, _>>()?;
    machines.sort_by_key(|machine| machine.id);
    if machines.windows(2).any(|pair| pair[0].id == pair[1].id) {
        return Err("The node listed the same VM number twice.".into());
    }
    Ok(machines)
}

pub fn parse_status(bytes: &[u8], id: VmId) -> Result<NodeMachine, Error> {
    let mut value = json(bytes)?;
    let fields = value.as_object_mut().ok_or("The node's answer is not a VM status.")?;
    match fields.get("vmid") {
        // The documentation lists the number as always present. An answer without it is still
        // the answer to this request's path.
        None => drop(fields.insert("vmid".into(), id.0.into())),
        Some(found) if integer(Some(found)) == Some(u64::from(id.0)) => {}
        Some(_) => return Err("The node returned state for another VM.".into()),
    }
    machine(&value)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NodePower {
    Start,
    Shutdown,
    Stop,
    Reset,
    Pause,
    Resume,
}

impl NodePower {
    /// The last segment of the documented status path. `suspend` without its to-disk option
    /// pauses the guest in memory.
    fn segment(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::Shutdown => "shutdown",
            Self::Stop => "stop",
            Self::Reset => "reset",
            Self::Pause => "suspend",
            Self::Resume => "resume",
        }
    }

    fn loses_work(self) -> bool {
        matches!(self, Self::Stop | Self::Reset)
    }
}

impl From<Power> for NodePower {
    fn from(power: Power) -> Self {
        match power {
            Power::Pause => Self::Pause,
            Power::Resume => Self::Resume,
            Power::Shutdown => Self::Shutdown,
            Power::Reset => Self::Reset,
            Power::Off => Self::Stop,
        }
    }
}

impl From<RemoteControl> for NodePower {
    fn from(control: RemoteControl) -> Self {
        match control {
            RemoteControl::Start => Self::Start,
            RemoteControl::Pause => Self::Pause,
            RemoteControl::Resume => Self::Resume,
            RemoteControl::Shutdown => Self::Shutdown,
        }
    }
}

fn get(path: String) -> [String; 5] {
    ["pvesh".into(), "get".into(), path, "--output-format".into(), "json".into()]
}

fn create(path: String) -> [String; 5] {
    ["pvesh".into(), "create".into(), path, "--output-format".into(), "json".into()]
}

fn power_path(node: &NodeName, id: VmId, power: NodePower) -> String {
    format!("/nodes/{}/qemu/{id}/status/{}", node.0, power.segment())
}

/// The SSH invocation of the BoxCraft provider, with a command in place of the subsystem.
///
/// OpenSSH joins the words after the destination with spaces and the account's shell on the far
/// side splits them again. So every word is checked to hold only letters, digits, `/` and `-`,
/// which no shell treats specially: there is nothing to quote and nothing a node can smuggle in.
fn ssh(destination: &Destination, ssh_config: Option<&Path>, remote: &[String]) -> Result<Command, Error> {
    let plain =
        |word: &String| !word.is_empty() && word.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'/' || c == b'-');
    if !remote.iter().all(plain) {
        return Err("Refusing to send a remote command with unexpected characters.".into());
    }
    let mut command = Command::new("ssh");
    if let Some(config) = ssh_config {
        command.arg("-F").arg(config);
    }
    command.args([
        "-T",
        "-oBatchMode=yes",
        "-oStrictHostKeyChecking=yes",
        "-oClearAllForwardings=yes",
        "-oForwardAgent=no",
        "-oForwardX11=no",
        "-oControlMaster=no",
        "-oControlPath=none",
        "-oPermitLocalCommand=no",
        "-oRemoteCommand=none",
        "-oConnectTimeout=10",
        "-oServerAliveInterval=10",
        "-oServerAliveCountMax=2",
        "--",
        destination.as_str(),
    ]);
    command.args(remote);
    Ok(command)
}

/// Run one command to its end and return its bounded output. Never retries. What SSH and the far
/// shell write to stderr is kept for diagnostics, not shown in the message.
fn run(command: &mut Command, destination: &str, timeout: Duration) -> Result<Vec<u8>, Error> {
    let timeout_message = "The SSH request timed out. Check VM status before retrying a control.";
    let deadline = Instant::now() + timeout;
    let mut child = command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
    let stderr = capture_stderr(child.stderr.take());
    let Some(stdout) = child.stdout.take() else {
        let _ = child.kill();
        let _ = child.wait();
        return Err("SSH output is not available.".into());
    };
    let (sender, receiver) = mpsc::sync_channel(1);
    let worker = thread::Builder::new().spawn(move || {
        let mut bytes = Vec::new();
        let read = stdout.take(MAX_REPLY as u64 + 1).read_to_end(&mut bytes).map(|_| bytes);
        let _ = sender.send(read.map_err(|error| error.to_string()));
    });
    let outcome = (|| -> Result<(Vec<u8>, std::process::ExitStatus), Error> {
        worker?;
        let bytes =
            receiver.recv_timeout(deadline.saturating_duration_since(Instant::now())).map_err(
                |error| match error {
                    mpsc::RecvTimeoutError::Timeout => timeout_message,
                    mpsc::RecvTimeoutError::Disconnected => "The SSH output reader failed.",
                },
            )??;
        if bytes.len() > MAX_REPLY {
            return Err("The node's answer exceeds the size limit.".into());
        }
        let status = exited(&mut child, deadline)?.ok_or(timeout_message)?;
        Ok((bytes, status))
    })();
    if outcome.is_err() {
        // Closing the connection cannot undo a command the node already accepted.
        let _ = child.kill();
        let _ = child.wait();
    }
    let (bytes, status) = outcome?;
    if !status.success() {
        let stderr = collected(&stderr);
        let failure = match classify(status.code(), &stderr) {
            Failure::NoSubsystem => Failure::Other,
            other => other,
        };
        let fallback = match failure {
            Failure::NoCommand => format!("{destination} has no pvesh command."),
            _ => format!("The pvesh command on {destination} failed."),
        };
        return Err(RemoteError::new(failure, destination, fallback, stderr).into());
    }
    Ok(bytes)
}

/// A host that answered `pvesh get /version` and lists exactly one node.
#[derive(Clone)]
pub struct Node {
    destination: Destination,
    ssh_config: Option<PathBuf>,
    pub name: NodeName,
    pub version: NodeVersion,
}

impl Node {
    /// Ask the host whether it is this kind. Nothing is inferred from its name.
    pub fn probe(destination: &Destination, ssh_config: Option<&Path>) -> Result<Self, Error> {
        let fetch =
            |path: &str| run(&mut ssh(destination, ssh_config, &get(path.into()))?, destination.as_str(), TIMEOUT);
        let version = parse_version(&fetch("/version")?)?;
        let name = parse_single_node(&fetch("/nodes")?)?;
        Ok(Self { destination: destination.clone(), ssh_config: ssh_config.map(Path::to_owned), name, version })
    }

    /// A host that was never asked, for tests of what is offered for it.
    #[doc(hidden)]
    pub fn for_test(destination: Destination, name: NodeName) -> Self {
        let version = NodeVersion { version: "0".into(), release: None };
        Self { destination, ssh_config: None, name, version }
    }

    pub fn destination(&self) -> &Destination {
        &self.destination
    }

    fn ssh(&self, remote: &[String]) -> Result<Command, Error> {
        ssh(&self.destination, self.ssh_config.as_deref(), remote)
    }

    fn run(&self, remote: &[String]) -> Result<Vec<u8>, Error> {
        run(&mut self.ssh(remote)?, self.destination.as_str(), TIMEOUT)
    }

    pub fn list(&self) -> Result<Vec<NodeMachine>, Error> {
        parse_list(&self.run(&get(format!("/nodes/{}/qemu", self.name.0)))?)
    }

    pub fn status(&self, id: VmId) -> Result<NodeMachine, Error> {
        let path = format!("/nodes/{}/qemu/{id}/status/current", self.name.0);
        parse_status(&self.run(&get(path))?, id)
    }

    /// Make exactly one request. `allow` is the user's explicit allowance for this host, and
    /// `confirm` their acceptance that stop and reset lose unsaved work. The node's own
    /// permissions for the SSH account still apply. A lost reply does not mean the command failed.
    pub fn power(&self, id: VmId, power: NodePower, allow: bool, confirm: bool) -> Result<(), Error> {
        let mut command = self.power_command(id, power, allow, confirm)?;
        run(&mut command, self.destination.as_str(), TIMEOUT).map(drop)
    }

    fn power_command(&self, id: VmId, power: NodePower, allow: bool, confirm: bool) -> Result<Command, Error> {
        if !allow {
            return Err("Remote power is not allowed for this host. Allow it explicitly first.".into());
        }
        if power.loses_work() && !confirm {
            return Err("Unsaved changes may be lost. Add --confirm to continue.".into());
        }
        self.ssh(&create(power_path(&self.name, id, power)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Written by hand from the field descriptions in the API viewer (version 9.3.1); not copied
    // from any node or page. Names, sizes and counters are made up. See ATTRIBUTION.md.
    const VERSION: &[u8] = br#"{"release":"9.3","repoid":"0123456789abcdef","version":"9.3.1"}"#;
    const NODES: &[u8] = br#"[{"node":"lab1","status":"online","maxcpu":8,"maxmem":33554432000,"uptime":86400}]"#;
    const LIST: &[u8] = br#"[
        {"vmid":102,"name":"paused-guest","status":"running","qmpstatus":"paused","cpus":2,"maxmem":2147483648,
         "mem":1073741824,"uptime":120,"pid":4242,"netin":0,"netout":0,"diskread":0,"diskwrite":0,"cpu":0.01},
        {"vmid":"100","name":"web","status":"running","cpus":4,"maxmem":"4294967296","template":0,"tags":"a;b"},
        {"vmid":101,"status":"stopped","cpus":1,"maxmem":536870912,"maxdisk":8589934592},
        {"vmid":900,"name":"base-image","status":"stopped","template":1,"cpus":1,"maxmem":1073741824},
        {"vmid":103,"name":"in-backup","status":"running","qmpstatus":"running","lock":"backup","future-field":{"a":[1]}}
    ]"#;
    const CURRENT: &[u8] = br#"{"vmid":100,"name":"web","status":"running","qmpstatus":"running","cpus":4,
        "maxmem":4294967296,"ha":{"managed":0},"agent":1,"spice":false,"running-machine":"pc-q35-9.2"}"#;

    fn node() -> Node {
        Node::for_test("lab".parse().unwrap(), "lab1".parse().unwrap())
    }

    fn words(command: &Command) -> Vec<String> {
        command.get_args().map(|arg| arg.to_string_lossy().into_owned()).collect()
    }

    #[test]
    fn documented_answers_become_machines_without_invented_members() {
        assert_eq!(parse_version(VERSION).unwrap().version, "9.3.1");
        assert_eq!(parse_single_node(NODES).unwrap().as_str(), "lab1");
        let list = parse_list(LIST).unwrap();
        assert_eq!(list.iter().map(|vm| vm.id.0).collect::<Vec<_>>(), [100, 101, 102, 103, 900]);
        let by = |id: u32| list.iter().find(|vm| vm.id.0 == id).unwrap();
        assert_eq!(by(100).state, None, "omitted qmpstatus must not guess running");
        assert_eq!((by(100).cpus, by(100).memory_mib), (Some(4), Some(4096)));
        assert_eq!((by(101).name.as_deref(), by(101).state), (None, Some(State::Off)));
        assert_eq!(by(102).state, Some(State::Paused));
        assert_eq!(by(103).state, Some(State::Running));
        assert_eq!(by(103).lock.as_deref(), Some("backup"));
        assert_eq!(by(103).cpus, None);
        assert!(by(900).template && !by(100).template);
        let current = parse_status(CURRENT, by(100).id).unwrap();
        assert_eq!(current.state, Some(State::Running));
        assert_eq!(current, NodeMachine { state: Some(State::Running), ..by(100).clone() });
    }

    #[test]
    fn unknown_run_states_and_odd_members_are_left_out_not_guessed() {
        let vm = |text: &str| parse_status(text.as_bytes(), "100".parse().unwrap()).unwrap();
        assert_eq!(vm(r#"{"status":"running"}"#).state, None);
        assert_eq!(vm(r#"{"status":"running","qmpstatus":"paused"}"#).state, Some(State::Paused));
        assert_eq!(vm(r#"{"status":"running","qmpstatus":"running"}"#).state, Some(State::Running));
        assert_eq!(vm(r#"{"status":"running","qmpstatus":"prelaunch"}"#).state, None);
        assert_eq!(vm(r#"{"status":"migrating"}"#).state, None);
        assert_eq!(vm(r#"{}"#).state, None);
        let odd =
            vm(r#"{"status":"stopped","name":"a\u001b[2Jb","cpus":-1,"maxmem":1.5,"lock":"x y","template":"yes"}"#);
        assert_eq!((odd.name, odd.cpus, odd.memory_mib, odd.template), (None, None, None, false));
        assert_eq!(odd.lock.as_deref(), Some("unrecognized"), "a lock is never dropped");
        assert_eq!(vm(r#"{"status":"stopped","lock":7}"#).lock.as_deref(), Some("unrecognized"));
        assert_eq!(vm(&format!(r#"{{"status":"stopped","name":"{}"}}"#, "n".repeat(MAX_NAME + 1))).name, None);
    }

    #[test]
    fn hostile_answers_are_refused_in_plain_words() {
        let id: VmId = "100".parse().unwrap();
        let deep = format!("{}1{}", "[".repeat(100_000), "]".repeat(100_000));
        let many = format!("[{}]", vec![r#"{"vmid":100}"#; MAX_MACHINES + 1].join(","));
        let sweep: &[&[u8]] = &[
            b"",
            b"\xff\xfe",
            b"not json",
            b"null",
            b"{",
            b"[1,2",
            b"\"UPID:lab1:0000\"",
            b"<html>502</html>",
            br#"{"version":"9.3.1"} trailing"#,
            br#"{"version":"$(reboot)"}"#,
            br#"{"version":9}"#,
            br#"[{"vmid":99}]"#,
            br#"[{"vmid":1000000000}]"#,
            br#"[{"vmid":"100; reboot"}]"#,
            br#"[{"vmid":-100}]"#,
            br#"[{"vmid":100.5}]"#,
            br#"[{"name":"no number"}]"#,
            br#"[{"vmid":100},{"vmid":"100"}]"#,
            br#"[[]]"#,
            br#"{"vmid":101,"status":"running"}"#,
            br#"[{"node":"lab1"},{"node":"lab2"}]"#,
            br#"[{"node":"lab1;reboot"}]"#,
            br#"[{"node":"../x"}]"#,
            br#"[{"node":"-oProxyCommand"}]"#,
            br#"[{"node":""}]"#,
            br#"[{"node":7}]"#,
            br#"[]"#,
            deep.as_bytes(),
            many.as_bytes(),
        ];
        for input in sweep {
            let shown = String::from_utf8_lossy(&input[..input.len().min(40)]).into_owned();
            // No input may panic, and none is accepted by every reader.
            let results = [
                parse_version(input).map(drop),
                parse_single_node(input).map(drop),
                parse_list(input).map(drop),
                parse_status(input, id).map(drop),
            ];
            for error in results.iter().filter_map(|result| result.as_ref().err()) {
                let message = error.to_string();
                assert!(!message.is_empty() && !message.contains("line "), "{shown}: {message}");
            }
            let accepted = results.iter().filter(|result| result.is_ok()).count();
            assert!(accepted <= 1, "{shown} was read as {accepted} different answers");
        }
        assert!(
            parse_single_node(br#"[{"node":"lab1"},{"node":"lab2"}]"#).unwrap_err().to_string().contains("several")
        );
        assert!(parse_status(br#"{"vmid":101,"status":"running"}"#, id).unwrap_err().to_string().contains("another"));
        assert!(parse_list(many.as_bytes()).is_err());
    }

    #[test]
    fn vm_numbers_and_node_names_cannot_carry_shell_text() {
        for good in ["100", "999999999", "4711"] {
            assert!(good.parse::<VmId>().is_ok(), "{good}");
        }
        for bad in ["99", "1000000000", "0100", "+100", "-100", "100 ", "1e3", "100;id", "$(id)", "", "１００"] {
            assert!(bad.parse::<VmId>().is_err(), "{bad}");
        }
        for good in ["lab1", "pve-node-2", "A"] {
            assert!(good.parse::<NodeName>().is_ok(), "{good}");
        }
        let long = "a".repeat(64);
        for bad in ["", "-a", "a-", "a b", "a/b", "a.b", "a;b", "a$b", "a`b", "a\nb", "é", long.as_str()] {
            assert!(bad.parse::<NodeName>().is_err(), "{bad}");
        }
    }

    #[test]
    fn remote_commands_are_fixed_words_after_the_same_ssh_options() {
        let node = node();
        let id: VmId = "100".parse().unwrap();
        let tail = |command: &Command| {
            let words = words(command);
            let at = words.iter().position(|word| word == "--").unwrap();
            assert!(words[..at].iter().all(|word| word.starts_with('-')), "{words:?}");
            assert!(!words.contains(&"-s".to_owned()), "a command, not a subsystem");
            for option in ["-oBatchMode=yes", "-oStrictHostKeyChecking=yes", "-oForwardAgent=no"] {
                assert!(words.contains(&option.to_owned()), "{option}");
            }
            words[at + 1..].join(" ")
        };
        assert_eq!(
            tail(&node.ssh(&get("/nodes/lab1/qemu".into())).unwrap()),
            "lab pvesh get /nodes/lab1/qemu --output-format json"
        );
        for (power, segment) in [
            (NodePower::Start, "start"),
            (NodePower::Shutdown, "shutdown"),
            (NodePower::Stop, "stop"),
            (NodePower::Reset, "reset"),
            (NodePower::Pause, "suspend"),
            (NodePower::Resume, "resume"),
        ] {
            assert_eq!(
                tail(&node.power_command(id, power, true, true).unwrap()),
                format!("lab pvesh create /nodes/lab1/qemu/100/status/{segment} --output-format json")
            );
        }
        let with_config = ssh(&node.destination, Some(Path::new("/tmp/c")), &get("/version".into())).unwrap();
        assert_eq!(words(&with_config)[..2], ["-F", "/tmp/c"]);
        for word in ["a b", "a;b", "$(id)", "a'b", "a\"b", "a|b", "a&b", "a>b", "a*", "~", "", "a\\b", "a\nb"] {
            assert!(ssh(&node.destination, None, &get(word.into())).is_err(), "{word:?}");
        }
    }

    #[test]
    fn power_needs_the_allowance_and_losing_work_needs_confirmation() {
        let node = node();
        let id: VmId = "100".parse().unwrap();
        for power in [NodePower::Start, NodePower::Shutdown, NodePower::Pause, NodePower::Stop] {
            let error = node.power_command(id, power, false, true).unwrap_err().to_string();
            assert!(error.contains("not allowed"), "{error}");
        }
        for power in [NodePower::Stop, NodePower::Reset] {
            assert!(node.power_command(id, power, true, false).unwrap_err().to_string().contains("--confirm"));
            assert!(node.power_command(id, power, true, true).is_ok());
        }
        assert!(node.power_command(id, NodePower::Shutdown, true, false).is_ok());
        assert_eq!(NodePower::from(Power::Off), NodePower::Stop);
    }

    #[cfg(unix)]
    #[test]
    fn a_stalled_failing_or_endless_far_side_is_bounded() {
        let sh = |script: &str, timeout| {
            let mut command = Command::new("sh");
            command.args(["-c", script]);
            let start = Instant::now();
            let result = run(&mut command, "lab", Duration::from_millis(timeout));
            assert!(start.elapsed() < Duration::from_secs(5), "{script}");
            result
        };
        assert!(sh("exec sleep 10", 100).unwrap_err().to_string().contains("timed out"));
        assert!(sh("printf '[]'; exec 1>&-; exec sleep 10", 100).unwrap_err().to_string().contains("timed out"));
        // An answer followed by a failed exit is not an answer.
        assert!(crate::failure(&*sh("printf '[]'; exit 255", 3000).unwrap_err()).is_some());
        assert!(sh("exec yes", 3000).unwrap_err().to_string().contains("size limit"));
        assert_eq!(sh("printf '[]'", 3000).unwrap(), b"[]");
    }

    #[cfg(unix)]
    #[test]
    fn a_missing_pvesh_is_told_from_a_failing_one_without_the_shell_text() {
        let fail = |script: &str| {
            let mut command = Command::new("sh");
            command.args(["-c", script]);
            run(&mut command, "lab", Duration::from_secs(10)).unwrap_err()
        };
        let missing = fail("printf 'zsh:1: command not found: pvesh\\n' >&2; exit 127");
        assert_eq!(crate::failure(&*missing), Some(Failure::NoCommand));
        assert!(!missing.to_string().contains("127") && !missing.to_string().contains("zsh"), "{missing}");
        assert!(crate::diagnostics(&*missing).contains("command not found"));
        let failing = fail("printf 'permission denied\\n' >&2; exit 2");
        assert_eq!(crate::failure(&*failing), Some(Failure::Other));
        let lost = fail("printf 'ssh: connect to host lab port 22: Connection refused\\n' >&2; exit 255");
        assert_eq!(crate::failure(&*lost), Some(Failure::Connect(crate::Connect::Refused)));
    }
}
