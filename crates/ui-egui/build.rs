//! Embeds the optional craft-fonts interface faces (`CRAFT_FONTS_DIR`) into `$OUT_DIR/craft_fonts.rs`.
//! Uses `Embed::for_ui()` so full CJK document faces are never embedded into the binary; CJK text
//! falls back to installed system fonts on demand until BoxCraft ships `craft-i18n` catalogs for
//! `Embed::subset_to`. Without `CRAFT_FONTS_DIR` (and without `CRAFT_FONTS_REQUIRED=1`), writes an
//! empty table so local builds work without the font repository.

fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    if let Err(error) = craft_fonts_build::Embed::new().for_ui().write("craft_fonts.rs") {
        println!("cargo::error={error}");
    }
}
