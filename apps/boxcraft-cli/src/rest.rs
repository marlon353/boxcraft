//! Opt-in local REST API: 127.0.0.1 only, a bearer token on every request, no TLS.
//! Routes map onto the MCP tools, so both surfaces share one grant model and one set of engine calls.
use boxcraft_engine::MachineId;
use craft_http_server::{
    DEFAULT_MAX_HEAD_BYTES as MAX_HEAD, Head, RequestError, Response, TokenError, host_matches_loopback,
    sanitize_log_line, token_matches,
};
use serde_json::{Value, json};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use zeroize::Zeroizing;

const MAX_BODY: usize = 4 * 1024;
const MAX_HEADERS: usize = 32;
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
    craft_http_server::load_or_create_token(path).map_err(|err| match err {
        TokenError::InsecurePermissions => {
            "The token file must be a regular file that only you can read (chmod 600)".into()
        }
        other => other.to_string().into(),
    })
}

fn map_request_error(err: RequestError) -> Reply {
    error(err.status_code(), &err.to_string())
}

fn respond(stream: &mut TcpStream, (status, body): Reply, timeout: Duration) {
    let response = Response::json(status, body.to_string().into_bytes());
    let _ = craft_http_server::write_response(stream, &response, timeout, true);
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
        let (head, head_end) = craft_http_server::read_head(stream, &mut buffer, MAX_HEAD, MAX_HEADERS, deadline)
            .map_err(map_request_error)?;
        // Request text is untrusted: log a short, plain form and never a header.
        *line = sanitize_log_line(&head.method, &head.path, 100);
        let length = self.admit(&head)?;
        let json_body = head.is_json_content_type().map_err(map_request_error)?;
        let body =
            craft_http_server::read_body(stream, &mut buffer, head_end, length, deadline).map_err(map_request_error)?;
        Ok(self.route(&head.method, &head.path, json_body, &body).unwrap_or_else(|refusal| refusal))
    }

    /// Decide from the headers alone whether to read any further. Returns the body length.
    fn admit(&self, head: &Head) -> Result<usize, Reply> {
        // A page in the user's browser can reach loopback. It cannot forge Host (DNS rebinding
        // leaves the attacker's name there) or drop Origin from a cross-site write.
        let host = head.header_str("host").map_err(map_request_error)?.unwrap_or_default();
        if !host_matches_loopback(host, self.port) {
            return Err(error(403, "The Host header must name 127.0.0.1 or localhost"));
        }
        if head.header("origin").map_err(map_request_error)?.is_some() {
            return Err(error(403, "Requests with an Origin header are refused"));
        }
        let sent = head.bearer_token().map_err(map_request_error)?;
        if !sent.is_some_and(|sent| token_matches(sent, self.token.as_bytes())) {
            return Err(error(401, "A valid bearer token is required"));
        }
        head.content_length(MAX_BODY).map_err(map_request_error)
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
    use super::{Api, Duration, MAX_BODY, MAX_CONNECTIONS, MAX_HEAD, MachineId, Mutex, Value, bind, json};
    use std::io::{Read, Write};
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
        // Create private first (0600 on Unix, owner-only ACL on Windows), then overwrite in place
        // so format validation runs instead of failing the permissions check.
        let _ = super::token(&short).unwrap();
        std::fs::OpenOptions::new().write(true).truncate(true).open(&short).unwrap().write_all(b"too-short\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
            assert!(super::token(&path).unwrap_err().to_string().contains("only you"));
        }
        assert!(super::token(&short).unwrap_err().to_string().contains("32 to 512"));
        assert!(super::token(dir.path()).is_err());
    }
}
