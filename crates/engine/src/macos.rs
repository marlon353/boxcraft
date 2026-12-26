//! macOS guests, which only a Mac with Apple silicon runs: Apple's Virtualization framework installs
//! macOS from Apple's restore image and gives the guest Apple's paravirtualized GPU, with Metal.
use crate::{Architecture, Definition, LiveSession, MachineId, Manager, Network};
pub use boxcraft_host::{MacAccount, RestoreImage};
use std::path::{Path, PathBuf};

/// The guest label that makes a machine a macOS guest. Labels that start with it count too.
pub const MACOS: &str = "macOS";
/// Why every other computer refuses a macOS guest.
pub const MACOS_HOST: &str =
    "macOS guests need a Mac with Apple silicon. Apple's framework runs them on no other computer.";
/// The disk a new macOS guest is given. The disk grows as it is used.
pub const MACOS_DISK_GIB: u32 = 80;
/// The smallest disk BoxCraft installs macOS on. Apple's framework names no minimum, and an install
/// with its updates does not fit in less.
pub const MACOS_MIN_DISK_GIB: u32 = 40;
/// The free space an install asks for on the library's volume. Apple's installer unpacks part of the
/// restore image in the temporary folder and writes macOS to the new disk: 40% into an install of macOS
/// 27.3.1, those had taken 7.4 GB and 5.6 GB.
const MACOS_INSTALL_FREE_GIB: u64 = 30;
const GIB: u64 = 1 << 30;
/// The memory a new macOS guest is given, unless the restore image needs more.
const MACOS_MEMORY_MIB: u32 = 8192;
const MACOS_CPUS: u16 = 4;
/// What Setup Assistant would otherwise show, which unattended setup answers for the user.
pub const MACOS_LICENSE: &str = "Setup Assistant shows Apple's software licence agreement for macOS on the guest's first boot. Unattended setup answers Setup Assistant for you, so it starts only when you accept that licence yourself.";
/// What unattended setup needs from the guest.
pub const MACOS_SETUP_NOTE: &str = "Unattended setup needs macOS 27 or later in the guest and on this Mac. An earlier guest ignores it and shows Setup Assistant.";

/// Whether a machine is a macOS guest, as its label says.
pub fn is_macos(config: &Definition) -> bool {
    config.guest.starts_with(MACOS)
}

/// Ask Apple's framework for the latest macOS restore image this Mac supports, or about the local `.ipsw`
/// at `ipsw`. Only a description is fetched, never the image.
pub fn macos_image(ipsw: Option<&Path>) -> Result<RestoreImage, String> {
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    return boxcraft_host::restore_image(ipsw);
    #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
    {
        let _ = ipsw;
        Err(MACOS_HOST.into())
    }
}

/// The download size of a restore image Apple serves, as its server says. None for a local file.
pub fn macos_download_size(image: &RestoreImage) -> Result<Option<u64>, String> {
    if image.url.starts_with("file:") {
        return Ok(None);
    }
    boxcraft_io::catalog::restore_size(&image.url).map(Some).map_err(|e| e.to_string())
}

/// Download the restore image Apple serves into `dir`, as the user asked after seeing its size. This checks
/// only the download's own folder: before an install, [`Manager::download_macos_install`] checks the whole job.
pub fn download_macos(
    image: &RestoreImage,
    dir: &Path,
    progress: &mut dyn FnMut(&'static str, u64, u64) -> bool,
) -> Result<PathBuf, String> {
    download_sized(image, dir, macos_download_size(image)?, progress)
}

/// Download `image` of `size` bytes, as its server said, into `dir`.
fn download_sized(
    image: &RestoreImage,
    dir: &Path,
    size: Option<u64>,
    progress: &mut dyn FnMut(&'static str, u64, u64) -> bool,
) -> Result<PathBuf, String> {
    if image.url.starts_with("file:") {
        return Err("This restore image is already on this computer.".into());
    }
    // A download that cannot fit is refused before it starts, with the size Apple's server gave.
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    if let Some(size) = size {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        boxcraft_io::storage::free_space(dir, size.saturating_add(GIB)).map_err(|e| e.to_string())?;
    }
    #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
    let _ = size;
    boxcraft_io::catalog::download_restore(&image.url, dir, progress).map_err(|e| e.to_string())
}

/// A restore image still to be downloaded, against the folder it goes to.
#[derive(Clone, Copy, Debug)]
struct Download {
    bytes: u64,
    /// Free bytes on the download folder's volume.
    free: u64,
    /// Whether that volume is also the library's.
    shared: bool,
}

fn gib(bytes: u64) -> String {
    format!("{:.1} GiB", bytes as f64 / GIB as f64)
}

/// Why an install of macOS does not fit: the download needs its size plus 1 GiB on its folder's volume, and the
/// library's volume needs the installer's working space or the new disk of `disk_gib`, whichever is larger, plus
/// the download when it lands there too. A sparse disk is counted whole, as [`Manager::disk_space_shortfall`] does.
fn macos_shortfall(disk_gib: Option<u32>, library_free: u64, download: Option<Download>) -> Option<String> {
    let working = MACOS_INSTALL_FREE_GIB * GIB;
    let disk = disk_gib.map_or(0, |gib| u64::from(gib) * GIB);
    let image = download.filter(|d| d.shared).map_or(0, |d| d.bytes);
    let needed = working.max(disk).saturating_add(image);
    if needed > library_free {
        let room = match disk_gib {
            Some(size) if disk > working => format!("the new disk's full {size} GiB capacity"),
            _ => format!("{} of working space for Apple's installer", gib(working)),
        };
        let parts = match image {
            0 => room,
            bytes => format!("the {} download and {room}", gib(bytes)),
        };
        let capacity_note = if disk > working {
            " The disk grows as the guest writes, but BoxCraft checks that there is room for its full capacity."
        } else {
            ""
        };
        return Some(format!(
            "macOS does not fit: installing it needs {} free on the library's volume for {parts}, and it has {}.{capacity_note} Free up space first.",
            gib(needed),
            gib(library_free)
        ));
    }
    let download = download?;
    let needed = download.bytes.saturating_add(GIB);
    (needed > download.free).then(|| {
        format!(
            "The restore image does not fit: its download needs {} free in the download folder's volume, and it has {}. Free up space first.",
            gib(needed),
            gib(download.free)
        )
    })
}

/// The nearest folder of `path` that exists, which is where a new folder there would be made.
fn existing(path: &Path) -> Option<PathBuf> {
    std::path::absolute(path).ok()?.ancestors().find(|folder| folder.is_dir()).map(Path::to_path_buf)
}

/// Whether two folders are on one volume. Unknown counts as one, so its space is counted twice, not never.
fn same_volume(a: &Path, b: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        match (std::fs::metadata(a), std::fs::metadata(b)) {
            (Ok(a), Ok(b)) => a.dev() == b.dev(),
            _ => true,
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (a, b);
        true
    }
}

/// What a new macOS guest of this image is given: at least what the image needs, on Arm64.
pub fn suggest_macos(image: &RestoreImage, base: Definition) -> Definition {
    let needs_mib = u32::try_from(image.memory.div_ceil(1024 * 1024)).unwrap_or(u32::MAX);
    Definition {
        name: format!("macOS {}", image.version),
        guest: MACOS.into(),
        cpus: MACOS_CPUS.max(image.cpus),
        memory_mib: MACOS_MEMORY_MIB.max(needs_mib),
        disk_gib: MACOS_DISK_GIB,
        architecture: Architecture::Aarch64,
        firmware: crate::Firmware::Uefi,
        network: match base.network {
            Network::Nat | Network::Disconnected => base.network,
            _ => Network::Nat,
        },
        ..base
    }
}

/// Why a macOS guest cannot be installed with these settings, or None.
pub fn macos_refusal(config: &Definition, image: Option<&RestoreImage>) -> Option<String> {
    if !cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        return Some(MACOS_HOST.into());
    }
    if !is_macos(config) {
        return Some(format!("Set this machine's guest OS to {MACOS} first."));
    }
    if config.architecture.resolved() != Architecture::Aarch64 {
        return Some("A macOS guest is an Arm64 machine. Set the architecture to Arm64.".into());
    }
    if config.disk_gib < MACOS_MIN_DISK_GIB {
        return Some(format!("macOS needs a disk of at least {MACOS_MIN_DISK_GIB} GiB here."));
    }
    if !matches!(config.network, Network::Nat | Network::Disconnected) {
        return Some("A macOS guest has NAT or no network. Choose NAT in Settings.".into());
    }
    if config.tpm {
        return Some("Apple's framework gives a macOS guest no TPM. Turn the TPM off in Settings.".into());
    }
    let image = image?;
    if !image.supported {
        return Some(format!("This Mac cannot run macOS {} ({}).", image.version, image.build));
    }
    let needs_mib = image.memory.div_ceil(1024 * 1024);
    if config.cpus < image.cpus || u64::from(config.memory_mib) < needs_mib {
        return Some(format!(
            "macOS {} needs at least {} virtual CPUs and {needs_mib} MiB of memory.",
            image.version, image.cpus
        ));
    }
    None
}

/// Check an account for unattended setup before anything starts. Apple's framework checks it again.
pub fn validate_mac_account(account: &MacAccount<'_>) -> Result<(), String> {
    let user = account.user;
    if user.is_empty()
        || user.len() > 31
        || !user.starts_with(|c: char| c.is_ascii_lowercase())
        || !user.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b))
    {
        return Err("Enter an account name of up to 31 lowercase letters, digits, dots, dashes or underscores, starting with a letter.".into());
    }
    let name = account.full_name;
    if name.trim().is_empty() || name.trim() != name || name.chars().count() > 80 || name.chars().any(char::is_control)
    {
        return Err("Enter a full name of up to 80 characters.".into());
    }
    let password = account.password;
    if password.is_empty() || password.chars().count() > 128 || password.chars().any(char::is_control) {
        return Err("Enter a password of up to 128 characters, with no line breaks.".into());
    }
    Ok(())
}

impl Manager {
    /// Why installing macOS on machine `id` does not fit on this computer's volumes, or None. `download` is
    /// the folder and size of a restore image still to be downloaded, None for a local one. The library's volume
    /// needs the installer's working space and, when the machine has no disk yet, the new disk; the download
    /// counts on the volume it lands on. Free space that cannot be read is not refused here.
    pub fn macos_space_refusal(&self, id: MachineId, download: Option<(&Path, u64)>) -> Option<String> {
        let machine = self.get(id).ok()?;
        let library = existing(std::path::absolute(self.path()).ok()?.parent()?)?;
        let library_free = boxcraft_io::storage::free_bytes(&library)?;
        let download = match download {
            None => None,
            Some((dir, bytes)) => {
                let folder = existing(dir)?;
                let free = boxcraft_io::storage::free_bytes(&folder)?;
                Some(Download { bytes, free, shared: same_volume(&folder, &library) })
            }
        };
        macos_shortfall(machine.disk.is_none().then_some(machine.config.disk_gib), library_free, download)
    }

    /// Download Apple's restore image into `dir` to install it on machine `id`, once the machine's settings and
    /// the whole install, the download included, are known to fit. Nothing is downloaded otherwise.
    pub fn download_macos_install(
        &self,
        id: MachineId,
        image: &RestoreImage,
        dir: &Path,
        progress: &mut dyn FnMut(&'static str, u64, u64) -> bool,
    ) -> Result<PathBuf, String> {
        let machine = self.get(id).map_err(|e| e.to_string())?;
        if let Some(refusal) = macos_refusal(&machine.config, Some(image)) {
            return Err(refusal);
        }
        let size = macos_download_size(image)?;
        if let Some(why) = self.macos_space_refusal(id, size.map(|bytes| (dir, bytes))) {
            return Err(why);
        }
        download_sized(image, dir, size, progress)
    }

    /// Install macOS from the restore image at `ipsw` on machine `id`, making its Apple disk first when it
    /// has none. `progress` gets each whole percent and stops the install by returning false. A stopped or
    /// failed install leaves a disk with no macOS, which another install may use.
    pub fn install_macos(
        &mut self,
        id: MachineId,
        ipsw: &Path,
        progress: &mut dyn FnMut(u8) -> bool,
    ) -> Result<(), String> {
        let machine = self.get(id).map_err(|e| e.to_string())?;
        if let Some(refusal) = macos_refusal(&machine.config, None) {
            return Err(refusal);
        }
        if self.is_running(id) {
            return Err("This machine is running. Power it off first.".into());
        }
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        {
            if let Some(why) = self.macos_space_refusal(id, None) {
                return Err(why);
            }
            if machine.disk.is_none() {
                self.allocate_disk_on(id, crate::EngineChoice::Native)?;
            } else if self.disk_engine(id) != Some(crate::DiskEngine::Apple) {
                return Err("This machine's disk is not an Apple Virtualization disk, which macOS needs. Make a new machine for macOS.".into());
            }
            let lease = self.lease(id)?;
            if lease.apple_macos().map_err(|e| e.to_string())? {
                return Err("macOS is already installed on this machine's disk.".into());
            }
            let _ = lease.apple_install_leftovers();
            let (efi, lock) = lease.apple_boot_files().map_err(|e| e.to_string())?;
            let config = self.get(id).map_err(|e| e.to_string())?.config.clone();
            let installed = boxcraft_host::install_macos(&config, &efi, lock, ipsw, progress);
            if installed.is_err() {
                let _ = lease.apple_install_leftovers();
            }
            installed
        }
        // `macos_refusal` already refused every other host.
        #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
        {
            let _ = (ipsw, progress);
            Err(MACOS_HOST.into())
        }
    }

    /// Whether macOS is installed on this machine's disk.
    pub fn macos_installed(&self, id: MachineId) -> Result<bool, String> {
        if self.get(id).map_err(|e| e.to_string())?.disk.is_none()
            || self.disk_engine(id) != Some(crate::DiskEngine::Apple)
        {
            return Ok(false);
        }
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        return self.lease(id)?.apple_macos().map_err(|e| e.to_string());
        #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
        Ok(false)
    }

    /// The first boot of a macOS guest after its install, with unattended setup making `account`. `embedded`
    /// gives the desktop's console, else the guest runs detached as after `start`. Refused unless the user
    /// accepted Apple's licence, which Setup Assistant would otherwise show.
    pub fn start_macos_setup(
        &self,
        id: MachineId,
        account: &MacAccount<'_>,
        accept_license: bool,
        embedded: bool,
    ) -> Result<LiveSession, String> {
        if !accept_license {
            return Err(MACOS_LICENSE.into());
        }
        validate_mac_account(account)?;
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        return self.apple_start_as(id, None, &Default::default(), embedded, Some(account));
        #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
        {
            let _ = (id, embedded);
            Err(MACOS_HOST.into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn image(cpus: u16, gib: u64) -> RestoreImage {
        RestoreImage {
            url: "https://updates.cdn-apple.com/a/b.ipsw".into(),
            version: "27.3.1".into(),
            build: "26C91".into(),
            supported: true,
            cpus,
            memory: gib << 30,
        }
    }

    #[test]
    fn a_suggested_guest_has_at_least_what_the_image_needs_and_no_less_than_the_usual() {
        let small = suggest_macos(&image(2, 4), Definition::default());
        let large = suggest_macos(&image(16, 64), Definition::default());
        assert!(is_macos(&small) && small.validate().is_ok());
        assert!(small.cpus >= 2 && u64::from(small.memory_mib) >= 4 << 10);
        assert!(large.cpus >= 16 && u64::from(large.memory_mib) >= 64 << 10);
        assert!(large.cpus > small.cpus && large.memory_mib > small.memory_mib);
        assert!(small.disk_gib >= MACOS_MIN_DISK_GIB && small.architecture == Architecture::Aarch64);
    }

    #[test]
    fn a_macos_image_keeps_the_new_machine_network_preference() {
        for network in [Network::Nat, Network::Disconnected] {
            let base = Definition { network, ..Definition::default() };
            assert_eq!(suggest_macos(&image(2, 4), base).network, network);
        }
        let unsupported = Definition { network: Network::HostOnly, ..Definition::default() };
        assert_eq!(suggest_macos(&image(2, 4), unsupported).network, Network::Nat);
    }

    #[test]
    fn settings_below_the_image_or_off_the_mac_platform_are_refused() {
        let ok = suggest_macos(&image(2, 4), Definition::default());
        let refused = |config: &Definition, image: Option<&RestoreImage>| macos_refusal(config, image);
        if !cfg!(all(target_os = "macos", target_arch = "aarch64")) {
            assert_eq!(refused(&ok, None).as_deref(), Some(MACOS_HOST));
            return;
        }
        assert_eq!(refused(&ok, Some(&image(2, 4))), None);
        assert!(refused(&ok, Some(&image(8, 4))).is_some_and(|why| why.contains("at least")));
        assert!(refused(&ok, Some(&image(2, 64))).is_some_and(|why| why.contains("at least")));
        assert!(refused(&ok, Some(&RestoreImage { supported: false, ..image(2, 4) })).is_some());
        for changed in [
            Definition { guest: "Ubuntu".into(), ..ok.clone() },
            Definition { architecture: Architecture::X86_64, ..ok.clone() },
            Definition { disk_gib: MACOS_MIN_DISK_GIB - 1, ..ok.clone() },
            Definition { network: Network::Bridged, ..ok.clone() },
            Definition { tpm: true, ..ok.clone() },
        ] {
            assert!(refused(&changed, None).is_some(), "{changed:?}");
        }
    }

    #[test]
    fn an_install_that_cannot_fit_after_its_download_is_refused_before_it() {
        const GB: u64 = 1_000_000_000;
        let image = 26 * GB;
        let shared = |free| Some(Download { bytes: image, free, shared: true });
        // 49 GiB free: the download alone fits, the install after it does not.
        let free = 49 * GIB;
        assert!(macos_shortfall(None, free, None).is_none(), "the working space alone fits");
        assert!(free > image + GIB, "the download alone fits");
        let refusal = macos_shortfall(Some(MACOS_DISK_GIB), free, shared(free)).expect("refused");
        assert!(refusal.contains("49.0 GiB") && refusal.contains("library's volume"), "{refusal}");
        assert!(refusal.contains("capacity") && refusal.contains("grows as the guest writes"), "{refusal}");
        // The same download kept on another volume leaves the library its space.
        let elsewhere = Some(Download { bytes: image, free: 40 * GIB, shared: false });
        assert!(macos_shortfall(Some(40), free, elsewhere).is_none());
        assert!(macos_shortfall(Some(40), free, shared(free)).is_some(), "but not on the library's volume");
        // A disk larger than the working space asks for more, and a machine that has its disk asks for none.
        let roomy = u64::from(MACOS_DISK_GIB) * GIB + image;
        assert!(macos_shortfall(Some(MACOS_DISK_GIB), roomy, shared(roomy)).is_none());
        assert!(macos_shortfall(Some(MACOS_DISK_GIB + 1), roomy, shared(roomy)).is_some());
        assert!(macos_shortfall(None, roomy - GIB, shared(roomy - GIB)).is_none());
        // A download folder too small for the image is refused even when the library has room.
        let cramped = Some(Download { bytes: image, free: image, shared: false });
        assert!(macos_shortfall(Some(40), roomy, cramped).is_some_and(|why| why.contains("download")));
    }

    #[test]
    fn this_computer_checks_a_machine_against_the_library_and_download_volumes() {
        if !cfg!(all(target_os = "macos", target_arch = "aarch64")) {
            // Only an Apple silicon Mac can create a macOS guest to check.
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let mut manager = crate::Manager::open(Some(dir.path().join("lab.json"))).unwrap();
        // The image's minimum, two CPUs and 4 GiB, fits every runner; the suggestion's 4 CPUs and 8 GiB may not.
        let config = Definition { cpus: 2, memory_mib: 4096, ..suggest_macos(&image(2, 4), Definition::default()) };
        let id = manager.create(config).unwrap();
        if boxcraft_io::storage::free_bytes(dir.path()).is_none() {
            return;
        }
        // The download folder does not exist yet: the volume it would be made on is checked.
        let folder = dir.path().join("Downloads").join("macOS");
        assert!(manager.macos_space_refusal(id, Some((&folder, u64::MAX / 2))).is_some());
        assert!(!folder.exists(), "checking makes no folder");
    }

    #[test]
    fn an_unattended_account_needs_a_plain_name_and_a_one_line_password() {
        let account =
            |user, full_name, password| MacAccount { user, full_name, password, autologin: false, remote_login: false };
        assert!(validate_mac_account(&account("ada", "Ada Lovelace", "correct horse")).is_ok());
        for bad in [
            account("", "Ada", "pw"),
            account("Ada", "Ada", "pw"),
            account("1ada", "Ada", "pw"),
            account("ada lovelace", "Ada", "pw"),
            account("ada", " ", "pw"),
            account("ada", "Ada", ""),
            account("ada", "Ada", "two\nlines"),
        ] {
            assert!(validate_mac_account(&bad).is_err());
        }
    }
}
