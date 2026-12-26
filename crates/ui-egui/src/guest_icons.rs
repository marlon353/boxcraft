//! Local guest badges. Names are metadata, never filenames or URLs to load artwork from.
use craft_behavior::IconId;
use craft_ui::contract::{MemoKey, MemoProps, Show as _};
use craft_ui::display::{Icon, Picture, PictureSize};
use craft_ui::list::ThumbAspect;
use craft_ui::primitives::{Glyph as PaintGlyph, IconSpec, fit_rect, svg_tree};
use craft_ui::style::UiTokens;
use egui::{Color32, Painter, Rect, TextureHandle, TextureOptions, Ui, pos2, vec2};

#[derive(Debug, PartialEq, Eq)]
struct Logo {
    file: &'static str,
    bytes: &'static [u8],
    dark_bytes: Option<&'static [u8]>,
    fit_artwork: bool,
}

impl Logo {
    fn raster(&self, dark: bool) -> Option<egui::ColorImage> {
        let bytes = if dark { self.dark_bytes.unwrap_or(self.bytes) } else { self.bytes };
        if self.file.ends_with(".png") {
            let image = eframe::icon_data::from_png_bytes(bytes).ok()?;
            return Some(egui::ColorImage::from_rgba_unmultiplied(
                [image.width as usize, image.height as usize],
                &image.rgba,
            ));
        }
        let image = svg_tree::rasterise(bytes, ARTWORK_RASTER, ARTWORK_RASTER)?;
        Some(if self.fit_artwork { fit_artwork(image) } else { image })
    }
}

/// The side an SVG logo is drawn at before it is scaled down to a row. Large enough that the small
/// parts of a mark, such as Circle Linux's squares, survive on a high-density display, with mipmaps
/// doing the scaling down.
const ARTWORK_RASTER: u32 = 256;

/// Remove a generously padded source canvas while retaining a small, transparent margin.
fn fit_artwork(image: egui::ColorImage) -> egui::ColorImage {
    let [width, height] = image.size;
    let (mut left, mut top, mut right, mut bottom) = (width, height, 0, 0);
    for (i, _) in image.pixels.iter().enumerate().filter(|(_, p)| p.a() != 0) {
        let (x, y) = (i % width, i / width);
        (left, top, right, bottom) = (left.min(x), top.min(y), right.max(x + 1), bottom.max(y + 1));
    }
    if left >= right || top >= bottom {
        return image;
    }
    let (w, h) = (right - left, bottom - top);
    let pad = w.max(h).div_ceil(18);
    let (out_w, out_h) = (w + 2 * pad, h + 2 * pad);
    let mut out = vec![Color32::TRANSPARENT; out_w * out_h];
    for row in 0..h {
        let src = (top + row) * width + left;
        let dst = (pad + row) * out_w + pad;
        out[dst..dst + w].copy_from_slice(&image.pixels[src..src + w]);
    }
    egui::ColorImage::new([out_w, out_h], out)
}

impl MemoProps for Logo {
    fn key(&self, key: &mut MemoKey) {
        key.feed_hash(&self.file);
    }
}

impl PaintGlyph for Logo {
    fn paint(&self, painter: &Painter, _: &UiTokens, rect: Rect, _: Color32, _: bool) {
        // Share one small full-colour raster per asset across catalog and machine rows.
        let ctx = painter.ctx();
        let dark = self.dark_bytes.is_some() && ctx.theme() == egui::Theme::Dark;
        let id = egui::Id::unique(("boxcraft-guest-art", self.file, dark));
        let texture = ctx.data(|data| data.get_temp::<TextureHandle>(id)).or_else(|| {
            let image = self.raster(dark)?;
            let options = TextureOptions { mipmap_mode: Some(egui::TextureFilter::Linear), ..TextureOptions::LINEAR };
            let handle = ctx.load_texture(self.file, image, options);
            ctx.data_mut(|data| data.insert_temp(id, handle.clone()));
            Some(handle)
        });
        if let Some(texture) = texture {
            painter.image(
                texture.id(),
                fit_rect(rect, texture.size_vec2()),
                Rect::from_min_max(pos2(0., 0.), pos2(1., 1.)),
                Color32::WHITE, // design: allow(no tint: the artwork is painted in its own colours)
            );
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Mark {
    Artwork(&'static Logo),
    Glyph(&'static str),
    Initial(&'static str),
    Unknown,
}

use Mark::{Artwork, Glyph, Initial, Unknown};

macro_rules! artwork {
    ($file:literal) => {
        Artwork(&Logo {
            file: $file,
            bytes: include_bytes!(concat!("../../../assets/guest-icons/", $file)),
            dark_bytes: None,
            fit_artwork: false,
        })
    };
    // A mark drawn small on a padded canvas: the margin is trimmed when it is drawn, so the
    // upstream file stays an unmodified copy.
    ($file:literal, fit) => {
        Artwork(&Logo {
            file: $file,
            bytes: include_bytes!(concat!("../../../assets/guest-icons/", $file)),
            dark_bytes: None,
            fit_artwork: true,
        })
    };
}

const DEBIAN: Mark = artwork!("debian-open-logo.svg");
const FREEDOS: Mark = artwork!("freedos-fish.svg");
const NIXOS: Mark = Artwork(&Logo {
    file: "nixos-snowflake.svg",
    bytes: include_bytes!("../../../assets/guest-icons/nixos-snowflake.svg"),
    dark_bytes: None,
    fit_artwork: true,
});
const TUX: Mark = artwork!("tux.svg");
const HAIKU: Mark = Artwork(&Logo {
    file: "vendor-preview/haiku-black.svg",
    bytes: include_bytes!("../../../assets/guest-icons/vendor-preview/haiku-black.svg"),
    dark_bytes: Some(include_bytes!("../../../assets/guest-icons/vendor-preview/haiku-white.svg")),
    fit_artwork: false,
});

const ORANGE: (u8, u8, u8) = (214, 94, 39);
const RED: (u8, u8, u8) = (216, 76, 101);
const BLUE: (u8, u8, u8) = (68, 140, 219);
const TEAL: (u8, u8, u8) = (35, 152, 151);
const GREEN: (u8, u8, u8) = (102, 151, 56);
const VIOLET: (u8, u8, u8) = (153, 116, 209);
const SLATE: (u8, u8, u8) = (119, 133, 151);

type Color = (u8, u8, u8);

const FAMILIES: &[(&[&str], Mark, Color)] = &[
    (&["windows", "microsoft windows", "tiny11", "tiny 11", "win"], artwork!("vendor-preview/windows.png"), BLUE),
    (&["kubuntu", "xubuntu", "lubuntu", "edubuntu", "ubuntu-mate"], Initial("U"), ORANGE),
    (&["ubuntu"], artwork!("boxes-preview/ubuntu.svg"), ORANGE),
    (&["debian"], DEBIAN, RED),
    (&["nixos", "nix os"], NIXOS, BLUE),
    (&["fedora silverblue", "fedora-silverblue", "silverblue"], artwork!("boxes-preview/silverblue.svg"), BLUE),
    (&["fedora kinoite", "fedora-kinoite", "kinoite"], Initial("K"), BLUE),
    (&["fedora"], artwork!("boxes-preview/fedora.svg"), BLUE),
    (&["suse", "sles", "sled"], Initial("S"), GREEN),
    (&["opensuse", "leap", "tumbleweed"], artwork!("boxes-preview/opensuse.svg"), GREEN),
    (&["red hat linux", "redhat-linux"], artwork!("boxes-preview/shadownman-pill.svg"), RED),
    (&["red hat enterprise linux", "redhat", "rhel"], artwork!("boxes-preview/redhat.svg"), RED),
    (&["red hat"], Initial("R"), RED),
    (&["arch linux", "archlinux", "arch"], artwork!("boxes-preview/archlinux.svg"), BLUE),
    (&["alpine", "alpinelinux"], artwork!("alpine.svg"), TEAL),
    (&["rocky", "rockylinux"], artwork!("boxes-preview/rockylinux.svg"), GREEN),
    (&["linux mint", "linuxmint", "mint"], Initial("M"), GREEN),
    (&["gentoo"], Initial("G"), VIOLET),
    (&["mandriva", "mandrake"], Glyph("star"), ORANGE),
    (&["turbolinux"], Initial("T"), BLUE),
    (&["xandros"], Initial("X"), VIOLET),
    (&["freebsd"], artwork!("vendor-preview/freebsd.png"), RED),
    (&["netbsd"], artwork!("vendor-preview/netbsd.png"), ORANGE),
    (&["openbsd"], artwork!("vendor-preview/openbsd.png"), ORANGE),
    (&["dragonflybsd", "dragonfly bsd"], Initial("D"), VIOLET),
    (&["oracle solaris", "oraclesolaris", "solaris", "opensolaris", "illumos"], Glyph("sun"), ORANGE),
    (&["oracle linux", "oraclelinux", "ol"], artwork!("vendor-preview/oracle-linux.png"), RED),
    (&["centos", "centos-stream"], artwork!("boxes-preview/centos.svg"), VIOLET),
    (&["almalinux", "alma linux"], artwork!("boxes-preview/almalinux.svg"), ORANGE),
    (&["macos", "mac os", "os x", "darwin", "apple"], Glyph("monitor"), SLATE),
    (&["freedos", "free dos"], FREEDOS, VIOLET),
    (&["ms-dos", "msdos", "dos"], Glyph("drive"), VIOLET),
    (&["os/2", "os2", "ecomstation", "arcaos", "ibm os/2"], Initial("O"), BLUE),
    (&["netware", "novell netware"], Glyph("network"), RED),
    (&["qnx"], Initial("Q"), TEAL),
    (&["jrockitve", "jrockit"], Initial("J"), ORANGE),
    (&["l4"], Initial("L"), VIOLET),
    (&["gnome os", "gnome-os", "gnome-nightly", "gnome"], artwork!("boxes-preview/gnome-logo.svg"), BLUE),
    (&["endless", "endlessos"], artwork!("boxes-preview/EndlessOS.svg"), VIOLET),
    (&["trisquel"], artwork!("boxes-preview/trisquel.svg"), BLUE),
    (&["guix", "gnu guix"], artwork!("boxes-preview/guix.svg"), ORANGE),
    (&["elementary"], artwork!("boxes-preview/elementary.svg"), BLUE),
    (&["haiku"], HAIKU, ORANGE),
    (&["pureos", "pure os"], artwork!("vendor-preview/pureos.png"), VIOLET),
    (&["solus"], artwork!("vendor-preview/solus.svg"), BLUE),
    (&["pop!_os", "pop os", "pop-os", "popos"], artwork!("boxes-preview/PopOS.svg"), TEAL),
    // osinfo-db names its releases "Circle 8.5": the alias needs a non-letter after it, so "Circles" is not it.
    (&["circlelinux", "circle linux", "circle"], artwork!("boxes-preview/circlelinux.svg", fit), BLUE),
    (&["manjaro"], artwork!("boxes-preview/manjaro.svg"), GREEN),
    (&["kde linux", "kde-linux", "kdelinux"], artwork!("vendor-preview/kde-linux.png"), BLUE),
    (&["eurolinux", "euro linux"], artwork!("vendor-preview/eurolinux.png"), BLUE),
    (&["hyperbola"], artwork!("vendor-preview/hyperbola.png"), SLATE),
    (&["slackware"], artwork!("vendor-preview/slackware.png"), BLUE),
    (&["univention corporate server", "univention ucs", "ucs"], artwork!("vendor-preview/ucs.png"), BLUE),
    (&["android", "android-x86", "bliss os", "bliss-os", "blissos"], artwork!("android.svg"), GREEN),
    (&["linux", "gnu/linux"], TUX, TEAL),
    (&["cloud"], Glyph("cloud"), BLUE),
];

fn badge(name: &str) -> (Mark, Color) {
    let normalized = name.trim().to_ascii_lowercase();
    let matches = |prefix: &str| {
        normalized.strip_prefix(prefix).is_some_and(|rest| {
            rest.is_empty() || rest.starts_with(|c: char| !c.is_alphabetic() && (prefix.len() > 2 || !c.is_numeric()))
        })
    };
    let starts = |aliases: &[&str]| aliases.iter().any(|alias| matches(alias));
    FAMILIES.iter().find(|(aliases, _, _)| starts(aliases)).map_or((Unknown, SLATE), |&(_, mark, color)| (mark, color))
}

pub(super) fn icon(name: &str) -> IconSpec<'static> {
    spec(badge(name), name)
}

#[expect(clippy::disallowed_methods, reason = "the colour is data: each guest family's own mark colour")]
fn spec((mark, (r, g, b)): (Mark, Color), name: &str) -> IconSpec<'static> {
    let icon = match mark {
        Artwork(logo) => return IconSpec::glyph(logo),
        Glyph(id) => IconId::new(id).into(),
        Initial(label) => IconSpec::initial(label),
        Unknown if name.trim().is_empty() => return IconId::new("monitor").into(),
        Unknown => IconSpec::initial(name),
    };
    icon.data_color(Color32::from_rgb(r, g, b).into())
}

pub(super) fn show(ui: &mut Ui, distro: &str, name: &str) {
    Icon::new(spec(catalog_badge(distro, name), name)).show(ui);
}

/// Paint the selected artwork or fallback in a square beside a multi-line catalog row.
#[allow(dead_code, reason = "used by the installer-card layout follow-up")]
pub(super) fn show_sized(ui: &mut Ui, distro: &str, name: &str, side: f32) {
    let icon = spec(catalog_badge(distro, name), name);
    let (rect, _) = ui.allocate_exact_size(vec2(side, side), egui::Sense::hover());
    let mut slot =
        ui.new_child(egui::UiBuilder::new().max_rect(rect).layout(egui::Layout::top_down(egui::Align::Center)));
    slot.set_clip_rect(ui.clip_rect().intersect(rect));
    Picture::painter("", ThumbAspect::SQUARE, |cx, bounds| cx.with_draw(|draw| draw.icon(bounds, &icon)))
        .extent(PictureSize::Fit)
        .show(&mut slot);
}

fn catalog_badge(distro: &str, name: &str) -> (Mark, Color) {
    let family = badge(distro);
    let item = badge(name);
    // A known named variant takes precedence over its parent distro metadata.
    if item.0 == Unknown { family } else { item }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packaged_marks_render_and_keep_variant_specific_identification() {
        let mut seen = std::collections::BTreeSet::new();
        for (_, mark, _) in FAMILIES {
            if let Artwork(logo) = mark {
                if !seen.insert(logo.file) {
                    continue;
                }
                for dark in [false, true] {
                    let image = logo.raster(dark).unwrap_or_else(|| panic!("could not rasterise {}", logo.file));
                    assert!(image.pixels.iter().any(|pixel| pixel.a() != 0), "empty logo {}", logo.file);
                }
            }
        }
        assert_eq!(seen.len(), 37);
        assert_eq!(catalog_badge("fedora", "Fedora Silverblue 45").0, badge("silverblue").0);
        assert_eq!(catalog_badge("suse", "openSUSE Tumbleweed").0, badge("opensuse").0);
        assert_ne!(badge("SUSE Linux Enterprise").0, badge("opensuse").0);
        assert_ne!(badge("Windows 11").0, badge("linux").0);
        for os in ["Windows 11", "FreeBSD 15.2", "Alpine Linux", "KDE Linux", "Android"] {
            assert!(matches!(badge(os).0, Artwork(_)), "{os}");
        }
        assert_eq!(catalog_badge("ubuntu", "Kubuntu 26.10").0, badge("kubuntu").0);
    }

    #[test]
    fn android_and_catalog_installers_have_dedicated_artwork() {
        for image in boxcraft_engine::catalog::IMAGES {
            assert!(
                matches!(catalog_badge(image.name, image.name).0, Artwork(_)),
                "missing artwork for {}",
                image.name
            );
        }

        let Artwork(android) = badge("Android").0 else { panic!("missing Android artwork") };
        assert_eq!(android.file, "android.svg");
        for label in ["Android (Bliss OS 14.10.3 FOSS)", "Android-x86 9.0", "Bliss OS 14.10.3", "BlissOS"] {
            assert_eq!(badge(label).0, Artwork(android), "{label}");
        }
        assert_eq!(catalog_badge("android-x86", "Android-x86 9.0").0, Artwork(android));
        assert_eq!(catalog_badge("android-x86", "Unrecognized release name").0, Artwork(android));
        assert_eq!(badge("Androids").0, Unknown);

        // Transparent canvas with green robot artwork (not black-on-dark or boxed on white).
        let image = android.raster(false).unwrap();
        let [w, h] = image.size;
        assert_eq!(image.pixels[0].a(), 0);
        assert_eq!(image.pixels[w * h - 1].a(), 0);
        assert!(image.pixels.iter().any(|p| p.a() >= 128 && p.g() > p.r() && p.g() > p.b()));
    }

    #[test]
    fn remaining_osinfo_catalog_families_use_their_own_artwork() {
        for (distro, title, file) in [
            ("eurolinux", "EuroLinux 9", "vendor-preview/eurolinux.png"),
            ("hyperbola", "Hyperbola GNU/Linux-libre 0.3", "vendor-preview/hyperbola.png"),
            ("slackware", "Slackware 15.0", "vendor-preview/slackware.png"),
            ("ucs", "Univention Corporate Server 5.0", "vendor-preview/ucs.png"),
        ] {
            let mark = catalog_badge(distro, title).0;
            let Artwork(logo) = mark else { panic!("missing artwork for {distro}") };
            assert_eq!(logo.file, file);
            assert_eq!(badge(title).0, mark);
            assert_eq!(catalog_badge(distro, "Unrecognized release name").0, mark);
        }
    }

    #[test]
    fn circle_linux_is_known_by_the_name_its_catalog_releases_carry() {
        let Artwork(logo) = catalog_badge("circle", "Circle 8.5").0 else { panic!("Circle 8.5 has no logo") };
        assert_eq!(logo.file, "boxes-preview/circlelinux.svg");
        assert_eq!(badge("Circles of Life").0, Unknown);
        // Its padded canvas is trimmed, so the mark fills the badge.
        let fitted = logo.raster(false).unwrap();
        assert!(fitted.size[0].max(fitted.size[1]) < ARTWORK_RASTER as usize);
    }

    #[test]
    fn nix_logo_keeps_small_padding_without_resampling_nonblank_pixels() {
        let Artwork(logo) = NIXOS else { panic!("missing NixOS artwork") };
        let source = svg_tree::rasterise(logo.bytes, ARTWORK_RASTER, ARTWORK_RASTER).unwrap();
        let fitted = logo.raster(false).unwrap();
        let nonblank =
            |image: &egui::ColorImage| image.pixels.iter().copied().filter(|pixel| pixel.a() != 0).collect::<Vec<_>>();
        assert_eq!(nonblank(&source), nonblank(&fitted));
        assert!(fitted.size[0].max(fitted.size[1]) < ARTWORK_RASTER as usize);
        assert_eq!(fitted.pixels[0], Color32::TRANSPARENT);
    }

    #[test]
    fn freebsd_asset_is_a_single_compact_transparent_orb() {
        let Artwork(logo) = badge("FreeBSD 15.2").0 else { panic!("missing FreeBSD orb") };
        let image = logo.raster(false).unwrap();
        let [w, h] = image.size;
        assert!((180..=210).contains(&w) && (180..=210).contains(&h));
        assert!(image.pixels[0].a() == 0 && image.pixels[w * h - 1].a() == 0);
        let center = (h / 2) * w + w / 2;
        assert!(image.pixels[center].a() >= 128);
        let mut seen = std::collections::HashSet::from([center]);
        let mut queue = std::collections::VecDeque::from([center]);
        while let Some(pixel) = queue.pop_front() {
            let (x, y) = (pixel % w, pixel / w);
            for (x, y) in [(x + 1, y), (x.wrapping_sub(1), y), (x, y + 1), (x, y.wrapping_sub(1))] {
                if x < w && y < h && image.pixels[y * w + x].a() >= 128 && seen.insert(y * w + x) {
                    queue.push_back(y * w + x);
                }
            }
        }
        let opaque = image.pixels.iter().filter(|p| p.a() >= 128).count();
        assert!(opaque > w * h / 2 && seen.len() * 100 >= opaque * 99);
    }

    #[test]
    fn known_guests_have_family_badges_across_catalog_and_machine_labels() {
        for group in [
            &["Ubuntu Desktop 26.10", "ubuntu"][..],
            &["Fedora Workstation 45", "fedora"],
            &["Fedora Silverblue 45", "silverblue", "fedora-silverblue"],
            &["Windows 11 ARM64", "Microsoft Windows XP", "win2k", "Tiny11 ARM64"],
            &["openSUSE Tumbleweed", "opensuse", "Leap 16.0"],
            &["Oracle Solaris", "Solaris", "oraclesolaris"],
            &["OS/2 Warp 4", "IBM OS/2", "os2", "eComStation", "ArcaOS"],
            &["FreeDOS 1.4", "freedos", "free dos"],
            &["NixOS 26.05", "nixos", "nix os"],
            &["MS-DOS", "dos"],
        ] {
            let expected = badge(group[0]);
            assert_ne!(expected.0, Unknown);
            for name in group {
                assert_eq!(badge(name), expected, "{name}");
            }
        }

        for name in [
            "Alpine Linux",
            "Arch Linux",
            "Cloud",
            "Debian 13",
            "Endless OS",
            "FreeBSD",
            "GNOME OS",
            "Gentoo",
            "JRockitVE",
            "L4",
            "Linux 2.6",
            "macOS",
            "Mandriva",
            "NetBSD",
            "NetWare",
            "OpenBSD",
            "Oracle Linux",
            "QNX",
            "Red Hat Enterprise Linux",
            "Rocky Linux",
            "Turbolinux",
            "Xandros",
        ] {
            assert_ne!(badge(name).0, Unknown, "{name}");
        }
        assert_eq!(badge("FreeDOS 1.4").0, FREEDOS);
        assert_eq!(badge("NixOS 26.05").0, NIXOS);
        assert_ne!(badge("MS-DOS").0, FREEDOS);
        assert_eq!(badge("Windowsill").0, Unknown);
        assert_eq!(badge("Custom Unix").0, Unknown);
        assert_ne!(icon("Custom Unix").source, icon("").source);
    }
}
