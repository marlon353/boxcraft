//! Read only the El Torito boot record and first catalog sector. Unsupported layouts,
//! including extended catalogs, produce no suggestion. Never execute a boot entry.
use std::{fs::File, path::Path};

#[derive(Debug, Copy, Clone, Default, Eq, PartialEq, serde::Serialize)]
pub struct BootModes {
    pub bios: bool,
    pub uefi: bool,
}

impl From<craft_iso9660::BootModes> for BootModes {
    fn from(modes: craft_iso9660::BootModes) -> Self {
        Self { bios: modes.bios, uefi: modes.uefi }
    }
}

/// Report x86 BIOS and EFI platform hints for optical media. EFI entries alone do
/// not identify a CPU architecture. Only a pinned image can enable autoinstall.
pub fn boot_modes(path: &Path) -> Option<BootModes> {
    if !path.is_file() {
        return None;
    }
    let file = File::open(path).ok()?;
    let size = file.metadata().ok()?.len();
    craft_iso9660::read_el_torito_boot_modes(file, size).ok()?.map(BootModes::from)
}

#[cfg(test)]
mod tests {
    use super::*;
    use craft_iso9660::{BLOCK_BYTES, parse_el_torito_catalog};

    const BLOCK: u64 = BLOCK_BYTES as u64;

    fn bootable() -> [u8; BLOCK_BYTES] {
        let mut catalog = [0; BLOCK_BYTES];
        catalog[0] = 1;
        catalog[28..32].copy_from_slice(&[0xaa, 0x55, 0x55, 0xaa]);
        catalog[32] = 0x88;
        catalog[38] = 4;
        catalog[40] = 20;
        catalog
    }

    #[test]
    fn bios_efi_and_mixed_hints() {
        let mut data = bootable();
        assert_eq!(
            parse_el_torito_catalog(&data, 24 * BLOCK).map(BootModes::from),
            Some(BootModes { bios: true, uefi: false })
        );
        data[64..68].copy_from_slice(&[0x91, 0xef, 1, 0]);
        data[96] = 0x88;
        data[104] = 21;
        assert_eq!(
            parse_el_torito_catalog(&data, 24 * BLOCK).map(BootModes::from),
            Some(BootModes { bios: true, uefi: true })
        );
        data[32] = 0;
        assert_eq!(
            parse_el_torito_catalog(&data, 24 * BLOCK).map(BootModes::from),
            Some(BootModes { bios: false, uefi: true })
        );
    }

    #[test]
    fn malformed_catalog_returns_no_hint() {
        for (byte, value) in [(0, 2), (12, 1), (30, 0), (32, 0), (40, 0), (40, 24), (38, 17), (64, 0x90)] {
            let mut data = bootable();
            data[byte] = value;
            assert_eq!(parse_el_torito_catalog(&data, 24 * BLOCK), None);
        }
        let mut data = bootable();
        data[64..68].copy_from_slice(&[0x91, 0xef, 0xff, 0xff]);
        assert_eq!(parse_el_torito_catalog(&data, 24 * BLOCK), None);
    }

    #[test]
    fn follows_only_an_in_bounds_catalog_pointer() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("test.iso");
        let mut image = vec![0; 24 * BLOCK_BYTES];
        let record = 17 * BLOCK_BYTES;
        image[record..record + 30].copy_from_slice(b"\0CD001\x01EL TORITO SPECIFICATION");
        image[record + 71] = 19;
        image[19 * BLOCK_BYTES..20 * BLOCK_BYTES].copy_from_slice(&bootable());
        std::fs::write(&path, &image).unwrap();
        assert_eq!(boot_modes(&path), Some(BootModes { bios: true, uefi: false }));
        image[record + 71..record + 75].fill(0xff);
        std::fs::write(&path, image).unwrap();
        assert_eq!(boot_modes(&path), None);
    }
}
