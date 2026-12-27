//! Rolling catalog installers that resolve their current image at download time.
use super::{Progress, Result, claim, direct_iso::MAX_ISO_BYTES, iso_filename, refusal, resume, verify_path};
use boxcraft_model::Architecture;
use serde::Serialize;
use std::{
    collections::BTreeMap,
    fs,
    io::Read,
    path::{Path, PathBuf},
    sync::mpsc::{self, RecvTimeoutError},
    time::Duration,
};

/// Upper bound on a publisher `SHA256SUMS` manifest read while resolving a rolling build.
const MAX_SUMS_BYTES: usize = 64 * 1024;
/// Maximum timestamp length accepted in `kde-linux_<digits>.iso` filenames.
const MAX_STAMP_LEN: usize = 16;
/// How often release resolution polls `progress` for cancellation while a request is in flight.
const CANCEL_POLL: Duration = Duration::from_millis(100);

/// How a rolling catalog entry discovers its current installer image.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RollingSource {
    /// A fixed HTTPS URL that always serves the current ISO with no published checksum.
    DirectIso,
    /// A publisher `SHA256SUMS` index beside dated `kde-linux_<timestamp>.iso` builds;
    /// BoxCraft selects the newest image, reads its size with `HEAD`, and checks its SHA-256.
    KdeLinuxTestingSums,
}

/// A rolling catalog entry without a compile-time checksum pin.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
pub struct RollingImage {
    pub id: &'static str,
    pub name: &'static str,
    pub arch: Architecture,
    /// Direct ISO URL for [`RollingSource::DirectIso`], or checksum index URL for
    /// [`RollingSource::KdeLinuxTestingSums`].
    pub url: &'static str,
    pub source: RollingSource,
}

/// Publisher URLs for rolling images without an immutable compile-time pin.
pub const ROLLING_INSTALLERS: &[RollingImage] = &[
    RollingImage {
        id: "kde-nightly",
        name: "KDE Linux Nightly",
        arch: Architecture::X86_64,
        url: "https://kde-linux-images.s3.kde.org/testing/SHA256SUMS",
        source: RollingSource::KdeLinuxTestingSums,
    },
    RollingImage {
        id: "gnome-os-nightly",
        name: "GNOME OS Nightly",
        arch: Architecture::X86_64,
        url: "https://os.gnome.org/download/latest/gnome_os_x86_64.iso",
        source: RollingSource::DirectIso,
    },
    RollingImage {
        id: "gnome-os-nightly-arm",
        name: "GNOME OS Nightly",
        arch: Architecture::Aarch64,
        url: "https://os.gnome.org/download/latest/gnome_os_aarch64.iso",
        source: RollingSource::DirectIso,
    },
];

pub(super) fn image_for(id: &str) -> Option<&'static RollingImage> {
    ROLLING_INSTALLERS.iter().find(|image| image.id == id)
}

pub(super) fn download(image: &RollingImage, dir: &Path, progress: &mut Progress<'_>) -> Result<PathBuf> {
    match image.source {
        RollingSource::DirectIso => super::download_iso(image.url, dir, progress),
        RollingSource::KdeLinuxTestingSums => download_kde_nightly(image.url, dir, progress),
    }
}

#[derive(Debug, Eq, PartialEq)]
struct SumEntry {
    filename: String,
    stamp: String,
    sha256: String,
}

#[derive(Debug, Eq, PartialEq)]
struct ResolvedIso {
    filename: String,
    url: String,
    size: u64,
    sha256: String,
}

fn download_kde_nightly(sums_url: &str, dir: &Path, progress: &mut Progress<'_>) -> Result<PathBuf> {
    let base = base_url(sums_url)?.to_owned();
    let candidates = fetch_kde_candidates(sums_url, progress)?;
    let mut last_gone = None;
    for entry in candidates {
        let iso_url = format!("{base}{}", entry.filename);
        let Some(resolved) = probe_kde_candidate(&iso_url, entry, progress)? else {
            last_gone = Some((iso_url, 404));
            continue;
        };
        fs::create_dir_all(dir)?;
        let path = dir.join(&resolved.filename);
        if verify_path(&path, resolved.size, &resolved.sha256, progress)? {
            return Ok(path);
        }
        let _claim = claim(dir, &resolved.filename)?;
        match resume::download(&resolved.url, &path, resolved.size, &resolved.sha256, progress) {
            Ok(()) => return Ok(path),
            Err(err) if is_gone_error(&err.to_string()) => {
                last_gone = Some((resolved.url, 404));
            }
            Err(err) => return Err(err),
        }
    }
    if let Some((iso_url, status)) = last_gone {
        return Err(refusal::explain(&iso_url, ureq::Error::StatusCode(status)));
    }
    Err("KDE's SHA256SUMS listed no available KDE Linux ISO image.".into())
}

fn is_gone_error(message: &str) -> bool {
    message.contains("no longer has this image")
}

/// Run a short bounded network step off the caller's thread so `progress` cancellation returns within [`CANCEL_POLL`].
fn run_cancellable<T: Send + 'static>(
    phase: &'static str,
    progress: &mut Progress<'_>,
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    if !progress(phase, 0, 0) {
        return Err("Cancelled".into());
    }
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(work());
    });
    loop {
        match rx.recv_timeout(CANCEL_POLL) {
            Ok(result) => return result,
            Err(RecvTimeoutError::Timeout) => {
                if !progress(phase, 0, 0) {
                    return Err("Cancelled".into());
                }
            }
            Err(RecvTimeoutError::Disconnected) => {
                return Err("Release check stopped unexpectedly. Try again.".into());
            }
        }
    }
}

fn agent(url: &str) -> ureq::Agent {
    let config = ureq::Agent::config_builder()
        // Plain HTTP only to this computer: the tests' local server.
        .https_only(!craft_update::http::is_loopback(url))
        .max_redirects(5)
        .timeout_connect(Some(Duration::from_secs(15)))
        .timeout_recv_response(Some(Duration::from_secs(30)))
        .timeout_per_read(Some(Duration::from_secs(30)))
        .timeout_global(Some(Duration::from_secs(60)))
        .build();
    ureq::Agent::new_with_config(config)
}

fn base_url(sums_url: &str) -> Result<&str> {
    let uri: ureq::http::Uri = sums_url.parse()?;
    let allowed_scheme = uri.scheme_str() == Some("https")
        || (craft_update::http::is_loopback(sums_url) && uri.scheme_str() == Some("http"));
    if !allowed_scheme
        || uri.authority().is_none_or(|host| host.as_str().contains('@'))
        || uri.query().is_some()
        || sums_url.contains('#')
    {
        return Err("Rolling checksum index URL must be HTTPS without credentials".into());
    }
    let (prefix, last) = sums_url.rsplit_once('/').ok_or("Rolling checksum index URL has no path")?;
    if last.is_empty() {
        return Err("Rolling checksum index URL must name a checksum file".into());
    }
    Ok(&sums_url[..=prefix.len()])
}

fn kde_iso_stamp(filename: &str) -> Option<&str> {
    let stamp = filename.strip_prefix("kde-linux_")?.strip_suffix(".iso")?;
    ((8..=MAX_STAMP_LEN).contains(&stamp.len()) && stamp.bytes().all(|b| b.is_ascii_digit())).then_some(stamp)
}

fn stamp_sort_key(stamp: &str) -> ([u8; MAX_STAMP_LEN], usize) {
    let mut padded = [b'0'; MAX_STAMP_LEN];
    padded[..stamp.len()].copy_from_slice(stamp.as_bytes());
    (padded, stamp.len())
}

/// Parse KDE Linux `SHA256SUMS`, returning valid `kde-linux_<timestamp>.iso` entries newest first.
fn parse_kde_sums(text: &str) -> Result<Vec<SumEntry>> {
    let mut unique: BTreeMap<String, (String, String)> = BTreeMap::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let mut parts = line.split_whitespace();
        let (Some(digest), Some(raw_name), None) = (parts.next(), parts.next(), parts.next()) else {
            continue;
        };
        let filename = raw_name.strip_prefix('*').unwrap_or(raw_name);
        let Some(stamp) = kde_iso_stamp(filename) else {
            continue;
        };
        if digest.len() != 64 || !digest.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err("KDE's SHA256SUMS contains an invalid SHA-256 digest.".into());
        }
        iso_filename(&format!("https://example.invalid/{filename}"))?;
        let sha256 = digest.to_ascii_lowercase();
        if let Some((_, existing)) = unique.get(filename) {
            if *existing != sha256 {
                return Err("KDE's SHA256SUMS listed conflicting checksums for the same image.".into());
            }
            continue;
        }
        unique.insert(filename.to_owned(), (stamp.to_owned(), sha256));
    }
    let mut entries: Vec<SumEntry> =
        unique.into_iter().map(|(filename, (stamp, sha256))| SumEntry { filename, stamp, sha256 }).collect();
    entries.sort_by(|a, b| {
        stamp_sort_key(&b.stamp).cmp(&stamp_sort_key(&a.stamp)).then_with(|| b.filename.cmp(&a.filename))
    });
    if entries.is_empty() {
        return Err("KDE's SHA256SUMS listed no KDE Linux ISO image.".into());
    }
    Ok(entries)
}

fn fetch_kde_candidates(sums_url: &str, progress: &mut Progress<'_>) -> Result<Vec<SumEntry>> {
    let url = sums_url.to_owned();
    let text = run_cancellable("Checking latest release", progress, move || {
        let client = agent(&url);
        let user_agent = concat!("BoxCraft/", env!("CARGO_PKG_VERSION"));
        let response = client
            .get(&url)
            .header("User-Agent", user_agent)
            .header("Accept-Encoding", "identity")
            .call()
            .map_err(|err| refusal::explain(&url, err))?;
        if response.status() != 200 {
            return Err("The server did not return KDE's SHA256SUMS index.".into());
        }
        let mut raw = Vec::new();
        response.into_body().into_reader().take((MAX_SUMS_BYTES + 1) as u64).read_to_end(&mut raw)?;
        if raw.len() > MAX_SUMS_BYTES {
            return Err("KDE's SHA256SUMS index exceeded the size limit.".into());
        }
        String::from_utf8(raw).map_err(|_| "KDE's SHA256SUMS index was not valid UTF-8.".into())
    })?;
    parse_kde_sums(&text)
}

fn probe_kde_candidate(iso_url: &str, entry: SumEntry, progress: &mut Progress<'_>) -> Result<Option<ResolvedIso>> {
    let url = iso_url.to_owned();
    let expected_sha = entry.sha256.clone();
    let maybe_size = run_cancellable("Checking latest release", progress, move || {
        let client = agent(&url);
        let user_agent = concat!("BoxCraft/", env!("CARGO_PKG_VERSION"));
        let head = match client.head(&url).header("User-Agent", user_agent).header("Accept-Encoding", "identity").call()
        {
            Ok(response) => response,
            Err(ureq::Error::StatusCode(404 | 410)) => return Ok(None),
            Err(err) => return Err(refusal::explain(&url, err)),
        };
        if head.status() != 200 {
            return Err("The server did not return KDE Linux image metadata.".into());
        }
        let headers = head.headers();
        let size: u64 = headers
            .get("content-length")
            .ok_or("KDE's image server did not report the ISO size.")?
            .to_str()?
            .trim()
            .parse()?;
        if size == 0 || size > MAX_ISO_BYTES {
            return Err("KDE Linux image size is out of bounds.".into());
        }
        if let Some(meta_sha) = headers.get("x-amz-meta-x-kde-sha256") {
            let meta_sha = meta_sha.to_str().map_err(|_| "KDE's image checksum header was invalid.")?.trim();
            if !meta_sha.eq_ignore_ascii_case(&expected_sha) {
                return Err("KDE's image metadata disagreed with its SHA256SUMS checksum.".into());
            }
        }
        Ok(Some(size))
    })?;
    Ok(maybe_size.map(|size| ResolvedIso {
        filename: entry.filename,
        url: iso_url.to_owned(),
        size,
        sha256: entry.sha256,
    }))
}

#[cfg(test)]
fn resolve_kde_nightly(sums_url: &str, progress: &mut Progress<'_>) -> Result<ResolvedIso> {
    let base = base_url(sums_url)?;
    let candidates = fetch_kde_candidates(sums_url, progress)?;
    let mut last_gone = None;
    for entry in candidates {
        let iso_url = format!("{base}{}", entry.filename);
        match probe_kde_candidate(&iso_url, entry, progress)? {
            Some(resolved) => return Ok(resolved),
            None => last_gone = Some((iso_url, 404)),
        }
    }
    if let Some((iso_url, status)) = last_gone {
        return Err(refusal::explain(&iso_url, ureq::Error::StatusCode(status)));
    }
    Err("KDE's SHA256SUMS listed no available KDE Linux ISO image.".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::catalog::hex;
    use sha2::{Digest, Sha256};
    use std::io::{BufRead, Write};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    #[test]
    fn parse_kde_sums_selects_newest_valid_iso_and_rejects_hostile_lines() {
        let old = "87aecd6de1ccef734eaab0f4acc7f9130628dcb909ab39a4bd96d72441298774";
        let mid = "03d9f63d2d33c7aa39809c7d718529292e97ee7d519cffc5a83ac1c2e204255b";
        let new = "5F490D0F6D92E123C70154CED1FF8881E9C3D5846C28C983047581EB3CC59459";
        let sums = format!(
            "# comment\n\
             {old}  kde-linux_202612230932.iso\r\n\
             {mid}  legacy/kde-linux_202612290000.iso\n\
             {mid}  ../kde-linux_202612290000.iso\n\
             {mid}  kde-linux_202612290000.raw\n\
             {new} *kde-linux_202612250254.iso\n\
             {mid}  kde-linux_202612240254.iso\n"
        );
        let parsed = parse_kde_sums(&sums).unwrap();
        let names: Vec<_> = parsed.iter().map(|entry| entry.filename.as_str()).collect();
        assert_eq!(names, ["kde-linux_202612250254.iso", "kde-linux_202612240254.iso", "kde-linux_202612230932.iso"]);
        assert_eq!(parsed[0].sha256, new.to_ascii_lowercase());

        // Hostile / invalid inputs fail closed.
        assert!(parse_kde_sums("").is_err());
        assert!(parse_kde_sums(&format!("{old}  unrelated.iso\n")).is_err());
        assert!(parse_kde_sums("deadbeef  kde-linux_202612250254.iso\n").is_err());
        assert!(
            parse_kde_sums(&format!("{old}  kde-linux_202612250254.iso\n{mid}  kde-linux_202612250254.iso\n")).is_err()
        );
    }

    fn serve_routes(handler: impl Fn(&str, &str, &mut std::net::TcpStream) + Send + 'static) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let mut stream = stream;
                let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
                let mut first = String::new();
                if reader.read_line(&mut first).is_err() || first.trim().is_empty() {
                    continue;
                }
                loop {
                    let mut header = String::new();
                    if reader.read_line(&mut header).is_err() || header.trim().is_empty() {
                        break;
                    }
                }
                let mut parts = first.split_whitespace();
                let method = parts.next().unwrap_or_default();
                let path = parts.next().unwrap_or_default();
                handler(method, path, &mut stream);
                let _ = stream.flush();
                let _ = stream.shutdown(std::net::Shutdown::Both);
            }
        });
        base
    }

    #[test]
    fn kde_nightly_resolves_latest_verifies_and_reuses_local_copy() {
        let old_body = b"older kde image payload".to_vec();
        let new_body = b"latest kde linux testing iso bytes".to_vec();
        let old_sha = hex(&Sha256::digest(&old_body));
        let new_sha = hex(&Sha256::digest(&new_body));
        let sums = format!(
            "{old_sha}  kde-linux_202612240254.iso\n\
             {new_sha}  kde-linux_202612250254.iso\n"
        );
        let iso_gets = Arc::new(AtomicUsize::new(0));
        let iso_gets_server = Arc::clone(&iso_gets);
        let new_sha_server = new_sha.clone();
        let base = serve_routes(move |method, path, stream| match (method, path) {
            ("GET", "/testing/SHA256SUMS") => {
                write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sums}", sums.len())
                    .unwrap();
            }
            ("HEAD", "/testing/kde-linux_202612250254.iso") => {
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nx-amz-meta-x-kde-sha256: {new_sha_server}\r\nConnection: close\r\n\r\n",
                    new_body.len()
                )
                .unwrap();
            }
            ("GET", "/testing/kde-linux_202612250254.iso") => {
                iso_gets_server.fetch_add(1, Ordering::Relaxed);
                write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", new_body.len())
                    .unwrap();
                stream.write_all(&new_body).unwrap();
            }
            _ => {
                write!(stream, "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
            }
        });
        let sums_url = format!("{base}/testing/SHA256SUMS");
        let dir = tempfile::tempdir().unwrap();

        let mut phases = Vec::new();
        let first = download_kde_nightly(&sums_url, dir.path(), &mut |phase, _, _| {
            phases.push(phase);
            true
        })
        .unwrap();
        assert_eq!(first, dir.path().join("kde-linux_202612250254.iso"));
        assert_eq!(fs::read(&first).unwrap(), b"latest kde linux testing iso bytes");
        assert!(phases.contains(&"Checking latest release"), "{phases:?}");
        assert_eq!(iso_gets.load(Ordering::Relaxed), 1);

        // Second call sees the same latest release already verified locally and skips downloading the ISO.
        let second = download_kde_nightly(&sums_url, dir.path(), &mut |_, _, _| true).unwrap();
        assert_eq!(second, first);
        assert_eq!(iso_gets.load(Ordering::Relaxed), 1);

        // A mismatched local file at the resolved filename is left untouched and refused.
        fs::write(&first, b"corrupted").unwrap();
        assert!(download_kde_nightly(&sums_url, dir.path(), &mut |_, _, _| true).is_err());
        assert_eq!(fs::read(&first).unwrap(), b"corrupted");
    }

    #[test]
    fn kde_nightly_falls_back_on_missing_newest_and_refuses_metadata_mismatch() {
        let fallback_body = b"previous available kde build".to_vec();
        let fallback_sha = hex(&Sha256::digest(&fallback_body));
        let missing_sha = hex(&Sha256::digest(b"not yet uploaded"));
        let sums = format!(
            "{missing_sha}  kde-linux_202612260254.iso\n\
             {fallback_sha}  kde-linux_202612250254.iso\n"
        );
        let fallback_sha_server = fallback_sha.clone();
        let base = serve_routes(move |method, path, stream| match (method, path) {
            ("GET", "/testing/SHA256SUMS") => {
                write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sums}", sums.len())
                    .unwrap();
            }
            ("HEAD", "/testing/kde-linux_202612250254.iso") => {
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nx-amz-meta-x-kde-sha256: {fallback_sha_server}\r\nConnection: close\r\n\r\n",
                    fallback_body.len()
                )
                .unwrap();
            }
            ("GET", "/testing/kde-linux_202612250254.iso") => {
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    fallback_body.len()
                )
                .unwrap();
                stream.write_all(&fallback_body).unwrap();
            }
            _ => {
                write!(stream, "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let saved =
            download_kde_nightly(&format!("{base}/testing/SHA256SUMS"), dir.path(), &mut |_, _, _| true).unwrap();
        assert_eq!(saved, dir.path().join("kde-linux_202612250254.iso"));

        // Header digest disagreeing with SHA256SUMS fails before downloading.
        let mismatch_sums = format!("{fallback_sha}  kde-linux_202612250254.iso\n");
        let bad_base = serve_routes(move |method, path, stream| match (method, path) {
            ("GET", "/testing/SHA256SUMS") => {
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{mismatch_sums}",
                    mismatch_sums.len()
                )
                .unwrap();
            }
            ("HEAD", "/testing/kde-linux_202612250254.iso") => {
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: 100\r\nx-amz-meta-x-kde-sha256: {missing_sha}\r\nConnection: close\r\n\r\n"
                )
                .unwrap();
            }
            _ => {
                write!(stream, "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .unwrap();
            }
        });
        let err = resolve_kde_nightly(&format!("{bad_base}/testing/SHA256SUMS"), &mut |_, _, _| true)
            .unwrap_err()
            .to_string();
        assert!(err.contains("disagreed"), "{err}");

        // Cancellation stops before contacting the network.
        let cancelled = resolve_kde_nightly("https://invalid.test/testing/SHA256SUMS", &mut |_, _, _| false)
            .unwrap_err()
            .to_string();
        assert_eq!(cancelled, "Cancelled");
    }

    #[test]
    fn kde_nightly_falls_back_when_get_returns_404_after_head_and_cancels_stalled_index() {
        let fallback_body = b"previous available kde build after get 404".to_vec();
        let fallback_sha = hex(&Sha256::digest(&fallback_body));
        let raced_sha = hex(&Sha256::digest(b"disappeared between head and get"));
        let sums = format!(
            "{raced_sha}  kde-linux_202612260254.iso\n\
             {fallback_sha}  kde-linux_202612250254.iso\n"
        );
        let fallback_sha_server = fallback_sha.clone();
        let raced_sha_server = raced_sha.clone();
        let base = serve_routes(move |method, path, stream| match (method, path) {
            ("GET", "/testing/SHA256SUMS") => {
                write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{sums}", sums.len())
                    .unwrap();
            }
            ("HEAD", "/testing/kde-linux_202612260254.iso") => {
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: 32\r\nx-amz-meta-x-kde-sha256: {raced_sha_server}\r\nConnection: close\r\n\r\n"
                )
                .unwrap();
            }
            ("HEAD", "/testing/kde-linux_202612250254.iso") => {
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nx-amz-meta-x-kde-sha256: {fallback_sha_server}\r\nConnection: close\r\n\r\n",
                    fallback_body.len()
                )
                .unwrap();
            }
            ("GET", "/testing/kde-linux_202612250254.iso") => {
                write!(
                    stream,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    fallback_body.len()
                )
                .unwrap();
                stream.write_all(&fallback_body).unwrap();
            }
            _ => {
                write!(stream, "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let saved =
            download_kde_nightly(&format!("{base}/testing/SHA256SUMS"), dir.path(), &mut |_, _, _| true).unwrap();
        assert_eq!(saved, dir.path().join("kde-linux_202612250254.iso"));

        // A stalled SHA256SUMS response stops promptly when progress cancels.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let stalled_url = format!("http://{addr}/testing/SHA256SUMS");
        let connected = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let server_connected = Arc::clone(&connected);
        let (done_tx, done_rx) = mpsc::channel::<()>();
        let server = std::thread::spawn(move || {
            let _stream = listener.accept().ok();
            server_connected.store(true, Ordering::Release);
            let _ = done_rx.recv_timeout(Duration::from_secs(5));
        });
        let mut polls = 0usize;
        let err = fetch_kde_candidates(&stalled_url, &mut |_, _, _| {
            polls += 1;
            !connected.load(Ordering::Acquire) && polls < 50
        })
        .unwrap_err()
        .to_string();
        let _ = done_tx.send(());
        if !connected.load(Ordering::Acquire) {
            let _ = std::net::TcpStream::connect(addr);
        }
        let _ = server.join();
        assert_eq!(err, "Cancelled");
    }
}
