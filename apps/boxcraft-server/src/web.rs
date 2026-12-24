//! Opt-in authenticated HTTP server for `boxcraft-web` browser clients.
//!
//! Serves the bounded `boxcraft-remote` RPC at `POST /api/v1/rpc` (reusing the exact same
//! `boxcraft_provider::execute` handler as SSH mode) and optionally serves static `boxcraft-web`
//! files on `/` so the browser client runs same-origin without CORS.
use boxcraft_remote::{MAX_REPLY, MAX_REQUEST, PROTOCOL_VERSION, RPC_PATH, Reply, Request, ServerUrl};
use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::fs;
use std::io::{ErrorKind, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;

const MAX_HEAD: usize = 8 * 1024;
const MAX_CONNECTIONS: usize = 16;
const TIMEOUT: Duration = Duration::from_secs(10);
const MAX_STATIC_BYTES: u64 = 32 * 1024 * 1024;

type Failure = Box<dyn std::error::Error>;

pub struct Config {
    pub listen: SocketAddr,
    pub allow_remote_bind: bool,
    pub token_file: PathBuf,
    pub library: Option<PathBuf>,
    pub allow_power: bool,
    pub allow_preview: bool,
    pub allow_origins: Vec<String>,
    pub static_dir: Option<PathBuf>,
}

struct Response {
    status: u16,
    content_type: &'static str,
    cache_control: &'static str,
    cors_origin: Option<String>,
    preflight: bool,
    body: Vec<u8>,
}

impl Response {
    fn json(status: u16, value: &Value, cors_origin: Option<String>) -> Self {
        Self {
            status,
            content_type: "application/json",
            cache_control: "no-store",
            cors_origin,
            preflight: false,
            body: value.to_string().into_bytes(),
        }
    }

    fn error(status: u16, message: &str, cors_origin: Option<String>) -> Self {
        Self::json(status, &json!({ "error": message }), cors_origin)
    }

    fn preflight(origin: String) -> Self {
        Self {
            status: 204,
            content_type: "text/plain",
            cache_control: "no-store",
            cors_origin: Some(origin),
            preflight: true,
            body: Vec::new(),
        }
    }
}

struct Server {
    library: Option<PathBuf>,
    allow_power: bool,
    allow_preview: bool,
    token: Zeroizing<String>,
    loopback_only: bool,
    port: u16,
    allow_origins: BTreeSet<String>,
    static_dir: Option<PathBuf>,
    timeout: Duration,
    engine: Mutex<()>,
}

pub fn serve(config: Config) -> Result<(), Failure> {
    let (server, listener) = prepare(config)?;
    let addr = listener.local_addr()?;
    // Never print or log the bearer token; operators read it from the private token file.
    println!(
        "{}",
        json!({
            "listening": format!("http://{addr}"),
            "rpc": format!("http://{addr}{RPC_PATH}"),
            "static_ui": server.static_dir.is_some(),
            "allow_power": server.allow_power,
            "allow_preview": server.allow_preview,
        })
    );
    server.run(listener);
    Ok(())
}

fn prepare(config: Config) -> Result<(Server, TcpListener), Failure> {
    if !config.listen.ip().is_loopback() && !config.allow_remote_bind {
        return Err(
            "Refusing to bind a non-loopback address without --allow-remote-bind. Keep it on 127.0.0.1 or put TLS in front of it."
                .into(),
        );
    }
    let mut allow_origins = BTreeSet::new();
    for raw in &config.allow_origins {
        let origin =
            ServerUrl::parse_origin(raw).map_err(|error| format!("Invalid --allow-origin value {raw:?}: {error}"))?;
        allow_origins.insert(origin);
    }
    let static_dir = match config.static_dir {
        Some(dir) => {
            let canonical = fs::canonicalize(&dir)
                .map_err(|error| format!("Cannot access --static-dir {}: {error}", dir.display()))?;
            if !canonical.is_dir() {
                return Err(format!("--static-dir {} is not a directory", dir.display()).into());
            }
            if !canonical.join("index.html").is_file() {
                return Err(format!("--static-dir {} is missing index.html", dir.display()).into());
            }
            Some(canonical)
        }
        None => None,
    };
    if let Some(root) = &static_dir {
        ensure_token_outside_static(&config.token_file, root)?;
    }
    let token = load_or_create_token(&config.token_file)?;
    if let Some(root) = &static_dir {
        ensure_token_outside_static(&config.token_file, root)?;
    }
    let listener =
        TcpListener::bind(config.listen).map_err(|error| format!("Cannot listen on {}: {error}", config.listen))?;
    let port = listener.local_addr()?.port();
    let server = Server {
        library: config.library,
        allow_power: config.allow_power,
        allow_preview: config.allow_preview,
        token,
        loopback_only: config.listen.ip().is_loopback(),
        port,
        allow_origins,
        static_dir,
        timeout: TIMEOUT,
        engine: Mutex::new(()),
    };
    Ok((server, listener))
}

fn ensure_token_outside_static(token_file: &Path, static_root: &Path) -> Result<(), Failure> {
    let candidate = if let Ok(canonical) = fs::canonicalize(token_file) {
        canonical
    } else if let Some(parent) = token_file.parent().filter(|p| !p.as_os_str().is_empty()) {
        let canonical_parent = fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf());
        match token_file.file_name() {
            Some(name) => canonical_parent.join(name),
            None => canonical_parent,
        }
    } else {
        fs::canonicalize(".").map_or_else(|_| token_file.to_path_buf(), |cwd| cwd.join(token_file))
    };
    if candidate.starts_with(static_root) {
        return Err(
            "Refusing to place --token-file inside --static-dir; keep the bearer token outside the public web root."
                .into(),
        );
    }
    Ok(())
}

fn load_or_create_token(path: &Path) -> Result<Zeroizing<String>, Failure> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    // Generate random bytes before creating the file so an RNG failure never leaves an empty file behind.
    let mut bytes = Zeroizing::new([0u8; 32]);
    getrandom::fill(&mut *bytes).map_err(|error| format!("No random source for the token: {error}"))?;
    let generated = Zeroizing::new(bytes.iter().map(|byte| format!("{byte:02x}")).collect::<String>());
    match options.open(path) {
        Ok(mut file) => {
            if let Err(error) = file.write_all(generated.as_bytes()).and_then(|()| file.write_all(b"\n")) {
                drop(file);
                let _ = fs::remove_file(path);
                return Err(error.into());
            }
            Ok(generated)
        }
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {
            let file = fs::File::open(path)?;
            let metadata = file.metadata()?;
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

fn header<'a>(request: &httparse::Request<'_, 'a>, name: &str) -> Result<Option<&'a [u8]>, Response> {
    let mut found = request.headers.iter().filter(|header| header.name.eq_ignore_ascii_case(name));
    let first = found.next().map(|header| header.value);
    if found.next().is_some() { Err(Response::error(400, "Repeated header", None)) } else { Ok(first) }
}

fn read_some(stream: &mut TcpStream, buffer: &mut Vec<u8>, deadline: Instant) -> Result<(), Response> {
    let slow = || Response::error(408, "The request took too long", None);
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() || stream.set_read_timeout(Some(left)).is_err() {
        return Err(slow());
    }
    let mut chunk = [0u8; 1024];
    match stream.read(&mut chunk) {
        Ok(0) => Err(Response::error(400, "Incomplete request", None)),
        Ok(count) => {
            buffer.extend_from_slice(&chunk[..count]);
            Ok(())
        }
        Err(error) if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => Err(slow()),
        Err(_) => Err(Response::error(400, "Incomplete request", None)),
    }
}

fn write_response(stream: &mut TcpStream, response: &Response, timeout: Duration, drain: bool) {
    let reason = match response.status {
        200 => "OK",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        413 => "Content Too Large",
        415 => "Unsupported Media Type",
        431 => "Request Header Fields Too Large",
        _ => "Service Unavailable",
    };
    let mut head = format!(
        "HTTP/1.1 {} {reason}\r\nContent-Type: {}\r\nContent-Length: {}\r\nCache-Control: {}\r\nX-Content-Type-Options: nosniff\r\n",
        response.status,
        response.content_type,
        response.body.len(),
        response.cache_control,
    );
    if response.status == 401 {
        head.push_str("WWW-Authenticate: Bearer\r\n");
    }
    if let Some(origin) = &response.cors_origin {
        head.push_str(&format!("Access-Control-Allow-Origin: {origin}\r\nVary: Origin\r\n"));
        if response.preflight {
            head.push_str(
                "Access-Control-Allow-Methods: POST, OPTIONS\r\nAccess-Control-Allow-Headers: Authorization, Content-Type\r\nAccess-Control-Max-Age: 600\r\n",
            );
        }
    }
    head.push_str("Connection: close\r\n\r\n");
    let _ = stream.set_write_timeout(Some(timeout));
    if stream.write_all(head.as_bytes()).is_ok()
        && stream.write_all(&response.body).is_ok()
        && stream.shutdown(Shutdown::Write).is_ok()
        && drain
    {
        let deadline = Instant::now() + Duration::from_millis(200);
        let mut drained = 0usize;
        let mut buf = [0u8; 4096];
        while drained < 64 * 1024 {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() || stream.set_read_timeout(Some(left)).is_err() {
                break;
            }
            match stream.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(count) => drained += count,
            }
        }
    }
}

fn host_matches_loopback(host: &str, port: u16) -> bool {
    let lower = host.to_ascii_lowercase();
    let suffix = format!(":{port}");
    let stripped = lower.strip_suffix(&suffix).unwrap_or(&lower);
    stripped == "127.0.0.1" || stripped == "localhost" || stripped == "[::1]"
}

fn origin_matches_host(origin: &str, host: &str) -> bool {
    let Ok(parsed) = ServerUrl::parse_origin(origin) else { return false };
    let expected_http = format!("http://{}", host.to_ascii_lowercase());
    let expected_https = format!("https://{}", host.to_ascii_lowercase());
    parsed.eq_ignore_ascii_case(&expected_http) || parsed.eq_ignore_ascii_case(&expected_https)
}

fn content_type_for(path: &Path) -> (&'static str, &'static str) {
    match path.extension().and_then(|ext| ext.to_str()) {
        Some("html") => ("text/html; charset=utf-8", "no-cache"),
        Some("js") => ("text/javascript; charset=utf-8", "public, max-age=31536000, immutable"),
        Some("wasm") => ("application/wasm", "public, max-age=31536000, immutable"),
        Some("css") => ("text/css; charset=utf-8", "public, max-age=31536000, immutable"),
        Some("png") => ("image/png", "public, max-age=86400"),
        Some("svg") => ("image/svg+xml", "public, max-age=86400"),
        Some("ico") => ("image/x-icon", "public, max-age=86400"),
        Some("txt") => ("text/plain; charset=utf-8", "no-cache"),
        Some("json") => ("application/json", "no-cache"),
        _ => ("application/octet-stream", "no-cache"),
    }
}

impl Server {
    fn run(self, listener: TcpListener) {
        let server = Arc::new(self);
        let slots = Arc::new(());
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let slot = slots.clone();
            if Arc::strong_count(&slots) > MAX_CONNECTIONS + 1 {
                let busy = Response::error(503, "Too many connections", None);
                write_response(&mut stream, &busy, Duration::from_secs(1), false);
                continue;
            }
            let server = server.clone();
            std::thread::spawn(move || {
                server.handle(stream);
                drop(slot);
            });
        }
    }

    fn handle(&self, mut stream: TcpStream) {
        let mut line = String::from("-");
        let response = self.exchange(&mut stream, &mut line).unwrap_or_else(|refusal| refusal);
        eprintln!("web: {line} {}", response.status);
        write_response(&mut stream, &response, self.timeout, true);
    }

    fn allowed_origin(&self, origin: &str, host: &str) -> Option<String> {
        let canonical = ServerUrl::parse_origin(origin).ok()?;
        if self.allow_origins.contains(&canonical) {
            return Some(canonical);
        }
        if self.static_dir.is_some() && origin_matches_host(&canonical, host) {
            return Some(canonical);
        }
        None
    }

    fn exchange(&self, stream: &mut TcpStream, line: &mut String) -> Result<Response, Response> {
        let deadline = Instant::now() + self.timeout;
        let mut buffer = Vec::new();
        let (head, length, method, path, host, origin, authorized, json_body) = loop {
            let mut headers = [httparse::EMPTY_HEADER; 32];
            let mut request = httparse::Request::new(&mut headers);
            match request.parse(&buffer) {
                Ok(httparse::Status::Complete(head)) => {
                    let method = request.method.unwrap_or_default().to_owned();
                    let raw_path = request.path.unwrap_or_default();
                    let path = raw_path.split('?').next().unwrap_or(raw_path).to_owned();
                    *line = format!("{method} {path}")
                        .chars()
                        .take(100)
                        .map(|c| if c.is_ascii_alphanumeric() || " /-._".contains(c) { c } else { '?' })
                        .collect();
                    let host = header(&request, "host")?
                        .and_then(|bytes| std::str::from_utf8(bytes).ok())
                        .unwrap_or_default()
                        .to_owned();
                    if self.loopback_only && !host_matches_loopback(&host, self.port) {
                        return Err(Response::error(
                            403,
                            "The Host header must name 127.0.0.1, [::1] or localhost",
                            None,
                        ));
                    }
                    let origin = header(&request, "origin")?
                        .map(|bytes| {
                            std::str::from_utf8(bytes)
                                .map(str::to_owned)
                                .map_err(|_| Response::error(400, "Invalid Origin header", None))
                        })
                        .transpose()?;
                    let authorized = header(&request, "authorization")?
                        .and_then(|value| value.strip_prefix(b"Bearer "))
                        .is_some_and(|sent| bool::from(sent.ct_eq(self.token.as_bytes())));
                    if header(&request, "transfer-encoding")?.is_some() {
                        return Err(Response::error(400, "Send the body with Content-Length", None));
                    }
                    let length = match header(&request, "content-length")? {
                        None => 0,
                        Some(value) => std::str::from_utf8(value)
                            .ok()
                            .filter(|text| !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit()))
                            .and_then(|text| text.parse::<usize>().ok())
                            .ok_or_else(|| Response::error(400, "Invalid Content-Length", None))?,
                    };
                    if length > MAX_REQUEST {
                        return Err(Response::error(413, "The request body is too large", None));
                    }
                    let json_body = header(&request, "content-type")?
                        .is_some_and(|value| value.to_ascii_lowercase().starts_with(b"application/json"));
                    break (head, length, method, path, host, origin, authorized, json_body);
                }
                Ok(httparse::Status::Partial) if buffer.len() >= MAX_HEAD => {
                    return Err(Response::error(431, "Request headers are too large", None));
                }
                Ok(httparse::Status::Partial) => read_some(stream, &mut buffer, deadline)?,
                Err(httparse::Error::TooManyHeaders) => {
                    return Err(Response::error(431, "Too many request headers", None));
                }
                Err(_) => return Err(Response::error(400, "Malformed request", None)),
            }
        };
        while buffer.len() < head + length {
            read_some(stream, &mut buffer, deadline)?;
        }
        let body = &buffer[head..head + length];
        if path == RPC_PATH {
            return self.handle_rpc(&method, &host, origin.as_deref(), authorized, json_body, body);
        }
        if self.static_dir.is_some() {
            return self.handle_static(&method, &path, body);
        }
        Err(Response::error(404, "No such resource", None))
    }

    fn handle_rpc(
        &self,
        method: &str,
        host: &str,
        origin: Option<&str>,
        authorized: bool,
        json_body: bool,
        body: &[u8],
    ) -> Result<Response, Response> {
        let cors_origin = match origin {
            Some(raw) => match self.allowed_origin(raw, host) {
                Some(allowed) => Some(allowed),
                None => {
                    return Err(Response::error(
                        403,
                        "This browser origin is not allowed. Pass --allow-origin or serve the UI with --static-dir.",
                        None,
                    ));
                }
            },
            None => None,
        };
        if method == "OPTIONS" {
            return match cors_origin {
                Some(allowed) => Ok(Response::preflight(allowed)),
                None => Err(Response::error(403, "Preflight requires an allowed Origin header", None)),
            };
        }
        if method != "POST" {
            return Err(Response::error(405, "Use POST", cors_origin));
        }
        if !authorized {
            return Err(Response::error(401, "A valid bearer token is required", cors_origin));
        }
        if !json_body {
            return Err(Response::error(415, "Send application/json", cors_origin));
        }
        let req: Request = serde_json::from_slice(body).map_err(|_| {
            Response::error(400, "Expected a valid BoxCraft remote request JSON object", cors_origin.clone())
        })?;
        if req.version != PROTOCOL_VERSION {
            return Err(Response::error(400, "Unsupported provider protocol version", cors_origin));
        }
        let _one = self.engine.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let result = boxcraft_provider::execute(
            req.command,
            self.library.clone(),
            self.allow_power,
            self.allow_preview,
            boxcraft_provider::Lifetime::Persistent,
        )
        .map_err(|error| error.to_string());
        let mut reply = Reply { version: PROTOCOL_VERSION, result };
        let encoded = serde_json::to_vec(&reply)
            .map_err(|_| Response::error(503, "Failed to encode provider reply", cors_origin.clone()))?;
        if encoded.len() >= MAX_REPLY {
            reply.result = Err("Provider reply is too large; use a smaller server inventory.".into());
        }
        let value = serde_json::to_value(&reply)
            .map_err(|_| Response::error(503, "Failed to encode provider reply", cors_origin.clone()))?;
        Ok(Response::json(200, &value, cors_origin))
    }

    fn handle_static(&self, method: &str, path: &str, body: &[u8]) -> Result<Response, Response> {
        if method != "GET" {
            return Err(Response::error(405, "Use GET", None));
        }
        if !body.is_empty() {
            return Err(Response::error(400, "This request takes no body", None));
        }
        let Some(root) = &self.static_dir else {
            return Err(Response::error(404, "No such resource", None));
        };
        let rel = if path == "/" { "index.html" } else { path.trim_start_matches('/') };
        if rel.is_empty() || rel.contains('\\') || rel.contains('%') || rel.contains('\0') {
            return Err(Response::error(404, "No such resource", None));
        }
        let rel_path = Path::new(rel);
        if rel_path.components().any(|component| !matches!(component, Component::Normal(_))) {
            return Err(Response::error(404, "No such resource", None));
        }
        let candidate = root.join(rel_path);
        let canonical = fs::canonicalize(&candidate).map_err(|_| Response::error(404, "No such resource", None))?;
        if !canonical.starts_with(root) {
            return Err(Response::error(404, "No such resource", None));
        }
        let metadata = fs::metadata(&canonical).map_err(|_| Response::error(404, "No such resource", None))?;
        if !metadata.is_file() || metadata.len() > MAX_STATIC_BYTES {
            return Err(Response::error(404, "No such resource", None));
        }
        let bytes = fs::read(&canonical).map_err(|_| Response::error(404, "No such resource", None))?;
        let (content_type, cache_control) = content_type_for(&canonical);
        Ok(Response { status: 200, content_type, cache_control, cors_origin: None, preflight: false, body: bytes })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use boxcraft_engine::{Definition, Manager};
    use boxcraft_remote::{Operation, Power};
    use std::net::{IpAddr, Ipv4Addr};
    use tempfile::TempDir;

    const TOKEN: &str = "0123456789abcdef0123456789abcdef";

    fn start_test_server(
        allow_power: bool,
        allow_origins: Vec<String>,
        with_static: bool,
    ) -> (u16, TempDir, boxcraft_engine::MachineId) {
        start_test_server_with_preview(allow_power, false, allow_origins, with_static)
    }

    fn start_test_server_with_preview(
        allow_power: bool,
        allow_preview: bool,
        allow_origins: Vec<String>,
        with_static: bool,
    ) -> (u16, TempDir, boxcraft_engine::MachineId) {
        let dir = tempfile::tempdir().unwrap();
        let library = dir.path().join("library.json");
        let mut manager = Manager::open(Some(library.clone())).unwrap();
        let id = manager.create(Definition { name: "Web Guest".into(), ..Default::default() }).unwrap();
        let token_file = dir.path().join("token");
        fs::write(&token_file, format!("{TOKEN}\n")).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&token_file, fs::Permissions::from_mode(0o600)).unwrap();
        }
        let static_dir = if with_static {
            let web = dir.path().join("web");
            fs::create_dir(&web).unwrap();
            fs::write(web.join("index.html"), "<!doctype html><title>BoxCraft Web</title>").unwrap();
            Some(web)
        } else {
            None
        };
        let (server, listener) = prepare(Config {
            listen: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            allow_remote_bind: false,
            token_file,
            library: Some(library),
            allow_power,
            allow_preview,
            allow_origins,
            static_dir,
        })
        .unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || server.run(listener));
        (port, dir, id)
    }

    fn exchange(port: u16, raw: &str) -> (u16, String, String) {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        let _ = stream.write_all(raw.as_bytes());
        let mut text = String::new();
        stream.read_to_string(&mut text).unwrap();
        let (head, body) = text.split_once("\r\n\r\n").unwrap();
        let status = head[9..12].parse().unwrap();
        (status, head.to_owned(), body.to_owned())
    }

    #[test]
    fn refuses_non_loopback_bind_without_explicit_opt_in() {
        let dir = tempfile::tempdir().unwrap();
        let result = prepare(Config {
            listen: SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0),
            allow_remote_bind: false,
            token_file: dir.path().join("token"),
            library: None,
            allow_power: false,
            allow_preview: false,
            allow_origins: Vec::new(),
            static_dir: None,
        });
        assert!(result.is_err());
    }

    #[test]
    fn enforces_auth_cors_and_serves_host_and_list_over_http() {
        let (port, _dir, id) = start_test_server(false, vec!["https://web.example.com".into()], false);

        // Missing token is rejected.
        let body = serde_json::to_string(&Request::new(Operation::Host {})).unwrap();
        let (status, _, _) = exchange(
            port,
            &format!(
                "POST {RPC_PATH} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            ),
        );
        assert_eq!(status, 401);

        // Foreign Origin is rejected before auth.
        let (status, _, _) = exchange(
            port,
            &format!("OPTIONS {RPC_PATH} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: https://evil.example\r\n\r\n"),
        );
        assert_eq!(status, 403);

        // Allowed Origin succeeds on preflight.
        let (status, head, _) = exchange(
            port,
            &format!(
                "OPTIONS {RPC_PATH} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: https://web.example.com\r\n\r\n"
            ),
        );
        assert_eq!(status, 204);
        assert!(head.contains("Access-Control-Allow-Origin: https://web.example.com"));

        // Authenticated Host and List succeed; read-only Power returns protocol error.
        let (status, head, resp) = exchange(
            port,
            &format!(
                "POST {RPC_PATH} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: https://web.example.com\r\nAuthorization: Bearer {TOKEN}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            ),
        );
        assert_eq!(status, 200);
        assert!(head.contains("Access-Control-Allow-Origin: https://web.example.com"));
        let reply: Reply = serde_json::from_str(&resp).unwrap();
        assert_eq!(reply.version, PROTOCOL_VERSION);
        assert_eq!(reply.result.unwrap()["operations"]["power"], false);

        let power_body =
            serde_json::to_string(&Request::new(Operation::Power { id, action: Power::Shutdown, confirm: false }))
                .unwrap();
        let (status, _, resp) = exchange(
            port,
            &format!(
                "POST {RPC_PATH} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {TOKEN}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{power_body}",
                power_body.len()
            ),
        );
        assert_eq!(status, 200);
        let reply: Reply = serde_json::from_str(&resp).unwrap();
        assert!(reply.result.is_err());
    }

    #[test]
    fn authenticated_persistent_server_reports_native_host_power_capability() {
        let (port, _dir, id) = start_test_server(true, Vec::new(), false);
        let body = serde_json::to_string(&Request::new(Operation::Host {})).unwrap();
        let (status, _, resp) = exchange(
            port,
            &format!(
                "POST {RPC_PATH} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {TOKEN}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            ),
        );
        assert_eq!(status, 200);
        let reply: Reply = serde_json::from_str(&resp).unwrap();
        let result = reply.result.unwrap();
        let supported = matches!(
            (std::env::consts::OS, std::env::consts::ARCH),
            ("linux", "x86_64") | ("macos", "aarch64") | ("windows", "x86_64")
        );
        assert_eq!(result["operations"]["managed_state"], supported);
        assert_eq!(result["operations"]["power"], supported);
        let body = serde_json::to_string(&Request::new(Operation::Status { id })).unwrap();
        let (status, _, resp) = exchange(
            port,
            &format!(
                "POST {RPC_PATH} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {TOKEN}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            ),
        );
        assert_eq!(status, 200);
        let reply: Reply = serde_json::from_str(&resp).unwrap();
        let result = reply.result.unwrap();
        if supported {
            assert_eq!(result["state"], "off");
        } else {
            assert!(result["state"].is_null());
        }
    }

    #[test]
    fn guest_preview_has_an_independent_grant_and_rejects_unknown_machines() {
        let request = |port, op| {
            let body = serde_json::to_string(&Request::new(op)).unwrap();
            let (status, _, response) = exchange(
                port,
                &format!(
                    "POST {RPC_PATH} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {TOKEN}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                ),
            );
            assert_eq!(status, 200);
            serde_json::from_str::<Reply>(&response).unwrap().result
        };
        let (port, _dir, id) = start_test_server(true, Vec::new(), false);
        assert_eq!(request(port, Operation::Host {}).unwrap()["operations"]["preview"], false);
        assert!(request(port, Operation::Preview { id }).unwrap_err().contains("not enabled"));
        let (port, _dir, _) = start_test_server_with_preview(false, true, Vec::new(), false);
        let host = request(port, Operation::Host {}).unwrap();
        assert_eq!(host["operations"]["preview"], host["operations"]["managed_state"]);
        assert_eq!(host["operations"]["power"], false);
        assert!(request(port, Operation::Preview { id }).is_err());
    }

    #[test]
    fn static_dir_serves_index_and_blocks_traversal() {
        let (port, dir, _id) = start_test_server(false, Vec::new(), true);
        fs::write(dir.path().join("web").join("app.js"), "console.log('ok');").unwrap();
        let (status, head, body) = exchange(port, &format!("GET / HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"));
        assert_eq!(status, 200);
        assert!(head.contains("Content-Type: text/html; charset=utf-8"));
        assert!(body.contains("BoxCraft Web"));

        let (status, head, _) = exchange(port, &format!("GET /app.js HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"));
        assert_eq!(status, 200);
        assert!(head.contains("Content-Type: text/javascript; charset=utf-8"));

        // Same-origin RPC request succeeds when serving static UI without --allow-origin.
        let body = serde_json::to_string(&Request::new(Operation::List {})).unwrap();
        let (status, head, _) = exchange(
            port,
            &format!(
                "POST {RPC_PATH} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: http://127.0.0.1:{port}\r\nAuthorization: Bearer {TOKEN}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            ),
        );
        assert_eq!(status, 200);
        assert!(head.contains(&format!("Access-Control-Allow-Origin: http://127.0.0.1:{port}")));

        let (status, _, _) = exchange(port, &format!("GET /../token HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"));
        assert_eq!(status, 404);
        let (status, _, _) = exchange(port, &format!("GET /%2e%2e HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"));
        assert_eq!(status, 404);
        let (status, _, _) = exchange(port, &format!("GET /missing.js HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"));
        assert_eq!(status, 404);
        let (status, _, _) = exchange(port, &format!("POST / HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"));
        assert_eq!(status, 405);
        let (status, _, _) =
            exchange(port, &format!("GET / HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Length: 2\r\n\r\nhi"));
        assert_eq!(status, 400);
    }

    #[test]
    fn enforces_http_protocol_validation_and_helpers() {
        let (port, _dir, _id) = start_test_server(false, Vec::new(), false);

        // Bad Host header is refused on loopback listener.
        let (status, _, _) = exchange(port, "GET / HTTP/1.1\r\nHost: evil.example\r\n\r\n");
        assert_eq!(status, 403);

        // Missing resource without static dir.
        let (status, _, _) = exchange(port, &format!("GET / HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"));
        assert_eq!(status, 404);

        // Malformed request, repeated header, chunked encoding, invalid Content-Length, oversized body.
        let (status, _, _) = exchange(port, "NOT_HTTP\r\n\r\n");
        assert_eq!(status, 400);
        let (status, _, _) =
            exchange(port, &format!("GET / HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nHost: 127.0.0.1:{port}\r\n\r\n"));
        assert_eq!(status, 400);
        let (status, _, _) = exchange(
            port,
            &format!("POST {RPC_PATH} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nTransfer-Encoding: chunked\r\n\r\n"),
        );
        assert_eq!(status, 400);
        let (status, _, _) = exchange(
            port,
            &format!("POST {RPC_PATH} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Length: nope\r\n\r\n"),
        );
        assert_eq!(status, 400);
        let (status, _, _) = exchange(
            port,
            &format!(
                "POST {RPC_PATH} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Length: {}\r\n\r\n",
                MAX_REQUEST + 1
            ),
        );
        assert_eq!(status, 413);

        // RPC method / origin / media type / JSON / version checks.
        let (status, _, _) = exchange(port, &format!("GET {RPC_PATH} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"));
        assert_eq!(status, 405);
        let (status, _, _) = exchange(port, &format!("OPTIONS {RPC_PATH} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"));
        assert_eq!(status, 403);
        let (status, _, _) = exchange(
            port,
            &format!(
                "POST {RPC_PATH} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {TOKEN}\r\nContent-Type: text/plain\r\nContent-Length: 2\r\n\r\n{{}}"
            ),
        );
        assert_eq!(status, 415);
        let (status, _, _) = exchange(
            port,
            &format!(
                "POST {RPC_PATH} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {TOKEN}\r\nContent-Type: application/json\r\nContent-Length: 3\r\n\r\n{{bad"
            ),
        );
        assert_eq!(status, 400);
        let bad_ver = r#"{"version":99,"command":{"operation":"host"}}"#;
        let (status, _, _) = exchange(
            port,
            &format!(
                "POST {RPC_PATH} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {TOKEN}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{bad_ver}",
                bad_ver.len()
            ),
        );
        assert_eq!(status, 400);

        // Helper coverage for content types, loopback host matching, and origin matching.
        for (file, expected) in [
            ("a.html", "text/html; charset=utf-8"),
            ("a.js", "text/javascript; charset=utf-8"),
            ("a.wasm", "application/wasm"),
            ("a.css", "text/css; charset=utf-8"),
            ("a.png", "image/png"),
            ("a.svg", "image/svg+xml"),
            ("a.ico", "image/x-icon"),
            ("a.txt", "text/plain; charset=utf-8"),
            ("a.json", "application/json"),
            ("a.bin", "application/octet-stream"),
        ] {
            assert_eq!(content_type_for(Path::new(file)).0, expected);
        }
        assert!(host_matches_loopback("localhost:8698", 8698));
        assert!(host_matches_loopback("[::1]:8698", 8698));
        assert!(!host_matches_loopback("127.0.0.1:9999", 8698));
        assert!(origin_matches_host("https://vm.example.com:8698", "vm.example.com:8698"));
        assert!(!origin_matches_host("not-an-origin", "vm.example.com"));
    }

    #[test]
    fn creates_and_validates_token_files_and_prepare_errors() {
        let dir = tempfile::tempdir().unwrap();
        let token_path = dir.path().join("auto.token");
        let generated = load_or_create_token(&token_path).unwrap();
        assert_eq!(generated.len(), 64);
        assert_eq!(load_or_create_token(&token_path).unwrap().as_str(), generated.as_str());

        let short_path = dir.path().join("short.token");
        fs::write(&short_path, "too-short\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&short_path, fs::Permissions::from_mode(0o600)).unwrap();
        }
        assert!(load_or_create_token(&short_path).is_err());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let public_path = dir.path().join("public.token");
            fs::write(&public_path, format!("{TOKEN}\n")).unwrap();
            fs::set_permissions(&public_path, fs::Permissions::from_mode(0o644)).unwrap();
            assert!(load_or_create_token(&public_path).is_err());
        }

        // Invalid --allow-origin and invalid --static-dir configurations fail in prepare().
        let bad_origin = prepare(Config {
            listen: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            allow_remote_bind: false,
            token_file: token_path.clone(),
            library: None,
            allow_power: false,
            allow_preview: false,
            allow_origins: vec!["https://web.example.com/with-path".into()],
            static_dir: None,
        });
        assert!(bad_origin.is_err());

        let empty_dir = dir.path().join("empty_static");
        fs::create_dir(&empty_dir).unwrap();
        let missing_index = prepare(Config {
            listen: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            allow_remote_bind: false,
            token_file: token_path.clone(),
            library: None,
            allow_power: false,
            allow_preview: false,
            allow_origins: Vec::new(),
            static_dir: Some(empty_dir),
        });
        assert!(missing_index.is_err());

        let not_a_dir = prepare(Config {
            listen: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            allow_remote_bind: false,
            token_file: token_path,
            library: None,
            allow_power: false,
            allow_preview: false,
            allow_origins: Vec::new(),
            static_dir: Some(short_path),
        });
        assert!(not_a_dir.is_err());

        // Refuses placing --token-file inside --static-dir (both absent and existing token files).
        let web_dir = dir.path().join("public_web");
        fs::create_dir(&web_dir).unwrap();
        fs::write(web_dir.join("index.html"), "<!doctype html>").unwrap();
        let token_inside_static = web_dir.join("secret.token");
        let inside_absent = prepare(Config {
            listen: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0),
            allow_remote_bind: false,
            token_file: token_inside_static.clone(),
            library: None,
            allow_power: false,
            allow_preview: false,
            allow_origins: Vec::new(),
            static_dir: Some(web_dir),
        });
        assert!(inside_absent.is_err());
        assert!(!token_inside_static.exists(), "must refuse before creating a token file inside --static-dir");
    }
}
