//! Bounded, unpinned direct installer media. This validates a container, not publisher authenticity.
use super::{Progress, Result};
use crate::{ISO_BLOCK_BYTES, ISO_DESCRIPTOR_COUNT, ISO_DESCRIPTOR_OFFSET, iso_primary_descriptor};
use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    time::Duration,
};

pub(super) const MAX_ISO_BYTES: u64 = 16 * 1024 * 1024 * 1024;
const PREFIX_BYTES: usize = ISO_DESCRIPTOR_OFFSET as usize + ISO_DESCRIPTOR_COUNT * ISO_BLOCK_BYTES;
const NOT_AN_ISO: &str = "The server did not return an ISO 9660 image";

/// The literal final component of an HTTPS ISO URL, excluding any query parameters.
/// Do not accept credentials, ambiguous escapes or filenames special on Windows.
pub fn iso_filename(url: &str) -> Result<String> {
    let uri: ureq::http::Uri = url.parse()?;
    if uri.scheme_str() != Some("https") || uri.authority().is_none_or(|host| host.as_str().contains('@')) {
        return Err("Installer URL must be HTTPS without credentials".into());
    }
    let name = uri.path().rsplit('/').next().unwrap_or_default();
    let (stem, ext) = name.rsplit_once('.').ok_or("Installer URL must identify an .iso file")?;
    if !ext.eq_ignore_ascii_case("iso")
        || name.len() > 200
        || !stem.starts_with(|c: char| c.is_ascii_alphanumeric())
        || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b"._+-".contains(&b))
        || is_reserved(stem.split('.').next().unwrap_or_default())
    {
        return Err("Installer URL must identify an .iso file with a safe filename".into());
    }
    Ok(name.to_owned())
}

pub(super) fn is_reserved(stem: &str) -> bool {
    let upper = stem.to_ascii_uppercase();
    matches!(upper.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || ["COM", "LPT"].iter().any(|prefix| {
            upper.strip_prefix(prefix).is_some_and(|suffix| suffix.len() == 1 && suffix.as_bytes()[0].is_ascii_digit())
        })
}

/// Download an unpinned installer into `dir`, without overwriting an existing file.
/// HTTP length, when supplied, and the ISO's declared volume length must agree with
/// the received bytes. A progress total of zero denotes an unknown HTTP length.
pub fn download_iso(url: &str, dir: &Path, progress: &mut Progress<'_>) -> Result<PathBuf> {
    let name = iso_filename(url)?;
    let path = dir.join(&name);
    match path.symlink_metadata() {
        Ok(_) => {
            return Err(
                "An installer with that name already exists. Choose it manually or move it before retrying.".into()
            );
        }
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }
    if !progress("Connecting", 0, 0) {
        return Err("Cancelled".into());
    }
    let config = ureq::Agent::config_builder()
        .https_only(true)
        .max_redirects(5)
        .timeout_connect(Some(Duration::from_secs(15)))
        .timeout_recv_response(Some(Duration::from_secs(30)))
        .timeout_per_read(Some(Duration::from_secs(45)))
        .timeout_global(Some(Duration::from_secs(4 * 3600)))
        .build();
    let response = ureq::Agent::new_with_config(config)
        .get(url)
        .header("Accept-Encoding", "identity")
        .call()
        .map_err(|err| super::refusal::explain(url, err))?;
    if response.status() != 200 {
        return Err("The server did not return a complete image".into());
    }
    let headers = response.headers();
    if headers.get("content-type").and_then(|value| value.to_str().ok()).is_some_and(|value| {
        let mime = value.split(';').next().unwrap_or_default().trim();
        mime.eq_ignore_ascii_case("text/html") || mime.eq_ignore_ascii_case("application/xhtml+xml")
    }) {
        return Err(NOT_AN_ISO.into());
    }
    if headers
        .get("content-encoding")
        .is_some_and(|value| !value.to_str().is_ok_and(|s| s.eq_ignore_ascii_case("identity")))
    {
        return Err("Installer server returned an unsupported content encoding".into());
    }
    let expected =
        headers.get("content-length").map(|value| -> Result<u64> { Ok(value.to_str()?.parse()?) }).transpose()?;
    fs::create_dir_all(dir)?;
    let mut tmp = super::partial(dir, &name)?;
    let size = stream_iso(response.into_body().into_reader(), &mut tmp, expected, MAX_ISO_BYTES, progress)?;
    if !progress("Saving", size, size) {
        return Err("Cancelled".into());
    }
    tmp.as_file().sync_all()?;
    tmp.persist_noclobber(&path)?;
    Ok(path)
}

fn stream_iso(
    mut source: impl Read,
    mut target: impl Write,
    expected: Option<u64>,
    limit: u64,
    progress: &mut Progress<'_>,
) -> Result<u64> {
    if expected.is_some_and(|length| length > limit) {
        return Err("Installer exceeds the 16 GiB download limit".into());
    }
    let total = expected.unwrap_or(0);
    if !progress("Downloading", 0, total) {
        return Err("Cancelled".into());
    }
    // Check the descriptor before writing the rest of the payload. Read at most a
    // fixed prefix plus, for small test/declared bounds, a single overflow byte.
    let cap = expected.unwrap_or(limit);
    let mut prefix = Vec::new();
    (&mut source).take((PREFIX_BYTES as u64).min(cap.saturating_add(1))).read_to_end(&mut prefix)?;
    let mut size = prefix.len() as u64;
    if size > cap {
        return Err("Installer exceeds its expected size".into());
    }
    let descriptors = prefix.get(ISO_DESCRIPTOR_OFFSET as usize..).ok_or(NOT_AN_ISO)?;
    let descriptor = iso_primary_descriptor(descriptors)?.ok_or(NOT_AN_ISO)?;
    let declared = volume_size(&descriptor).filter(|size| *size <= cap).ok_or(NOT_AN_ISO)?;
    target.write_all(&prefix)?;
    let mut buf = vec![0; 256 * 1024];
    loop {
        if !progress("Downloading", size, total) {
            return Err("Cancelled".into());
        }
        let allowance = (cap - size).saturating_add(1).min(buf.len() as u64) as usize;
        let n = source.read(&mut buf[..allowance])?;
        if n == 0 {
            break;
        }
        size += n as u64;
        if size > cap {
            return Err("Installer exceeds its expected size".into());
        }
        target.write_all(&buf[..n])?;
    }
    // Hybrid images may append partition padding after the ISO 9660 volume.
    if size < declared || expected.is_some_and(|length| size != length) {
        return Err("The installer download is incomplete".into());
    }
    target.flush()?;
    Ok(size)
}

fn volume_size(block: &[u8; ISO_BLOCK_BYTES]) -> Option<u64> {
    let sectors = u32::from_le_bytes(block[80..84].try_into().ok()?);
    let big_sectors = u32::from_be_bytes(block[84..88].try_into().ok()?);
    let sector_size = u16::from_le_bytes(block[128..130].try_into().ok()?);
    let big_sector_size = u16::from_be_bytes(block[130..132].try_into().ok()?);
    (sectors > 16
        && sectors == big_sectors
        && sector_size as usize == ISO_BLOCK_BYTES
        && sector_size == big_sector_size)
        .then_some(u64::from(sectors) * u64::from(sector_size))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_iso_urls_require_https_and_safe_basenames() {
        assert_eq!(
            iso_filename("https://example.test/releases/live+arm64.ISO?download=true").unwrap(),
            "live+arm64.ISO"
        );
        for url in [
            "http://example.test/media.iso",
            "https://u:p@example.test/media.iso",
            "https://example.test/index.html?what=media.iso",
            "https://example.test/.iso",
            "https://example.test/..%2fmedia.iso",
            "https://example.test/COM1.backup.iso",
            "https://example.test/live%20arm64.iso",
        ] {
            assert!(iso_filename(url).is_err(), "{url}");
        }
    }

    fn image() -> Vec<u8> {
        let mut bytes = vec![0; 40 * ISO_BLOCK_BYTES];
        let record = &mut bytes[ISO_DESCRIPTOR_OFFSET as usize..];
        record[..7].copy_from_slice(b"\x00CD001\x01"); // Boot record before PVD.
        let pvd = &mut record[ISO_BLOCK_BYTES..];
        pvd[..7].copy_from_slice(b"\x01CD001\x01");
        pvd[80..84].copy_from_slice(&40_u32.to_le_bytes());
        pvd[84..88].copy_from_slice(&40_u32.to_be_bytes());
        pvd[128..130].copy_from_slice(&(ISO_BLOCK_BYTES as u16).to_le_bytes());
        pvd[130..132].copy_from_slice(&(ISO_BLOCK_BYTES as u16).to_be_bytes());
        bytes
    }

    #[test]
    fn direct_stream_rejects_pages_corruption_truncation_excess_and_cancellation() {
        let mut iso = image();
        let size = iso.len() as u64;
        let mut create = Vec::new();
        assert_eq!(stream_iso(&iso[..], &mut create, Some(size), size, &mut |_, _, _| true).unwrap(), size);
        assert_eq!(create, iso);
        assert!(stream_iso(&iso[..], Vec::new(), None, size - 1, &mut |_, _, _| true).is_err());
        assert!(stream_iso(&iso[..], Vec::new(), Some(size + 1), size + 1, &mut |_, _, _| true).is_err());
        assert!(stream_iso(&iso[..iso.len() - 1], Vec::new(), None, size, &mut |_, _, _| true).is_err());
        assert!(stream_iso(&iso[..], Vec::new(), None, size, &mut |_, _, _| false).is_err());
        iso[(ISO_DESCRIPTOR_OFFSET as usize) + ISO_BLOCK_BYTES + 87] = 0;
        assert!(stream_iso(&iso[..], Vec::new(), None, size, &mut |_, _, _| true).is_err());
        assert!(stream_iso(&b"<html>"[..], Vec::new(), None, size, &mut |_, _, _| true).is_err());
    }

    #[test]
    fn direct_download_refuses_to_replace_existing_files_before_networking() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("installer.iso");
        fs::write(&path, b"leave me alone").unwrap();
        let mut progress = |_, _, _| panic!("reached network setup");
        assert!(download_iso("https://invalid.test/installer.iso", dir.path(), &mut progress).is_err());
        assert_eq!(fs::read(path).unwrap(), b"leave me alone");
    }
}
