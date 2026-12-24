//! Desktop UI font stack: optional build-time `craft-fonts` faces plus native system font
//! fallback (`craft-ui/system_fonts`) and on-demand script loading (`SystemCandidates`) so CJK and
//! other non-Latin scripts in machine names, paths and UI text draw instead of missing-glyph boxes.

#[cfg(not(target_arch = "wasm32"))]
use std::sync::{Arc, OnceLock};

#[cfg(not(target_arch = "wasm32"))]
use craft_ui::fonts::SystemCandidates;
use craft_ui::fonts::{EmbeddedFace, I18nScripts, UiFonts};
use egui::Context;

/// The optional `craft-fonts` faces embedded at build time (`CRAFT_FONTS_DIR`); empty when unset.
pub(crate) static CRAFT_FONTS: &[EmbeddedFace] = include!(concat!(env!("OUT_DIR"), "/craft_fonts.rs"));

/// Best-effort OS locale tag for choosing regional Han forms (`zh-CN`, `zh-TW`, `ja`, `ko`).
#[cfg(not(target_arch = "wasm32"))]
fn os_locale() -> Option<String> {
    static LOCALE: OnceLock<Option<String>> = OnceLock::new();
    LOCALE
        .get_or_init(|| os_locale_from(|name| std::env::var(name).ok(), || Some(craft_i18n::Region::system().time)))
        .clone()
}

#[cfg(not(target_arch = "wasm32"))]
fn os_locale_from(
    mut env: impl FnMut(&str) -> Option<String>,
    system_fallback: impl FnOnce() -> Option<String>,
) -> Option<String> {
    for key in ["LC_ALL", "LC_MESSAGES", "LANG", "LANGUAGE"] {
        let Some(value) = env(key) else { continue };
        let candidate = if key == "LANGUAGE" {
            value.split(':').find(|tag| is_usable_locale(tag))
        } else {
            is_usable_locale(&value).then_some(value.as_str())
        };
        if let Some(tag) = candidate {
            return Some(tag.trim().to_owned());
        }
    }
    system_fallback().and_then(|tag| is_usable_locale(&tag).then(|| tag.trim().to_owned()))
}

#[cfg(not(target_arch = "wasm32"))]
fn is_usable_locale(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return false;
    }
    let base = trimmed.split(['.', '@']).next().unwrap_or("");
    !base.is_empty() && !base.eq_ignore_ascii_case("c") && !base.eq_ignore_ascii_case("posix")
}

#[cfg(target_arch = "wasm32")]
fn os_locale() -> Option<String> {
    None
}

/// Builds the UI font configuration with embedded `faces` and optional `locale` hint.
pub(crate) fn ui_fonts_with(faces: &[EmbeddedFace], locale: Option<&str>) -> UiFonts<'static> {
    let mut fonts = UiFonts::new(&I18nScripts).craft_faces(faces).ui_language("en");
    if let Some(locale) = locale {
        fonts = fonts.os_locale(locale);
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        fonts = fonts.on_demand(Arc::new(SystemCandidates));
    }
    fonts
}

/// Installs BoxCraft's UI font stack on `ctx`, replacing the shell's bare default stack so both
/// embedded `craft-fonts` faces and native system font fallback are active.
pub(crate) fn install(ctx: &Context) {
    let locale = os_locale();
    let _ = ui_fonts_with(CRAFT_FONTS, locale.as_deref()).install(ctx);
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::{CRAFT_FONTS, os_locale_from, ui_fonts_with};
    use crate::shots::Late;
    use boxcraft_engine::{Definition, Manager};
    use craft_ui::contract::Show as _;
    use craft_ui::display::Text;
    use craft_ui::fonts::{
        FontCandidates as _, I18nScripts, MAX_SCRIPT_READS, NoCandidates, SystemCandidates, SystemFonts, UiFonts,
        han_for_locale, system_font_provider,
    };
    use egui::{Context, FontId};
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::Arc;

    fn installed_cjk_available() -> bool {
        let candidates = SystemCandidates;
        if candidates.pending() {
            let (send, receive) = std::sync::mpsc::sync_channel(1);
            candidates.wake_when_ready(craft_host::Wake::new(move || {
                let _ = send.try_send(());
            }));
            receive.recv_timeout(std::time::Duration::from_secs(30)).expect("native CJK font discovery must finish");
        }
        candidates
            .files("Hani", Some(craft_i18n::Han::Simplified))
            .into_iter()
            .filter_map(|path| {
                let size = std::fs::metadata(&path).ok()?.len();
                (size <= 128 * 1024 * 1024).then(|| std::fs::read(path).ok()).flatten()
            })
            .take(MAX_SCRIPT_READS)
            .any(|bytes| candidates.covers(&bytes, '中').is_some() && candidates.covers(&bytes, '文').is_some())
    }

    #[test]
    fn os_locale_skips_empty_and_posix_fallbacks_and_resolves_han() {
        let lookup = |pairs: &[(&str, &str)], fallback: Option<&str>| {
            os_locale_from(
                |name| pairs.iter().find(|(k, _)| *k == name).map(|(_, v)| (*v).to_owned()),
                || fallback.map(str::to_owned),
            )
        };

        assert_eq!(lookup(&[("LC_ALL", "C.UTF-8"), ("LANG", "POSIX.UTF-8")], Some("C")), None);
        assert_eq!(
            lookup(&[("LC_ALL", ""), ("LC_MESSAGES", "ja_JP.UTF-8"), ("LANG", "en_US.UTF-8")], None),
            Some("ja_JP.UTF-8".into())
        );
        assert_eq!(lookup(&[("LANG", "C.UTF-8"), ("LANGUAGE", "C.UTF-8:zh_TW:en_US")], None), Some("zh_TW".into()));
        assert_eq!(lookup(&[("LANG", "POSIX")], Some("ko-KR")), Some("ko-KR".into()));

        let ja = lookup(&[("LC_ALL", "ja_JP.UTF-8")], None);
        let tc = lookup(&[("LANG", "zh_TW.UTF-8")], None);
        let sc = lookup(&[("LANGUAGE", "C:zh_CN.UTF-8:en_US")], None);
        let en = lookup(&[("LANG", "en_US.UTF-8")], None);

        assert_eq!(han_for_locale("en", ja.as_deref()), Some(craft_i18n::Han::Japanese));
        assert_eq!(han_for_locale("en", tc.as_deref()), Some(craft_i18n::Han::Traditional));
        assert_eq!(han_for_locale("en", sc.as_deref()), Some(craft_i18n::Han::Simplified));
        assert_eq!(han_for_locale("en", en.as_deref()), None);
    }

    #[test]
    fn desktop_font_stack_renders_cjk_via_embedded_or_system_fallback() {
        let has_embedded_cjk = CRAFT_FONTS
            .iter()
            .any(|face| face.scripts.iter().any(|s| matches!(*s, "Hans" | "Hant" | "Jpan" | "Kore" | "Hani")));
        let has_system_cjk = installed_cjk_available();
        assert!(
            has_embedded_cjk || has_system_cjk || std::env::var_os("BOXCRAFT_REQUIRE_CJK_TEST_FONT").is_none(),
            "an embedded or installed CJK font is required for this native smoke test"
        );

        let ctx = Context::default();
        let _ = ui_fonts_with(CRAFT_FONTS, Some("zh-CN")).install(&ctx);
        for _ in 0..10 {
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                let _ = Text::new("BoxCraft · 中文测试").show(ui);
            });
            output.textures_delta.clear();
        }
        let family = FontId::proportional(14.0);
        assert!(ctx.fonts_mut(|fonts| fonts.has_glyph(&family, 'B')));
        if has_embedded_cjk || has_system_cjk {
            assert!(ctx.fonts_mut(|fonts| fonts.has_glyph(&family, '中')));
            assert!(ctx.fonts_mut(|fonts| fonts.has_glyph(&family, '文')));
        }
    }

    /// The desktop installs `craft-ui`'s system font provider and on-demand script loader so CJK
    /// machine names (rendered through `craft_ui::display::Text` and `ListRow`) resolve real glyphs
    /// whenever the host has an installed CJK font.
    #[test]
    fn desktop_renders_cjk_machine_names_with_installed_system_fonts() {
        assert!(system_font_provider("en").is_some(), "desktop builds must enable craft-ui/system_fonts");

        if !installed_cjk_available() {
            eprintln!("skipped CJK glyph check: no installed system font covers '中' and '文' on this host");
            return;
        }

        let folder = tempfile::tempdir().expect("scratch folder");
        let library = folder.path().join("library.json");
        let mut manager = Manager::open(Some(library.clone())).expect("library");
        manager.create(Definition { name: "中文".into(), ..Default::default() }).expect("machine");

        let app = Rc::new(RefCell::new(Late(None, library, None)));
        let mut fixture = craft_ui::shell::app::fixture(Rc::clone(&app));
        fixture.window(egui::vec2(1000., 700.));
        fixture.settle();

        let font = FontId::proportional(14.0);
        for _ in 0..8 {
            let covered = fixture.ctx().fonts_mut(|fonts| fonts.has_glyph(&font, '中') && fonts.has_glyph(&font, '文'));
            if covered {
                break;
            }
            fixture.idle(1);
        }

        fixture.ctx().fonts_mut(|fonts| {
            assert!(fonts.has_glyph(&font, '中'), "Proportional family must cover '中' without missing-glyph boxes");
            assert!(fonts.has_glyph(&font, '文'), "Proportional family must cover '文' without missing-glyph boxes");
        });
    }

    #[test]
    fn embedded_craft_fonts_render_non_latin_without_system_candidates() {
        if CRAFT_FONTS.is_empty() {
            return;
        }
        assert!(
            !CRAFT_FONTS.iter().any(|face| face.is_cjk() && face.role != Some("ui")),
            "Embed::for_ui must never embed un-subsetted CJK document faces"
        );
        let ctx = Context::default();
        let _ = UiFonts::new(&I18nScripts)
            .craft_faces(CRAFT_FONTS)
            .ui_language("en")
            .os_locale("zh-CN")
            .system_fonts(SystemFonts::Off)
            .on_demand(Arc::new(NoCandidates))
            .install(&ctx);
        let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
            let _ = Text::new("B ع ש ก अ ა").show(ui);
        });
        output.textures_delta.clear();
        let family = FontId::proportional(14.0);
        assert!(ctx.fonts_mut(|fonts| fonts.has_glyph(&family, 'B')));
        for (script, ch) in [("Arab", 'ع'), ("Hebr", 'ש'), ("Thai", 'ก'), ("Deva", 'अ'), ("Geor", 'ა')] {
            if CRAFT_FONTS.iter().any(|face| face.scripts.contains(&script)) {
                assert!(
                    ctx.fonts_mut(|fonts| fonts.has_glyph(&family, ch)),
                    "embedded craft-fonts should cover {script} glyph '{ch}'"
                );
            }
        }
    }
}
