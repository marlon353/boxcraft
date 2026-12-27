//! Curated, versioned sources. Only a catalog ID can initiate a transfer.
use boxcraft_model::Architecture;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

#[path = "images.rs"]
mod images;
pub use images::IMAGES;

mod direct_iso;
pub use direct_iso::{download_iso, iso_filename};
mod rate;
mod refusal;
mod resume;
mod rolling;
pub use rate::TransferRate;
pub use rolling::{ROLLING_INSTALLERS, RollingImage, RollingSource};
mod restore;
pub use restore::{download_restore, restore_filename, restore_size};

#[derive(Serialize, Debug)]
pub struct Image {
    pub id: &'static str,
    pub name: &'static str,
    pub arch: Architecture,
    pub url: &'static str,
    pub download_size: u64,
    pub sha256: &'static str,
    pub filename: &'static str,
    pub iso_size: u64,
    pub iso_sha256: &'static str,
}

/// The VirtIO driver disc for Windows guests, as the Fedora Project's virtio-win packaging publishes
/// it under "stable". It is fetched and checked like an installer and is never listed as one.
/// BoxCraft neither bundles nor redistributes it. See docs/CATALOG.md for how the pin was made.
pub static DRIVER_DISCS: &[Image] = &[Image {
    id: VIRTIO_WIN,
    name: "VirtIO drivers for Windows 0.1.302",
    // One disc carries the x86, x86-64 and Arm64 drivers. This is the architecture that needs it here.
    arch: Architecture::Aarch64,
    url: "https://fedorapeople.org/groups/virt/virtio-win/direct-downloads/archive-virtio/virtio-win-0.1.302-1/virtio-win-0.1.302.iso",
    download_size: 877373440,
    sha256: "303f7ae40dad495d6ae474fdc571df58958a4dbc5c37a522d80f9a203867949d",
    filename: "virtio-win-0.1.302.iso",
    iso_size: 877373440,
    iso_sha256: "303f7ae40dad495d6ae474fdc571df58958a4dbc5c37a522d80f9a203867949d",
}];
/// The catalog ID of the driver disc.
pub const VIRTIO_WIN: &str = "virtio-win";

/// The pinned driver disc.
pub fn virtio_win() -> &'static Image {
    &DRIVER_DISCS[0]
}

/// Why a download or a local image does not match its pin.
const MISMATCH: &str = "Size or SHA-256 mismatch. Check the catalog version or choose a different directory.";

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;
type Progress<'a> = dyn FnMut(&'static str, u64, u64) -> bool + 'a;

pub(crate) fn transfer(
    mut source: impl Read,
    mut target: impl Write,
    size: u64,
    digest: &str,
    phase: &'static str,
    progress: &mut Progress<'_>,
) -> Result<()> {
    let mut hash = Sha256::new();
    let mut buf = vec![0; 256 * 1024];
    let mut n = 0;
    loop {
        if !progress(phase, n, size) {
            return Err("Cancelled".into());
        }
        let count = source.read(&mut buf)?;
        if count == 0 {
            break;
        }
        n += count as u64;
        if n > size {
            return Err("Image exceeds catalog size".into());
        }
        hash.update(&buf[..count]);
        target.write_all(&buf[..count])?;
    }
    if n != size || hex(&hash.finalize()) != digest {
        return Err(MISMATCH.into());
    }
    target.flush()?;
    Ok(())
}

/// Lowercase hex, the form the catalog pins and checksum files use.
pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The suffix of a transfer that has not finished: a visible file beside its destination, so an interrupted
/// download is recognisable and the next download of the same image replaces it instead of adding another.
/// The download itself is kept by craft-update as `NAME.SIZE.part`, which the next download resumes.
const PARTIAL_SUFFIX: &str = ".boxcraft-partial";
/// The suffix of the empty file a download holds locked, so a second download of the same image is refused.
const LOCK_SUFFIX: &str = ".boxcraft-lock";

/// Open the file a transfer to `dir/name` writes until it is checked, emptied if an earlier, interrupted
/// transfer left one. It is removed when dropped unless persisted. A second transfer of the same image
/// is refused while the first runs.
pub(crate) fn partial(dir: &Path, name: &str) -> Result<tempfile::NamedTempFile> {
    let file = locked(dir.join(format!("{name}{PARTIAL_SUFFIX}")))?;
    file.as_file().set_len(0)?;
    Ok(file)
}

/// Hold `dir/NAME.boxcraft-lock` while the download of `name` runs. It is removed when dropped.
pub(super) fn claim(dir: &Path, name: &str) -> Result<tempfile::NamedTempFile> {
    locked(dir.join(format!("{name}{LOCK_SUFFIX}")))
}

/// Open `path`, creating it, and lock it, or refuse when another transfer holds it.
fn locked(path: PathBuf) -> Result<tempfile::NamedTempFile> {
    let mut options = fs::OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut options, rustix::fs::OFlags::NOFOLLOW.bits() as i32);
    // Allow the rename and removal of an open file, as the platform's own temporary files do.
    #[cfg(windows)]
    std::os::windows::fs::OpenOptionsExt::share_mode(&mut options, 0x7);
    let mut tries = 0;
    let file = loop {
        match path.symlink_metadata() {
            Ok(metadata) if !metadata.is_file() => {
                return Err(format!("{} is in the way of the download. Move it and try again.", path.display()).into());
            }
            Err(err) if err.kind() != io::ErrorKind::NotFound => return Err(err.into()),
            _ => {}
        }
        // Opened again for each try: a download that ended meanwhile has renamed or removed its file.
        let file = options.open(&path)?;
        match file.try_lock() {
            Ok(()) => break file,
            // `is_downloading` asks for the lock for an instant, which is no other download.
            Err(fs::TryLockError::WouldBlock) if tries < 10 => tries += 1,
            Err(fs::TryLockError::WouldBlock) => return Err("This image is already downloading".into()),
            // A filesystem without locks still gets the visible, replaced partial file.
            Err(fs::TryLockError::Error(err)) if err.kind() == io::ErrorKind::Unsupported => break file,
            Err(fs::TryLockError::Error(err)) => return Err(err.into()),
        }
        drop(file);
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    Ok(tempfile::NamedTempFile::from_parts(file, tempfile::TempPath::try_from_path(path)?))
}

/// Whether the file at `path` belongs to a download that is running now: its lock, or the bytes it has so
/// far. False for what an interrupted download left behind.
pub fn is_downloading(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|name| name.to_str()) else { return false };
    let lock = if name.ends_with(LOCK_SUFFIX) || name.ends_with(PARTIAL_SUFFIX) {
        path.to_path_buf()
    } else if let Some((image, size)) = name.strip_suffix(".part").and_then(|rest| rest.rsplit_once('.'))
        && size.parse::<u64>().is_ok()
    {
        path.with_file_name(format!("{image}{LOCK_SUFFIX}"))
    } else {
        return false;
    };
    // Opening anything but a regular file could wait, or follow a link.
    lock.symlink_metadata().is_ok_and(|meta| meta.is_file())
        && File::open(lock).is_ok_and(|file| matches!(file.try_lock_shared(), Err(fs::TryLockError::WouldBlock)))
}

/// The system Downloads folder, or the library's media directory on hosts with no such folder.
pub fn download_directory(fallback: &Path) -> PathBuf {
    directories::UserDirs::new()
        .and_then(|dirs| dirs.download_dir().map(Path::to_path_buf))
        .unwrap_or_else(|| fallback.to_path_buf())
}

fn image_for(id: &str) -> Result<&'static Image> {
    IMAGES.iter().chain(DRIVER_DISCS).find(|i| i.id == id).ok_or_else(|| "Unknown catalog ID".into())
}

/// Whether the file at `path` is the pinned image `id`, byte for byte. Nothing is fetched or changed.
pub fn verify_pinned(id: &str, path: &Path, progress: &mut Progress<'_>) -> Result<bool> {
    verify_file(image_for(id)?, path, progress)
}

/// Check a previously downloaded catalog ISO without contacting the network or changing any files.
/// A missing ISO is not an error. A nonregular or mismatched destination is left untouched.
pub fn verify_cached(id: &str, dir: &Path, progress: &mut Progress<'_>) -> Result<Option<PathBuf>> {
    let image = image_for(id)?;
    let path = dir.join(image.filename);
    if verify_file(image, &path, progress)? { Ok(Some(path)) } else { Ok(None) }
}

fn verify_file(image: &Image, path: &Path, progress: &mut Progress<'_>) -> Result<bool> {
    verify_path(path, image.iso_size, image.iso_sha256, progress)
}

pub(super) fn verify_path(path: &Path, size: u64, sha256: &str, progress: &mut Progress<'_>) -> Result<bool> {
    match path.symlink_metadata() {
        Ok(metadata) if metadata.is_file() => {}
        Ok(_) => return Err("Destination must be a regular file".into()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err.into()),
    }
    let file = File::open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Err("Destination must be a regular file".into());
    }
    if metadata.len() != size {
        return Err(MISMATCH.into());
    }
    transfer(file.take(size.saturating_add(1)), io::sink(), size, sha256, "Checking existing image", progress)?;
    Ok(true)
}

/// Download the catalog image `id` into `dir`, or keep the copy already there when it matches its checksum.
/// Pinned images verify against BoxCraft's bundled digest; rolling entries resolve their current publisher
/// build on demand. An interrupted resumable download continues where it stopped, in this run or the next.
pub fn download(id: &str, dir: &Path, progress: &mut Progress<'_>) -> Result<PathBuf> {
    if let Ok(image) = image_for(id) {
        let path = dir.join(image.filename);
        fs::create_dir_all(dir)?;
        if verify_file(image, &path, progress)? {
            return Ok(path);
        }
        return fetch(image, dir, progress);
    }
    if let Some(rolling) = rolling::image_for(id) {
        return rolling::download(rolling, dir, progress);
    }
    Err("Unknown catalog ID".into())
}

/// Fetch `image` into `dir` through craft-update's resumable downloader, then extract its ISO if it is zipped.
fn fetch(image: &Image, dir: &Path, progress: &mut Progress<'_>) -> Result<PathBuf> {
    let path = dir.join(image.filename);
    let zipped = image.url.ends_with(".zip");
    let download_name = if zipped { format!("{}.zip", image.filename) } else { image.filename.to_owned() };
    let _claim = claim(dir, &download_name)?;
    let fetched = dir.join(&download_name);
    resume::download(image.url, &fetched, image.download_size, image.sha256, progress)?;
    if !zipped {
        return Ok(path);
    }
    // The archive is only a carrier: it goes once its ISO is out, or the extraction fails.
    let archive = tempfile::TempPath::try_from_path(&fetched)?;
    let mut zip = craft_zip::SeekableArchive::open(
        File::open(&archive)?,
        craft_zip::SeekableLimits { max_entries: 8, max_metadata_bytes: 65536, max_total_bytes: image.iso_size },
    )?;
    let entry = zip.open_entry(image.filename, image.iso_size)?.ok_or("Missing installation ISO")?;
    let mut iso = partial(dir, image.filename)?;
    transfer(entry, &mut iso, image.iso_size, image.iso_sha256, "Extracting verified ISO", progress)?;
    if !progress("Saving", image.iso_size, image.iso_size) {
        return Err("Cancelled".into());
    }
    iso.as_file().sync_all()?;
    iso.persist_noclobber(&path)?;
    drop(archive);
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listing_the_media_does_not_refuse_a_download_that_starts() {
        let dir = tempfile::tempdir().unwrap();
        // What an interrupted download left: the lock file, held by nobody.
        let left = dir.path().join(format!("a.iso{LOCK_SUFFIX}"));
        let done = std::sync::atomic::AtomicBool::new(false);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                while !done.load(std::sync::atomic::Ordering::Relaxed) {
                    is_downloading(&left);
                }
            });
            let refused = (0..300).find_map(|_| {
                File::create(&left).unwrap();
                claim(dir.path(), "a.iso").err()
            });
            done.store(true, std::sync::atomic::Ordering::Relaxed);
            assert!(refused.is_none(), "{refused:?}");
        });
    }

    #[test]
    fn waiting_for_a_download_that_finishes_leaves_its_image_alone() {
        let dir = tempfile::tempdir().unwrap();
        let first = partial(dir.path(), "a.iso").unwrap();
        first.as_file().try_clone().unwrap().write_all(b"finished").unwrap();
        let image = dir.path().join("a.iso");
        std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(std::time::Duration::from_millis(50));
                drop(first.persist(&image).unwrap());
            });
            let _ = partial(dir.path(), "a.iso");
        });
        assert_eq!(fs::read(&image).unwrap(), b"finished");
    }

    /// The packaging scripts fetch and check the same disc this catalog pins.
    #[test]
    fn the_packaging_scripts_pin_the_catalog_driver_disc() {
        let disc = super::virtio_win();
        for (name, script) in [
            ("extract.sh", include_str!("../../../packaging/virtio-win/extract.sh")),
            ("package.ps1", include_str!("../../../packaging/windows/package.ps1")),
        ] {
            for pin in [disc.url, disc.sha256, disc.filename] {
                assert!(script.contains(pin), "{name} does not pin {pin}");
            }
        }
    }
    #[test]
    fn pinned_stream_rejects_wrong_content_truncation_excess_and_cancellation() {
        let digest = hex(&Sha256::digest(b"abc"));
        assert_eq!(digest, "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        for bytes in [&b"ab"[..], b"abcd", b"xyz", b"abc"] {
            assert_eq!(transfer(bytes, Vec::new(), 3, &digest, "test", &mut |_, _, _| true).is_ok(), bytes == b"abc");
        }
        assert!(transfer(&b"abc"[..], Vec::new(), 3, &digest, "test", &mut |_, _, _| false).is_err());
    }
    #[test]
    fn local_verification_distinguishes_missing_matched_mismatched_and_unreadable() {
        let dir = tempfile::tempdir().unwrap();
        let absent = dir.path().join("untouched");
        assert_eq!(verify_cached(IMAGES[0].id, &absent, &mut |_, _, _| true).unwrap(), None);
        assert!(!absent.exists());

        const DIGEST: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        let image = Image { iso_size: 3, iso_sha256: DIGEST, ..IMAGES[0] };
        let path = dir.path().join("iso");
        let mut progress = |phase, read, total| {
            assert_eq!(phase, "Checking existing image");
            assert!(read <= total);
            true
        };
        fs::write(&path, b"abc").unwrap();
        assert!(verify_file(&image, &path, &mut progress).unwrap());
        assert!(verify_file(&image, &path, &mut |_, _, _| false).is_err());
        for wrong in [&b"ab"[..], b"abcd", b"xyz"] {
            fs::write(&path, wrong).unwrap();
            assert!(verify_file(&image, &path, &mut progress).is_err());
            assert_eq!(fs::read(&path).unwrap(), wrong);
        }
        assert!(verify_file(&image, dir.path(), &mut progress).is_err());
        assert!(verify_cached("not-in-the-catalog", dir.path(), &mut progress).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn local_verification_refuses_all_symlinks() {
        let image = &IMAGES[0];
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(image.filename);
        let target = dir.path().join("target");
        std::os::unix::fs::symlink(&target, &path).unwrap();
        assert!(verify_cached(image.id, dir.path(), &mut |_, _, _| true).is_err());
        fs::write(&target, b"elsewhere").unwrap();
        assert!(verify_cached(image.id, dir.path(), &mut |_, _, _| true).is_err());
        assert_eq!(fs::read(&target).unwrap(), b"elsewhere");
    }

    #[test]
    fn an_interrupted_transfer_leaves_one_visible_partial_that_the_next_replaces() {
        let dir = tempfile::tempdir().unwrap();
        let entries = || fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().file_name()).collect::<Vec<_>>();
        // What an interrupted transfer, one whose process ended, left behind.
        // Through a clone of the locked handle, as the ZIP extraction reads: on Windows the lock refuses
        // every other handle.
        let first = partial(dir.path(), "image.iso").unwrap();
        first.as_file().try_clone().unwrap().write_all(b"stale bytes").unwrap();
        let (_, left) = first.keep().unwrap();
        let name = left.file_name().unwrap().to_string_lossy().into_owned();
        assert!(name.starts_with("image.iso") && !name.starts_with('.'), "{name} is hidden or unrecognisable");

        let next = partial(dir.path(), "image.iso").unwrap();
        assert_eq!(next.path(), left);
        assert_eq!(entries().len(), 1, "partials pile up: {:?}", entries());
        let mut kept = Vec::new();
        next.as_file().try_clone().unwrap().read_to_end(&mut kept).unwrap();
        assert!(kept.is_empty(), "the stale bytes were kept");
        // A second transfer of the same image while one runs must not share its file.
        assert!(partial(dir.path(), "image.iso").is_err());
        drop(next);
        assert!(entries().is_empty(), "a failed or cancelled transfer left {:?}", entries());
    }

    #[test]
    fn a_folder_in_the_place_of_a_partial_is_refused_and_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join(format!("image.iso{PARTIAL_SUFFIX}"));
        fs::create_dir(&folder).unwrap();
        fs::write(folder.join("kept"), b"mine").unwrap();
        assert!(partial(dir.path(), "image.iso").is_err());
        assert_eq!(fs::read(folder.join("kept")).unwrap(), b"mine");
    }

    /// A server on this computer that hands each request to `answer` with its number and the first byte its
    /// `Range` header asks for, and sends that byte, or None for no range, on the channel it returns.
    fn serve(
        answer: impl Fn(usize, Option<u64>, &mut std::net::TcpStream) + Send + 'static,
    ) -> (String, std::sync::mpsc::Receiver<Option<u64>>) {
        use std::io::BufRead;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/image.iso", listener.local_addr().unwrap());
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for (n, stream) in listener.incoming().enumerate() {
                let mut stream = stream.unwrap();
                let mut request = io::BufReader::new(stream.try_clone().unwrap());
                let mut range = None;
                loop {
                    let mut line = String::new();
                    request.read_line(&mut line).unwrap();
                    if line.trim().is_empty() {
                        break;
                    }
                    let line = line.to_ascii_lowercase();
                    if let Some(bytes) = line.strip_prefix("range: bytes=") {
                        range = bytes.split('-').next().and_then(|start| start.trim().parse::<u64>().ok());
                    }
                }
                let _ = tx.send(range);
                answer(n, range, &mut stream);
            }
        });
        (url, rx)
    }

    fn served(url: String, content: &[u8], sha256: String) -> Image {
        let size = content.len() as u64;
        let sha256 = String::leak(sha256);
        Image {
            url: String::leak(url),
            download_size: size,
            sha256,
            filename: "image.iso",
            iso_size: size,
            iso_sha256: sha256,
            ..IMAGES[0]
        }
    }

    fn content() -> Vec<u8> {
        (0..300_000u32).map(|i| (i % 251) as u8).collect()
    }

    fn left_in(dir: &Path) -> Vec<std::ffi::OsString> {
        fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name()).collect()
    }

    #[test]
    fn a_dropped_download_resumes_with_a_range_request_instead_of_starting_over() {
        let content = content();
        let len = content.len();
        let cut = len / 3;
        let body = content.clone();
        let (url, ranges) = serve(move |_, range, stream| {
            match range {
                // The first answer promises the whole file and drops the connection a third of the way in.
                None => {
                    write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n").unwrap();
                    stream.write_all(&body[..cut]).unwrap();
                }
                Some(start) => {
                    let start = start as usize;
                    write!(
                        stream,
                        "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{}/{len}\r\nContent-Length: {}\r\n\
                         Connection: close\r\n\r\n",
                        len - 1,
                        len - start
                    )
                    .unwrap();
                    stream.write_all(&body[start..]).unwrap();
                }
            }
            stream.flush().unwrap();
            let _ = stream.shutdown(std::net::Shutdown::Both);
        });
        let image = served(url, &content, hex(&Sha256::digest(&content)));
        let dir = tempfile::tempdir().unwrap();
        // A second download of the same image is refused while one runs, before it asks the server.
        let running = claim(dir.path(), image.filename).unwrap();
        assert!(fetch(&image, dir.path(), &mut |_, _, _| true).is_err());
        assert!(ranges.try_recv().is_err(), "the refused download reached the server");
        drop(running);
        let mut phases = Vec::new();
        let path = fetch(&image, dir.path(), &mut |phase, done, total| {
            assert!(done <= total, "{done} of {total}");
            phases.push(phase);
            true
        })
        .unwrap();
        assert_eq!(fs::read(&path).unwrap(), content);
        assert_eq!(ranges.try_recv().unwrap(), None);
        let resumed = ranges.try_recv().unwrap().expect("the second request asked for a range");
        assert!(resumed > 0 && resumed <= cut as u64, "resumed at {resumed} after {cut} bytes");
        assert!(ranges.try_recv().is_err(), "more requests than a resume needs");
        assert!(phases.contains(&"Reconnecting"), "the wait to reconnect was not reported: {phases:?}");
        assert_eq!(left_in(dir.path()), [std::ffi::OsString::from("image.iso")]);
    }

    #[test]
    fn a_download_that_fails_its_pin_is_refused_and_leaves_nothing() {
        let content = content();
        let body = content.clone();
        let (url, ranges) = serve(move |_, _, stream| {
            write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).unwrap();
            stream.write_all(&body).unwrap();
        });
        let image = served(url, &content, hex(&Sha256::digest(b"something else")));
        let dir = tempfile::tempdir().unwrap();
        let err = fetch(&image, dir.path(), &mut |_, _, _| true).unwrap_err().to_string();
        assert!(err.contains("SHA-256"), "{err}");
        assert!(left_in(dir.path()).is_empty(), "left {:?}", left_in(dir.path()));
        // Fetched again from the start, never spliced onto the bytes that failed.
        assert!(ranges.try_iter().all(|range| range.is_none()));
    }

    #[test]
    fn an_image_the_server_no_longer_has_is_explained() {
        let (url, _) = serve(|_, _, stream| {
            write!(stream, "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n").unwrap();
        });
        let content = content();
        let image = served(url, &content, hex(&Sha256::digest(&content)));
        let dir = tempfile::tempdir().unwrap();
        let err = fetch(&image, dir.path(), &mut |_, _, _| true).unwrap_err().to_string();
        assert!(err.contains("127.0.0.1") && err.contains("no longer has this image") && err.contains("404"), "{err}");
        assert!(left_in(dir.path()).is_empty(), "left {:?}", left_in(dir.path()));
    }

    #[test]
    fn no_clobber_or_unlisted_sources() {
        let dir = tempfile::tempdir().unwrap();
        let mut ids = std::collections::HashSet::new();
        // A driver disc is fetched under the same rules as an installer.
        for i in IMAGES.iter().chain(DRIVER_DISCS) {
            assert!(ids.insert(i.id) && i.url.starts_with("https://"));
            assert_eq!(i.iso_sha256.len(), 64);
            assert_eq!(i.sha256.len(), 64);
            assert_eq!(Path::new(i.filename).components().count(), 1);
            let path = dir.path().join(i.filename);
            std::fs::write(&path, b"existing").unwrap();
            assert!(download(i.id, dir.path(), &mut |_, _, _| true).is_err());
            assert_eq!(std::fs::read(path).unwrap(), b"existing");
        }
        for rolling in ROLLING_INSTALLERS {
            assert!(ids.insert(rolling.id) && rolling.url.starts_with("https://"), "{}", rolling.id);
        }
        assert!(download("https://example.org", dir.path(), &mut |_, _, _| true).is_err());
    }
}
