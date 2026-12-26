//! Opt-in local REST API: 127.0.0.1 only, a bearer token on every request, no TLS.
//! Routes map onto the MCP tools, so both surfaces share one grant model and one set of engine calls.
use boxcraft_engine::MachineId;
use serde_json::{Value, json};
use std::io::{ErrorKind, Read, Write};
use std::net::{Ipv4Addr, Shutdown, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;

const MAX_HEAD: usize = 8 * 1024;
const MAX_BODY: usize = 4 * 1024;
const MAX_CONNECTIONS: usize = 8;
const TIMEOUT: Duration = Duration::from_secs(10);

type Reply = (u16, Value);
type Failure = Box<dyn std::error::Error>;

fn error(status: u16, message: &str) -> Reply {
    (status, json!({ "error": message }))
}

struct Api {
    library: Option<PathBuf>,
    machine: Option<MachineId>,
    allow_write: bool,
    token: Zeroizing<String>,
    port: u16,
    /// Covers receiving the request and sending the reply. An engine call runs to its own end.
    timeout: Duration,
    /// One engine call at a time, as on the MCP surface.
    engine: Mutex<()>,
}

pub fn serve(
    library: Option<PathBuf>,
    machine: Option<MachineId>,
    allow_write: bool,
    port: u16,
    token_file: &Path,
) -> Result<(), Failure> {
    let listener = bind(port)?;
    let port = listener.local_addr()?.port();
    let token = token(token_file)?;
    let engine = Mutex::new(());
    let api = Api { library, machine, allow_write, token, port, timeout: TIMEOUT, engine };
    // The token itself is never printed, logged or accepted as an argument.
    crate::emit(&format!(
        "{}\n",
        json!({ "listening": format!("http://127.0.0.1:{port}"), "token_file": token_file })
    ))?;
    api.run(listener);
    Ok(())
}

fn bind(port: u16) -> Result<TcpListener, Failure> {
    // Loopback is the only address offered. A taken port is an error, never a fallback to another.
    TcpListener::bind((Ipv4Addr::LOCALHOST, port))
        .map_err(|error| format!("Cannot listen on 127.0.0.1:{port}: {error}").into())
}

/// Create the file with a new random token, or read an existing private one.
fn token(path: &Path) -> Result<Zeroizing<String>, Failure> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    match options.open(path) {
        Ok(mut file) => {
            let mut bytes = Zeroizing::new([0u8; 32]);
            getrandom::fill(&mut *bytes).map_err(|error| format!("No random source for the token: {error}"))?;
            let token = Zeroizing::new(bytes.iter().map(|byte| format!("{byte:02x}")).collect::<String>());
            file.write_all(token.as_bytes())?;
            file.write_all(b"\n")?;
            Ok(token)
        }
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {
            let file = std::fs::File::open(path)?;
            let metadata = file.metadata()?;
            // shortcut: Windows has no mode bits and its ACL is not read; check it when Windows guests are served.
            #[cfg(unix)]
            let private = std::os::unix::fs::PermissionsExt::mode(&metadata.permissions()) & 0o077 == 0;
            #[cfg(not(unix))]
            let private = true;
            if !metadata.is_file() || !private {
                return Err("The token file must be a regular file that only you can read (chmod 600)".into());
            }
            let mut text = Zeroizing::new(String::new());
            file.take(1024).read_to_string(&mut text)?;
            let token = text.trim();
            if !(32..=512).contains(&token.len()) || !token.bytes().all(|byte| byte.is_ascii_graphic()) {
                return Err("The token file must hold one line of 32 to 512 printable ASCII characters".into());
            }
            Ok(Zeroizing::new(token.to_owned()))
        }
        Err(error) => Err(format!("Cannot create the token file: {error}").into()),
    }
}

/// The token of a `Bearer` authorization. The name of the scheme has no case (RFC 9110, section 11.1).
fn bearer_token(value: &[u8]) -> Option<&[u8]> {
    let (scheme, token) = value.split_at_checked(b"Bearer ".len())?;
    scheme.eq_ignore_ascii_case(b"Bearer ").then_some(token)
}

fn header<'a>(request: &httparse::Request<'_, 'a>, name: &str) -> Result<Option<&'a [u8]>, Reply> {
    let mut found = request.headers.iter().filter(|header| header.name.eq_ignore_ascii_case(name));
    let first = found.next().map(|header| header.value);
    if found.next().is_some() { Err(error(400, "Repeated header")) } else { Ok(first) }
}

fn read_some(stream: &mut TcpStream, buffer: &mut Vec<u8>, deadline: Instant) -> Result<(), Reply> {
    let slow = || error(408, "The request took too long");
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() || stream.set_read_timeout(Some(left)).is_err() {
        return Err(slow());
    }
    let mut chunk = [0; 1024];
    match stream.read(&mut chunk) {
        Ok(0) => Err(error(400, "Incomplete request")),
        Ok(count) => {
            buffer.extend_from_slice(&chunk[..count]);
            Ok(())
        }
        Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => Err(slow()),
        Err(_) => Err(error(400, "Incomplete request")),
    }
}

fn respond(stream: &mut TcpStream, (status, body): Reply, timeout: Duration) {
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        409 => "Conflict",
        413 => "Content Too Large",
        415 => "Unsupported Media Type",
        431 => "Request Header Fields Too Large",
        _ => "Service Unavailable",
    };
    let body = body.to_string();
    let challenge = if status == 401 { "WWW-Authenticate: Bearer\r\n" } else { "" };
    let reply = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\n{challenge}Connection: close\r\n\r\n{body}",
        body.len()
    );
    let _ = stream.set_write_timeout(Some(timeout));
    if stream.write_all(reply.as_bytes()).is_ok() && stream.shutdown(Shutdown::Write).is_ok() {
        // Let a client that is still sending read the refusal instead of a connection reset.
        let _ = stream.set_read_timeout(Some(Duration::from_millis(200)));
        let _ = std::io::copy(&mut (&*stream).take(64 * 1024), &mut std::io::sink());
    }
}

impl Api {
    fn run(self, listener: TcpListener) {
        let api = Arc::new(self);
        let slots = Arc::new(());
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let slot = slots.clone();
            if Arc::strong_count(&slots) > MAX_CONNECTIONS + 1 {
                respond(&mut stream, error(503, "Too many connections"), Duration::from_secs(1));
                continue;
            }
            let api = api.clone();
            std::thread::spawn(move || {
                api.handle(stream);
                drop(slot);
            });
        }
    }

    fn handle(&self, mut stream: TcpStream) {
        let mut line = String::from("-");
        let reply = self.exchange(&mut stream, &mut line).unwrap_or_else(|refusal| refusal);
        eprintln!("rest: {line} {}", reply.0);
        respond(&mut stream, reply, self.timeout);
    }

    fn exchange(&self, stream: &mut TcpStream, line: &mut String) -> Result<Reply, Reply> {
        let deadline = Instant::now() + self.timeout;
        let mut buffer = Vec::new();
        let (head, length, method, path, json_body) = loop {
            let mut headers = [httparse::EMPTY_HEADER; 32];
            let mut request = httparse::Request::new(&mut headers);
            match request.parse(&buffer) {
                Ok(httparse::Status::Complete(head)) => {
                    let (method, path) = (request.method.unwrap_or_default(), request.path.unwrap_or_default());
                    // Request text is untrusted: log a short, plain form and never a header.
                    *line = format!("{method} {path}")
                        .chars()
                        .take(100)
                        .map(|c| if c.is_ascii_alphanumeric() || " /-_".contains(c) { c } else { '?' })
                        .collect();
                    let length = self.admit(&request)?;
                    let json_body = header(&request, "content-type")?
                        .is_some_and(|value| value.to_ascii_lowercase().starts_with(b"application/json"));
                    break (head, length, method.to_owned(), path.to_owned(), json_body);
                }
                Ok(httparse::Status::Partial) if buffer.len() >= MAX_HEAD => {
                    return Err(error(431, "Request headers are too large"));
                }
                Ok(httparse::Status::Partial) => read_some(stream, &mut buffer, deadline)?,
                Err(httparse::Error::TooManyHeaders) => return Err(error(431, "Too many request headers")),
                Err(_) => return Err(error(400, "Malformed request")),
            }
        };
        while buffer.len() < head + length {
            read_some(stream, &mut buffer, deadline)?;
        }
        Ok(self.route(&method, &path, json_body, &buffer[head..head + length]).unwrap_or_else(|refusal| refusal))
    }

    /// Decide from the headers alone whether to read any further. Returns the body length.
    fn admit(&self, request: &httparse::Request<'_, '_>) -> Result<usize, Reply> {
        // A page in the user's browser can reach loopback. It cannot forge Host (DNS rebinding
        // leaves the attacker's name there) or drop Origin from a cross-site write.
        let host = header(request, "host")?.unwrap_or_default().to_ascii_lowercase();
        let name = host.strip_suffix(format!(":{}", self.port).as_bytes()).unwrap_or(&host);
        if name != b"127.0.0.1" && name != b"localhost" {
            return Err(error(403, "The Host header must name 127.0.0.1 or localhost"));
        }
        if header(request, "origin")?.is_some() {
            return Err(error(403, "Requests with an Origin header are refused"));
        }
        let sent = header(request, "authorization")?.and_then(bearer_token);
        if !sent.is_some_and(|sent| bool::from(sent.ct_eq(self.token.as_bytes()))) {
            return Err(error(401, "A valid bearer token is required"));
        }
        if header(request, "transfer-encoding")?.is_some() {
            return Err(error(400, "Send the body with Content-Length"));
        }
        let length = match header(request, "content-length")? {
            None => 0,
            Some(value) => std::str::from_utf8(value)
                .ok()
                .filter(|text| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit()))
                .and_then(|text| text.parse::<usize>().ok())
                .ok_or_else(|| error(400, "Invalid Content-Length"))?,
        };
        if length > MAX_BODY { Err(error(413, "The request body is too large")) } else { Ok(length) }
    }

    fn route(&self, method: &str, path: &str, json_body: bool, body: &[u8]) -> Result<Reply, Reply> {
        let segments: Vec<&str> = path.strip_prefix("/v1/").unwrap_or_default().split('/').collect();
        let (tool, write) = match segments.as_slice() {
            ["host"] => ("host_capabilities", false),
            ["machines"] => ("list_machines", false),
            ["machines", _] => ("get_machine", false),
            ["machines", _, "state"] => ("machine_status", false),
            ["machines", _, "activity"] => ("machine_activity", false),
            ["machines", _, "start"] => ("start_machine", true),
            ["machines", _, "power"] => ("power", true),
            _ => return Err(error(404, "No such resource")),
        };
        if method != if write { "POST" } else { "GET" } {
            return Err(error(405, if write { "Use POST" } else { "Use GET" }));
        }
        let mut args = json!({});
        if let Some(id) = segments.get(1) {
            let id: MachineId = id.parse().map_err(|_| error(400, "Invalid machine ID"))?;
            // Same answer as for an ID the library does not hold, so the scope reveals nothing.
            if self.machine.is_some_and(|allowed| allowed != id) {
                return Err(error(404, "No such machine"));
            }
            args["id"] = json!(id);
        }
        if write && !self.allow_write {
            return Err(error(403, "This server is read-only. Restart it with --allow-write."));
        }
        if tool == "power" {
            if !json_body {
                return Err(error(415, "Send application/json"));
            }
            let Ok(Value::Object(fields)) = serde_json::from_slice(body) else {
                return Err(error(400, "Expected a JSON object"));
            };
            let action = fields.get("action").and_then(Value::as_str).unwrap_or_default();
            if !["pause", "resume", "shutdown", "suspend", "reset", "off"].contains(&action)
                || fields.keys().any(|key| key != "action" && key != "confirm")
            {
                return Err(error(
                    400,
                    "Expected action (pause, resume, shutdown, suspend, reset or off) and optional confirm",
                ));
            }
            let confirm = fields.get("confirm") == Some(&Value::Bool(true));
            if matches!(action, "reset" | "off") && !confirm {
                return Err(error(400, "Unsaved guest changes may be lost. Set confirm to true."));
            }
            args["action"] = json!(action);
            args["confirm"] = json!(confirm);
        } else if !body.is_empty() {
            return Err(error(400, "This request takes no body"));
        }
        let _one = self.engine.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        // The MCP crate checks the scope, the write grant and confirm again before the engine call.
        match boxcraft_mcp::call(self.library.clone(), self.machine, self.allow_write, tool, &args) {
            Ok(data) => Ok((200, data)),
            Err(failure) if matches!(failure.downcast_ref(), Some(boxcraft_engine::Error::Missing(_))) => {
                Err(error(404, "No such machine"))
            }
            Err(failure) => Err(error(409, &failure.to_string())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Api, Duration, MAX_BODY, MAX_CONNECTIONS, MAX_HEAD, MachineId, Mutex, Read, Value, Write, bind, json};
    use std::net::TcpStream;
    use tempfile::TempDir;
    use zeroize::Zeroizing;

    const TOKEN: &str = "0123456789abcdef0123456789abcdef";

    struct Server {
        port: u16,
        machines: [MachineId; 2],
        _dir: TempDir,
    }

    fn server(scoped: bool, allow_write: bool) -> Server {
        let dir = tempfile::tempdir().unwrap();
        let library = dir.path().join("library.json");
        let mut manager = boxcraft_engine::Manager::open(Some(library.clone())).unwrap();
        let machines = ["One", "Two"].map(|name| {
            manager.create(boxcraft_engine::Definition { name: name.into(), ..Default::default() }).unwrap()
        });
        let listener = bind(0).unwrap();
        let port = listener.local_addr().unwrap().port();
        let api = Api {
            library: Some(library),
            machine: scoped.then_some(machines[0]),
            allow_write,
            token: Zeroizing::new(TOKEN.into()),
            port,
            timeout: Duration::from_millis(500),
            engine: Mutex::new(()),
        };
        std::thread::spawn(move || api.run(listener));
        Server { port, machines, _dir: dir }
    }

    fn reply(mut stream: TcpStream) -> (u16, Value) {
        let mut text = String::new();
        stream.read_to_string(&mut text).unwrap();
        let (head, body) = text.split_once("\r\n\r\n").unwrap();
        (head[9..12].parse().unwrap(), serde_json::from_str(body).unwrap())
    }

    fn raw(port: u16, request: &str) -> (u16, Value) {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        // A refused sender may see its write fail once the server has answered.
        let _ = stream.write_all(request.as_bytes());
        reply(stream)
    }

    fn send(server: &Server, method: &str, path: &str, extra: &str, body: &str) -> (u16, Value) {
        let head = format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1:{}\r\n{extra}", server.port);
        raw(server.port, &format!("{head}Content-Length: {}\r\n\r\n{body}", body.len()))
    }

    fn authorized(server: &Server, method: &str, path: &str, body: &str) -> (u16, Value) {
        let extra = format!("Authorization: Bearer {TOKEN}\r\nContent-Type: application/json\r\n");
        send(server, method, path, &extra, body)
    }

    #[test]
    fn every_request_needs_the_token_a_loopback_host_and_no_origin() {
        let server = server(false, true);
        let auth = format!("Authorization: Bearer {TOKEN}\r\n");
        assert_eq!(send(&server, "GET", "/v1/machines", "", "").0, 401);
        assert_eq!(send(&server, "GET", "/v1/machines", "Authorization: Bearer 0123456789abcdef\r\n", "").0, 401);
        assert_eq!(send(&server, "GET", "/v1/machines", &format!("Authorization: Basic {TOKEN}\r\n"), "").0, 401);
        // The name of the scheme has no case. The token has.
        assert_eq!(send(&server, "GET", "/v1/machines", &format!("Authorization: bearer {TOKEN}\r\n"), "").0, 200);
        let upper = format!("Authorization: Bearer {}\r\n", TOKEN.to_uppercase());
        assert_eq!(send(&server, "GET", "/v1/machines", &upper, "").0, 401);
        assert_eq!(send(&server, "GET", "/v1/machines", &format!("{auth}Origin: http://127.0.0.1\r\n"), "").0, 403);
        assert_eq!(send(&server, "OPTIONS", "/v1/machines", "Origin: https://example.com\r\n", "").0, 403);
        for host in ["evil.example", "evil.example:80", "127.0.0.1.evil.example", "127.0.0.1:1", ""] {
            let request = format!("GET /v1/machines HTTP/1.1\r\nHost: {host}\r\n{auth}\r\n");
            assert_eq!(raw(server.port, &request).0, 403, "{host}");
        }
        assert_eq!(raw(server.port, &format!("GET /v1/machines HTTP/1.1\r\n{auth}\r\n")).0, 403);
        let twice = format!("GET /v1/machines HTTP/1.1\r\nHost: localhost\r\nHost: evil.example\r\n{auth}\r\n");
        assert_eq!(raw(server.port, &twice).0, 400);
        let named = format!("GET /v1/machines HTTP/1.1\r\nhost: LOCALHOST:{}\r\n{auth}\r\n", server.port);
        assert_eq!(raw(server.port, &named).0, 200);
        // A refusal never echoes the token.
        assert!(!send(&server, "GET", "/v1/machines", "", "").1.to_string().contains(TOKEN));
    }

    #[test]
    fn reads_work_and_writes_need_the_grant_and_confirmation() {
        let read_only = server(false, false);
        let [one, _] = read_only.machines;
        let (status, list) = authorized(&read_only, "GET", "/v1/machines", "");
        assert_eq!((status, list["machines"].as_array().unwrap().len()), (200, 2));
        assert_eq!(authorized(&read_only, "GET", "/v1/host", "").0, 200);
        assert_eq!(authorized(&read_only, "GET", &format!("/v1/machines/{one}"), "").1["config"]["name"], "One");
        assert_eq!(authorized(&read_only, "GET", &format!("/v1/machines/{one}/state"), "").1["state"], "off");
        assert_eq!(authorized(&read_only, "POST", &format!("/v1/machines/{one}/start"), "").0, 403);
        let off = r#"{"action":"off","confirm":true}"#;
        assert_eq!(authorized(&read_only, "POST", &format!("/v1/machines/{one}/power"), off).0, 403);
        assert_eq!(authorized(&read_only, "POST", "/v1/machines", "").0, 405);
        assert_eq!(authorized(&read_only, "GET", &format!("/v1/machines/{one}/power"), "").0, 405);
        assert_eq!(authorized(&read_only, "GET", "/v1/machines/not-a-uuid", "").0, 400);
        assert_eq!(authorized(&read_only, "GET", "/v1/machines/", "").0, 400);
        assert_eq!(authorized(&read_only, "GET", &format!("/v1/machines/{}", MachineId::nil()), "").0, 404);
        for path in ["/", "/v1", "/v1/machines?x=1", "/v1/machines/../host", "/v2/machines"] {
            assert_eq!(authorized(&read_only, "GET", path, "").0, 404, "{path}");
        }

        let writer = server(false, true);
        let power = format!("/v1/machines/{}/power", writer.machines[0]);
        for body in
            [r#"{"action":"off"}"#, r#"{"action":"reset","confirm":"true"}"#, r#"{"action":"off","confirm":false}"#]
        {
            let (status, refusal) = authorized(&writer, "POST", &power, body);
            assert_eq!(status, 400, "{body}");
            assert!(refusal["error"].as_str().unwrap().contains("confirm"));
        }
        for body in [
            "",
            "[]",
            "{",
            r#"{"action":"explode"}"#,
            r#"{"action":"pause","id":"x"}"#,
            r#"{"action":"pause","path":"/etc"}"#,
        ] {
            assert_eq!(authorized(&writer, "POST", &power, body).0, 400, "{body}");
        }
        let plain = format!("Authorization: Bearer {TOKEN}\r\nContent-Type: text/plain\r\n");
        assert_eq!(send(&writer, "POST", &power, &plain, off).0, 415);
        assert_eq!(authorized(&writer, "GET", "/v1/machines", "{}").0, 400);
        // Granted and confirmed, the engine decides: this machine has no running guest.
        let (status, refusal) = authorized(&writer, "POST", &power, off);
        assert_eq!(status, 409, "{refusal}");
        assert_eq!(authorized(&writer, "POST", &power, r#"{"action":"pause"}"#).0, 409);
        assert_eq!(authorized(&writer, "GET", &format!("/v1/machines/{}/activity", writer.machines[0]), "").0, 409);
        assert_eq!(authorized(&writer, "POST", &format!("/v1/machines/{}/start", writer.machines[0]), "").0, 409);

        // Unknown machine IDs return 404 across every machine route, not 409.
        let unknown = MachineId::nil();
        for (method, path, body) in [
            ("GET", format!("/v1/machines/{unknown}"), ""),
            ("GET", format!("/v1/machines/{unknown}/state"), ""),
            ("GET", format!("/v1/machines/{unknown}/activity"), ""),
            ("POST", format!("/v1/machines/{unknown}/start"), ""),
            ("POST", format!("/v1/machines/{unknown}/power"), r#"{"action":"pause"}"#),
            ("POST", format!("/v1/machines/{unknown}/power"), r#"{"action":"suspend"}"#),
        ] {
            let (status, reply) = authorized(&writer, method, &path, body);
            assert_eq!(status, 404, "{method} {path}: {reply}");
            assert_eq!(reply["error"], "No such machine");
        }
    }

    #[test]
    fn a_machine_scope_hides_every_other_machine() {
        let server = server(true, true);
        let [one, two] = server.machines;
        let (_, list) = authorized(&server, "GET", "/v1/machines", "");
        assert_eq!(
            list,
            json!({"machines":[{"id":one,"name":"One","guest":list["machines"][0]["guest"],"has_disk":false}]})
        );
        assert_eq!(authorized(&server, "GET", &format!("/v1/machines/{one}"), "").0, 200);
        let hidden = authorized(&server, "GET", &format!("/v1/machines/{two}"), "");
        assert_eq!(hidden, authorized(&server, "GET", &format!("/v1/machines/{}", MachineId::nil()), ""));
        assert_eq!(hidden.0, 404);
        for (method, tail, body) in [
            ("GET", "state", ""),
            ("GET", "activity", ""),
            ("POST", "start", ""),
            ("POST", "power", r#"{"action":"pause"}"#),
        ] {
            assert_eq!(authorized(&server, method, &format!("/v1/machines/{two}/{tail}"), body).0, 404, "{tail}");
        }
    }

    #[test]
    fn oversized_slow_and_excess_requests_are_bounded() {
        let server = server(false, true);
        let auth = format!("Authorization: Bearer {TOKEN}\r\n");
        let head = format!("POST /v1/machines HTTP/1.1\r\nHost: localhost\r\n{auth}");
        // Refused from the header alone, before any of the body is read.
        assert_eq!(raw(server.port, &format!("{head}Content-Length: {}\r\n\r\n", MAX_BODY + 1)).0, 413);
        assert_eq!(raw(server.port, &format!("{head}Content-Length: 99999999999999999999999\r\n\r\n")).0, 400);
        assert_eq!(raw(server.port, &format!("{head}Content-Length: -1\r\n\r\n")).0, 400);
        assert_eq!(raw(server.port, &format!("{head}Transfer-Encoding: chunked\r\n\r\n0\r\n\r\n")).0, 400);
        assert_eq!(raw(server.port, &format!("{head}X-Fill: {}\r\n\r\n", "x".repeat(MAX_HEAD))).0, 431);
        let many = "X-A: 1\r\n".repeat(40);
        assert_eq!(raw(server.port, &format!("{head}{many}\r\n")).0, 431);
        assert_eq!(raw(server.port, "nonsense\r\n\r\n").0, 400);

        // A promised body that never arrives times out.
        let stalled = format!("GET /v1/machines HTTP/1.1\r\nHost: localhost\r\n{auth}Content-Length: 10\r\n\r\n{{");
        assert_eq!(raw(server.port, &stalled).0, 408);

        // Clients that never finish hold every slot until the timeout, then get 408.
        // A fresh server, so no worker from the requests above is still closing its connection.
        let server = self::server(false, false);
        let slow: Vec<_> = (0..MAX_CONNECTIONS)
            .map(|_| {
                let mut stream = TcpStream::connect(("127.0.0.1", server.port)).unwrap();
                stream.write_all(b"GET /v1/machines HTTP/1.1\r\n").unwrap();
                stream
            })
            .collect();
        assert_eq!(authorized(&server, "GET", "/v1/machines", "").0, 503);
        for stream in slow {
            assert_eq!(reply(stream).0, 408);
        }
        // The slots free up once those connections have closed.
        let recovered = (0..100).any(|_| {
            std::thread::sleep(Duration::from_millis(20));
            authorized(&server, "GET", "/v1/machines", "").0 == 200
        });
        assert!(recovered);
    }

    #[test]
    fn a_taken_port_is_refused() {
        let first = bind(0).unwrap();
        let port = first.local_addr().unwrap().port();
        assert!(bind(port).unwrap_err().to_string().contains(&format!("127.0.0.1:{port}")));
        assert!(first.local_addr().unwrap().ip().is_loopback());
    }

    #[test]
    fn the_token_file_is_created_private_and_reused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("token");
        let created = super::token(&path).unwrap();
        assert_eq!(created.len(), 64);
        assert_eq!(*super::token(&path).unwrap(), *created);
        assert_ne!(*super::token(&dir.path().join("other")).unwrap(), *created);
        let short = dir.path().join("short");
        std::fs::write(&short, "too-short\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
            std::fs::set_permissions(&short, std::fs::Permissions::from_mode(0o600)).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
            assert!(super::token(&path).unwrap_err().to_string().contains("only you"));
        }
        assert!(super::token(&short).unwrap_err().to_string().contains("32 to 512"));
        assert!(super::token(dir.path()).is_err());
    }
}
