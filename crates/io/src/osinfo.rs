//! Browse installer references from the bundled or a user-selected osinfo-db.
use boxcraft_model::Architecture;
use serde::Serialize;
use std::collections::BTreeMap;
use std::path::Path;

mod bundled;
pub use bundled::bundled;

const MAX_FILE: usize = craft_osinfo::MAX_FILE_BYTES;
const MAX_BYTES: usize = craft_osinfo::MAX_TOTAL_BYTES;
const MAX_ENTRIES: usize = craft_osinfo::MAX_ENTRIES;
const EXCESS: &str = "The osinfo catalog exceeds the browse limit.";

#[derive(Debug, Serialize)]
pub struct Reference {
    pub name: String,
    pub arch: Architecture,
    pub url: String,
    #[serde(skip)]
    distro: String,
    #[serde(skip)]
    flavor: String,
    #[serde(skip)]
    release_date: String,
}

impl Reference {
    /// Distribution key from upstream metadata, for matching a catalog row to its OS family.
    pub fn distro(&self) -> &str {
        &self.distro
    }
}

fn map_arch(arch: craft_osinfo::Architecture) -> Architecture {
    match arch {
        craft_osinfo::Architecture::X86 => Architecture::X86,
        craft_osinfo::Architecture::X86_64 => Architecture::X86_64,
        craft_osinfo::Architecture::Aarch64 => Architecture::Aarch64,
        _ => Architecture::X86_64,
    }
}

fn from_media(media: craft_osinfo::MediaReference) -> Reference {
    Reference {
        name: media.name,
        arch: map_arch(media.arch),
        url: media.url,
        distro: media.distro,
        flavor: media.flavor,
        release_date: media.release_date,
    }
}

fn map_error(error: craft_osinfo::Error) -> String {
    match error {
        craft_osinfo::Error::MissingOsDirectory => {
            "Choose the extracted osinfo-db folder containing the os directory.".into()
        }
        craft_osinfo::Error::LimitExceeded => EXCESS.into(),
        craft_osinfo::Error::Xml(msg) => msg,
        craft_osinfo::Error::Io(err) => err.to_string(),
        other => other.to_string(),
    }
}

/// Put the newest release of each distro, flavor, and architecture ahead of older media.
pub fn sort_for_browse(references: &mut [Reference]) {
    let mut latest = BTreeMap::new();
    for r in references.iter().filter(|r| !r.release_date.is_empty()) {
        latest
            .entry((r.distro.clone(), r.flavor.clone(), r.arch.label()))
            .and_modify(|date: &mut String| {
                if r.release_date > *date {
                    date.clone_from(&r.release_date);
                }
            })
            .or_insert_with(|| r.release_date.clone());
    }
    let is_latest =
        |r: &Reference| latest.get(&(r.distro.clone(), r.flavor.clone(), r.arch.label())) == Some(&r.release_date);
    references.sort_by_cached_key(|a| {
        (std::cmp::Reverse(is_latest(a)), std::cmp::Reverse(a.release_date.clone()), a.name.clone(), a.url.clone())
    });
}

/// Read only the standard os/<vendor>/*.xml layout. This performs no network I/O
/// and does not interpret device metadata or installation scripts.
pub fn browse(directory: &Path) -> Result<Vec<Reference>, String> {
    Ok(craft_osinfo::browse_directory(directory).map_err(map_error)?.into_iter().map(from_media).collect())
}

type References = BTreeMap<(String, &'static str, String), Reference>;

fn extend(result: &mut References, rows: Vec<Reference>) -> Result<(), String> {
    for media in rows {
        let key = (media.name.clone(), media.arch.label(), media.url.clone());
        if !result.contains_key(&key) {
            if result.len() >= MAX_ENTRIES {
                return Err(EXCESS.into());
            }
            result.insert(key, media);
        }
    }
    Ok(())
}

fn parse(input: &[u8]) -> Result<Vec<Reference>, String> {
    Ok(craft_osinfo::parse_xml(input).map_err(map_error)?.into_iter().map(from_media).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn installer_titles_keep_editions_without_repeating_the_os_name() {
        assert_eq!(
            craft_osinfo::installer_title(
                "Alpine Linux 3.24",
                "alpinelinux",
                "3.24",
                "standard",
                Some("Alpinelinux 3.24 Standard")
            ),
            "Alpine Linux 3.24 Standard",
        );
        assert_eq!(
            craft_osinfo::installer_title(
                "NixOS 26.05",
                "nixos",
                "26.05",
                "graphical",
                Some("NixOS 26.05 (graphical installation CD)")
            ),
            "NixOS 26.05 (graphical installation CD)",
        );
        assert_eq!(
            craft_osinfo::installer_title(
                "Fedora Linux 44",
                "fedora",
                "44",
                "server-netinst",
                Some("Fedora Server 44")
            ),
            "Fedora Server 44 (network installer)",
        );
        assert_eq!(
            craft_osinfo::installer_title("Fedora Linux 44", "fedora", "44", "server", Some("Fedora Server 44")),
            "Fedora Server 44",
        );
        assert_eq!(craft_osinfo::installer_title("OpenBSD 7.9", "openbsd", "7.9", "", None), "OpenBSD 7.9");
    }

    #[test]
    fn exposes_only_supported_https_media_without_resolving_links() {
        let dir = tempfile::tempdir().unwrap();
        let vendor = dir.path().join("os/example.org");
        fs::create_dir_all(&vendor).unwrap();
        fs::write(
            vendor.join("demo.xml"),
            br#"<libosinfo><os id="http://example.org/demo">
          <name>Example OS</name>
          <media arch="aarch64"><url>https://example.org/installer.iso</url></media>
          <media arch="x86_64"><url>http://example.org/installer.iso</url></media>
          <media arch="x86_64"><url>https://user@example.org/installer.iso</url></media>
          <media arch="x86_64"><url>file:///tmp/installer.iso</url></media>
          <media arch="s390x"><url>https://example.org/unsupported.iso</url></media>
          <tree arch="x86_64"><url>https://example.org/not-media</url></tree>
        </os></libosinfo>"#,
        )
        .unwrap();
        let refs = browse(dir.path()).unwrap();
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].arch, Architecture::Aarch64);
        assert_eq!(refs[0].url, "https://example.org/installer.iso");
    }

    #[test]
    fn newest_release_of_each_flavor_precedes_older_media() {
        let mut refs = parse(
            br#"<libosinfo>
            <os id="https://example.org/old">
                <name>Example OS 9</name><distro>example</distro><release-date>2025-12-01</release-date>
                <media arch="aarch64"><variant id="desktop"/><url>https://example.org/desktop-9.iso</url></media>
            </os>
            <os id="https://example.org/new">
                <name>Example OS 10</name><distro>example</distro><release-date>2026-10-01</release-date>
                <variant id="desktop"><name>Desktop</name></variant>
                <media arch="aarch64"><variant id="desktop"/><url>https://example.org/desktop-10.iso</url></media>
            </os>
            <os id="https://example.org/server">
                <name>Example Server 8</name><distro>example</distro><release-date>2025-01-01</release-date>
                <media arch="aarch64"><variant id="server"/><url>https://example.org/server-8.iso</url></media>
            </os>
        </libosinfo>"#,
        )
        .unwrap();
        sort_for_browse(&mut refs);
        assert_eq!(refs[0].name, "Example OS 10 · Desktop");
        assert!(refs[1].url.ends_with("server-8.iso"));
        assert!(refs[2].url.ends_with("desktop-9.iso"));
    }

    #[test]
    fn rejects_dtd_and_over_budget_xml() {
        assert!(
            parse(br#"<!DOCTYPE libosinfo [<!ENTITY a SYSTEM 'file:///tmp/secret'>]><libosinfo>&a;</libosinfo>"#)
                .is_err()
        );
        let dir = tempfile::tempdir().unwrap();
        let vendor = dir.path().join("os/example.org");
        fs::create_dir_all(&vendor).unwrap();
        fs::write(vendor.join("oversize.xml"), vec![b' '; MAX_FILE + 1]).unwrap();
        assert!(browse(dir.path()).unwrap_err().contains("browse limit"));
    }
}
