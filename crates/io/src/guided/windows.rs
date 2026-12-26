//! Windows Setup answer file on a second disc.
//!
//! Installed Windows 11 build 26300.9457; nothing else was tried. It is not in RECIPES: the
//! media has no pinned digest, so the user confirms the file. See docs/GUIDED-SETUP.md.
use super::{Account, MARKER, boot_modes, private_dir, seed_iso, validate};
use std::path::{Path, PathBuf};
use tempfile::TempDir;
use zeroize::Zeroizing;

/// Microsoft's published Windows 11 minimums. The engine refuses less.
pub const CPUS: u16 = 2;
pub const MEMORY_MIB: u32 = 4096;
pub const DISK_GIB: u32 = 64;

pub fn requirements() -> String {
    format!(
        "Windows guided setup needs x86-64, {CPUS} CPUs, {MEMORY_MIB} MiB memory, a {DISK_GIB} GiB disk or larger, and either BIOS or UEFI with Secure Boot and a TPM 2.0 device. On an Apple silicon Mac it needs an Arm64 machine with UEFI whose guest OS is set to Windows, with the same CPUs, memory and disk."
    )
}

/// The machine Setup runs on. It decides the component architecture in the answer file, the disk
/// layout, and which of Setup's own checks the answer file skips.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Target {
    /// x86-64 with BIOS: one MBR partition, and Setup's TPM and Secure Boot checks skipped.
    Bios,
    /// x86-64 with UEFI, Secure Boot firmware and a TPM: a GPT layout and no check skipped.
    Uefi,
    /// Arm64 with UEFI on QEMU's `virt` board: a GPT layout. The Secure Boot check is skipped only when
    /// the machine's firmware has no Secure Boot, and the TPM check only when the machine has no TPM.
    Arm { tpm: bool, secure_boot: bool },
}

impl Target {
    fn uefi(self) -> bool {
        self != Self::Bios
    }
    /// The architecture of the media and drivers it takes.
    pub fn media(self) -> Media {
        if matches!(self, Self::Arm { .. }) { Media::Arm64 } else { Media::X64 }
    }
    /// The checks the answer file tells Setup to skip, by their LabConfig names.
    fn skipped(self) -> &'static [&'static str] {
        match self {
            Self::Bios | Self::Arm { tpm: false, secure_boot: false } => &["TPM", "SecureBoot"],
            Self::Arm { tpm: true, secure_boot: false } => &["SecureBoot"],
            Self::Arm { tpm: false, secure_boot: true } => &["TPM"],
            Self::Uefi | Self::Arm { tpm: true, secure_boot: true } => &[],
        }
    }
}

/// The architecture stock English (United States) Microsoft media is for.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Media {
    X64,
    Arm64,
}

pub struct Answers<'a> {
    pub account: Account<'a>,
    /// Image name inside the installer, such as "Windows 11 Pro". None lets Setup ask.
    pub edition: Option<&'a str>,
    /// Written only when the user typed one. None leaves the key empty, as "I don't have a product key" does.
    pub product_key: Option<&'a str>,
    /// The user accepted the Microsoft licence terms. Without it Setup shows them.
    pub accept_license: bool,
    /// The user confirmed media that BoxCraft cannot check against a pinned digest.
    pub unverified_media: bool,
}

/// Where on the VirtIO driver disc the network driver for this machine's Windows is. The disc
/// sorts drivers by device, Windows version and architecture. Only Windows 11 has been installed.
pub fn network_driver(media: Media) -> &'static str {
    match media {
        Media::Arm64 => r"NetKVM\w11\ARM64\netkvm.inf",
        Media::X64 => r"NetKVM\w11\amd64\netkvm.inf",
    }
}

/// The folder each driver of the disc keeps for this machine's Windows, such as `w11\ARM64` under
/// `viogpudo` for the graphics driver.
pub fn driver_folder(media: Media) -> &'static str {
    match media {
        Media::Arm64 => r"w11\ARM64",
        Media::X64 => r"w11\amd64",
    }
}

/// The drive letters Setup can give a disc drive. A and B are floppies and C is the new disk.
const DISC_LETTERS: &str = "D E F G H I J K L M N O P Q R S T U V W X Y Z";

/// Adds every driver the disc has for this Windows to the driver store: network, graphics, memory
/// balloon, serial, entropy and the rest. The disc is the drive that holds the network driver,
/// whatever letter Windows gave it, and a driver with no build for this Windows is passed over.
/// `install` also installs each on a device that is there now. Without the disc it does nothing.
fn add_drivers_command(media: Media, install: bool) -> String {
    let (inf, folder) = (network_driver(media), driver_folder(media));
    let install = if install { " /install" } else { "" };
    format!(
        r#"cmd /c "for %d in ({DISC_LETTERS}) do @if exist %d:\{inf} for /d %f in (%d:\*) do @if exist %f\{folder}\*.inf pnputil /add-driver %f\{folder}\*.inf{install}""#
    )
}

/// Where the disc keeps the QEMU guest agent's installer. It is the only build on the disc, for
/// x64, and runs on Windows on Arm through its x64 emulation.
pub const GUEST_AGENT: &str = r"guest-agent\qemu-ga-x86_64.msi";

/// What installs the QEMU guest agent on x64, and returns when its installer has ended.
fn install_agent() -> String {
    format!(
        r#"(for %d in ({DISC_LETTERS}) do @if exist %d:\{GUEST_AGENT} start "" /wait msiexec /i %d:\{GUEST_AGENT} /qn /norestart)"#
    )
}

/// Commands, each run elevated in the guest, that install the QEMU guest agent from the disc as
/// a service starting at boot, on Arm. The installer, which does that on x64, fails there to register its VSS
/// provider, so its files are only extracted there and the service is made without the provider.
/// For an answer file: `&` is written `&amp;`. Without the disc they do nothing.
fn arm_agent_commands() -> Vec<String> {
    const STAGE: &str = r"C:\Windows\Temp\boxcraft-qga";
    const HOME: &str = r"C:\Program Files\Qemu-ga";
    vec![
        format!(
            r#"cmd /c "for %d in ({DISC_LETTERS}) do @if exist %d:\{GUEST_AGENT} start "" /wait msiexec /a %d:\{GUEST_AGENT} /qn TARGETDIR={STAGE}""#
        ),
        format!(
            r#"cmd /c "if exist "{STAGE}\QEMU Guest Agent\Qemu-ga\qemu-ga.exe" xcopy /e /i /q /y "{STAGE}\QEMU Guest Agent\Qemu-ga" "{HOME}"""#
        ),
        format!(
            r#"cmd /c "if exist "{HOME}\qemu-ga.exe" sc create QEMU-GA binPath= "\"{HOME}\qemu-ga.exe\" -d --retry-path" start= auto DisplayName= "QEMU Guest Agent"""#
        ),
        format!(r#"cmd /c "rd /s /q {STAGE}""#),
    ]
}

/// Run in the guest by an administrator: adds every driver of the driver disc for this Windows,
/// the network driver among them, and installs each on its device. For a command typed at a prompt.
pub fn add_drivers(media: Media) -> String {
    add_drivers_command(media, true)
}

/// Said before guided setup attaches the driver disc. `bundled` says whether it is made from the
/// drivers this package carries, or downloaded.
pub fn drivers_notice(media: Media, bundled: bool) -> String {
    let (missing, after) = match media {
        Media::Arm64 => (
            "Windows has no driver for this machine's VirtIO network adapter.",
            "From the first start from disk the machine has VirtIO graphics, whose driver is among them, for screen sizes other than 800 × 600, unless its display was chosen in Settings. The first sign-in",
        ),
        Media::X64 => (
            "Windows has no driver for this machine's VirtIO devices: the memory balloon and the port to the guest agent.",
            "The first sign-in",
        ),
    };
    let after = format!(
        "{after} also installs the disc's QEMU guest agent as a service, so BoxCraft can set the guest's clock and ask for its address."
    );
    let disc = crate::catalog::virtio_win();
    if bundled {
        return format!(
            "{missing} Guided setup attaches a disc of the Windows 10 and 11 drivers from {}, which the Fedora Project publishes and this BoxCraft package carries, checked against the list built into BoxCraft, and the answer file adds its drivers to Windows. {after} Nothing is downloaded.",
            disc.name
        );
    }
    format!(
        "{missing} Guided setup attaches the {} disc ({} MiB, {}), which the Fedora Project publishes, and the answer file adds its drivers to Windows. {after} This BoxCraft carries no copy of its drivers, so the disc is downloaded once into the library's Media folder and its SHA-256 is checked before it is used.",
        disc.name,
        disc.iso_size.div_ceil(1 << 20),
        disc.url
    )
}

/// What Windows is left without when the user declines the driver disc.
pub fn without_drivers(media: Media) -> &'static str {
    match media {
        Media::Arm64 => {
            "The VirtIO driver disc is left out, as asked. Windows will have no network until its VirtIO network driver is added"
        }
        Media::X64 => {
            "The VirtIO driver disc is left out, as asked. Windows has its network, and no QEMU guest agent or memory balloon until they are installed"
        }
    }
}

/// What guided Windows setup does that the user must read before it starts: which of Setup's checks
/// the answer file skips for this machine, where the password goes, and whether the driver disc is
/// used: `drivers` is `None` without it, and otherwise whether it is made from bundled drivers.
pub fn notice(target: Target, drivers: Option<bool>) -> String {
    const KEY: &str = "BoxCraft presses a key once at the disc's \"Press any key to boot from CD or DVD\" prompt.";
    let checks = match target {
        Target::Uefi => format!(
            "This machine has UEFI with Secure Boot firmware and a TPM 2.0 device, so Windows Setup runs its own checks and the answer file skips none of them. {KEY}"
        ),
        Target::Bios => "This machine starts with BIOS, without Secure Boot, and guided setup runs without a TPM, so the answer file tells Windows Setup to skip its TPM 2.0 and Secure Boot checks.".into(),
        Target::Arm { tpm: true, secure_boot: true } => format!(
            "This Arm64 machine has UEFI with Secure Boot firmware and a TPM 2.0 device, so Windows Setup runs its own checks and the answer file skips none of them. {KEY}"
        ),
        Target::Arm { tpm: false, secure_boot: true } => format!(
            "This Arm64 machine has UEFI with Secure Boot firmware and no TPM, so the answer file tells Windows Setup to skip its TPM 2.0 check. Setup checks Secure Boot itself. {KEY}"
        ),
        Target::Arm { tpm: true, secure_boot: false } => format!(
            "This Arm64 machine has UEFI and a TPM 2.0 device, and its firmware has no Secure Boot, so the answer file tells Windows Setup to skip its Secure Boot check. Setup checks the TPM itself. {KEY}"
        ),
        Target::Arm { tpm: false, secure_boot: false } => format!(
            "This Arm64 machine has UEFI without a TPM, and its firmware has no Secure Boot, so the answer file tells Windows Setup to skip its TPM 2.0 and Secure Boot checks. {KEY}"
        ),
    };
    // A Mac has no memory-backed folder like /dev/shm.
    let held = if cfg!(target_os = "macos") { "in your account's private temporary folder" } else { "held in memory" };
    let drivers = drivers.map(|bundled| format!(" {}", drivers_notice(target.media(), bundled))).unwrap_or_default();
    format!(
        "{checks} Windows Setup accepts no password hash: the password is written as typed to an answer disc {held}, which is removed once the installer has opened it. Without a product key Windows is installed without one and is not activated. Setup runs offline and powers the machine off when the new account has signed in.{drivers}"
    )
}

pub const UNVERIFIED: &str = "BoxCraft cannot verify a Windows image. Compare its SHA-256 with the value Microsoft publishes, then confirm that you trust this file.";

const LOCALE: &str = "<InputLocale>en-US</InputLocale><SystemLocale>en-US</SystemLocale><UILanguage>en-US</UILanguage><UserLocale>en-US</UserLocale>";

/// Renders autounattend.xml for a guest with one blank disk: one MBR partition for BIOS or a GPT
/// layout for UEFI, with the checks skipped that [`Target`] names. Windows Setup accepts no password
/// hash, so the result holds the password and belongs in private storage only. With `drivers` the
/// file also adds the network driver from the VirtIO driver disc, which the caller attaches.
pub fn autounattend(answers: &Answers, target: Target, drivers: bool) -> Result<String, String> {
    let uefi = target.uefi();
    let component = format!(
        r#"processorArchitecture="{}" publicKeyToken="31bf3856ad364e35" language="neutral" versionScope="nonSxS""#,
        if target.media() == Media::Arm64 { "arm64" } else { "amd64" }
    );
    let Account { user, hostname, password } = answers.account;
    validate(user, hostname, password)?;
    if user.len() > 20 {
        return Err("Windows usernames have at most 20 characters.".into());
    }
    if ["administrator", "guest", "defaultaccount", "wdagutilityaccount", "system"].contains(&user) {
        return Err("Choose a username that Windows does not reserve.".into());
    }
    if hostname.len() > 15 || hostname.bytes().all(|b| b.is_ascii_digit()) {
        return Err("Windows computer names have at most 15 characters and are not all digits.".into());
    }
    if password.len() > 127 || password.trim() != password {
        return Err("Windows passwords have at most 127 characters and no space at either end.".into());
    }
    let edition = match answers.edition {
        Some(name)
            if (1..=64).contains(&name.len())
                && name.trim() == name
                && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b' ') =>
        {
            format!(
                r#"<InstallFrom><MetaData wcm:action="add"><Key>/IMAGE/NAME</Key><Value>{name}</Value></MetaData></InstallFrom>"#
            )
        }
        Some(_) => return Err("Type the edition as Setup names it, such as Windows 11 Pro.".into()),
        None => String::new(),
    };
    let key = match answers.product_key {
        Some(key)
            if key.len() == 29
                && key.split('-').count() == 5
                && key.split('-').all(|part| part.len() == 5 && part.bytes().all(|b| b.is_ascii_alphanumeric())) =>
        {
            format!("<ProductKey><Key>{key}</Key><WillShowUI>OnError</WillShowUI></ProductKey>")
        }
        Some(_) => return Err("A product key has five groups of five letters or digits.".into()),
        // With no ProductKey element, build 26300 media stops at Setup's Product key page. An empty
        // one is the answer "I don't have a product key": Setup goes on and Windows is not activated.
        None => "<ProductKey><Key></Key><WillShowUI>OnError</WillShowUI></ProductKey>".into(),
    };
    let (eula, hide_eula) = if answers.accept_license {
        ("<AcceptEula>true</AcceptEula>", "<HideEULAPage>true</HideEULAPage>")
    } else {
        ("", "")
    };
    let password = Zeroizing::new(craft_xml::esc(password).to_string());
    let password = password.as_str();
    // Windows 11 Setup refuses a guest without a TPM or Secure Boot. LabConfig is the setup switch
    // for that; Windows 10 and Server ignore it.
    let bypass: String = target
        .skipped()
        .iter()
        .enumerate()
        .map(|(order, check)| {
            format!(
                r#"<RunSynchronousCommand wcm:action="add"><Order>{}</Order><Path>reg add HKLM\SYSTEM\Setup\LabConfig /v Bypass{check}Check /t REG_DWORD /d 1 /f</Path></RunSynchronousCommand>"#,
                order + 1
            )
        })
        .collect();
    let bypass = if bypass.is_empty() { bypass } else { format!("<RunSynchronous>{bypass}</RunSynchronous>") };
    // Microsoft's documented UEFI layout: an EFI system partition, the reserved partition, then Windows.
    let (create, modify, windows) = if uefi {
        (
            r#"<CreatePartition wcm:action="add"><Order>1</Order><Type>EFI</Type><Size>260</Size></CreatePartition><CreatePartition wcm:action="add"><Order>2</Order><Type>MSR</Type><Size>16</Size></CreatePartition><CreatePartition wcm:action="add"><Order>3</Order><Type>Primary</Type><Extend>true</Extend></CreatePartition>"#,
            r#"<ModifyPartition wcm:action="add"><Order>1</Order><PartitionID>1</PartitionID><Format>FAT32</Format><Label>System</Label></ModifyPartition><ModifyPartition wcm:action="add"><Order>2</Order><PartitionID>3</PartitionID><Format>NTFS</Format><Label>Windows</Label></ModifyPartition>"#,
            3,
        )
    } else {
        (
            r#"<CreatePartition wcm:action="add"><Order>1</Order><Type>Primary</Type><Extend>true</Extend></CreatePartition>"#,
            r#"<ModifyPartition wcm:action="add"><Order>1</Order><PartitionID>1</PartitionID><Format>NTFS</Format><Label>Windows</Label><Active>true</Active></ModifyPartition>"#,
            1,
        )
    };
    // Setup's specialize pass runs in the installed Windows, as the system, before any account
    // exists. Disc drive letters are not fixed, so the command tries each. The machine has no
    // network adapter and only a plain framebuffer during setup: the drivers wait in the driver
    // store for the devices of the first start from disk.
    let drivers = if drivers {
        let command = add_drivers_command(target.media(), false);
        format!(
            r#"
<component name="Microsoft-Windows-Deployment" {component}>
<RunSynchronous><RunSynchronousCommand wcm:action="add"><Order>1</Order><Path>{command}</Path></RunSynchronousCommand></RunSynchronous>
</component>"#
        )
    } else {
        String::new()
    };
    // The first sign-in runs elevated, so it installs the QEMU guest agent from the disc as a
    // service that starts with the next boot. Its installer is x64 and fails on Windows on Arm
    // when it registers its VSS provider, so there the files are only extracted (`/a`) and the
    // service is made with the same command line the installer gives it. Snapshots of a running
    // guest are never made through VSS, so nothing BoxCraft does needs the provider. The last
    // command signs the end of setup and powers off.
    let mut first_logon = vec![
        r#"reg add "HKLM\SOFTWARE\Microsoft\Windows NT\CurrentVersion\Winlogon" /v AutoAdminLogon /t REG_SZ /d 0 /f"#
            .to_owned(),
    ];
    // Windows on Arm has no driver for the board's serial port, so with the disc's VirtIO serial
    // driver the line also goes to the port guided setup adds for it (`boxcraft.install`, named in
    // boxcraft-host). A port that is not there only fails its own write.
    // On x64 the agent is installed by the last command itself, so that nothing powers the guest off
    // while the installer runs, whether or not Windows waits for one command before the next.
    // Without the agent Windows is installed all the same, so its installer failing is no failure.
    let before = match target.media() {
        _ if drivers.is_empty() => String::new(),
        Media::X64 => format!("{} &amp; ", install_agent()),
        Media::Arm64 => {
            first_logon.extend(arm_agent_commands());
            format!(r"(echo {MARKER}&gt;\\.\Global\boxcraft.install) &amp; ")
        }
    };
    first_logon.push(format!(r#"cmd /c "{before}echo {MARKER}&gt;COM1 &amp; shutdown /s /t 0""#));
    let first_logon: String = first_logon
        .iter()
        .enumerate()
        .map(|(i, command)| {
            format!(
                r#"<SynchronousCommand wcm:action="add"><Order>{}</Order><CommandLine>{command}</CommandLine></SynchronousCommand>"#,
                i + 1
            )
        })
        .collect();
    Ok(format!(
        r#"<?xml version="1.0" encoding="utf-8"?>
<unattend xmlns="urn:schemas-microsoft-com:unattend" xmlns:wcm="http://schemas.microsoft.com/WMIConfig/2002/State">
<settings pass="windowsPE">
<component name="Microsoft-Windows-International-Core-WinPE" {component}>
<SetupUILanguage><UILanguage>en-US</UILanguage></SetupUILanguage>{LOCALE}
</component>
<component name="Microsoft-Windows-Setup" {component}>
{bypass}
<DiskConfiguration><WillShowUI>OnError</WillShowUI>
<Disk wcm:action="add"><DiskID>0</DiskID><WillWipeDisk>true</WillWipeDisk>
<CreatePartitions>{create}</CreatePartitions>
<ModifyPartitions>{modify}</ModifyPartitions>
</Disk></DiskConfiguration>
<ImageInstall><OSImage>{edition}<InstallTo><DiskID>0</DiskID><PartitionID>{windows}</PartitionID></InstallTo></OSImage></ImageInstall>
<UserData>{key}{eula}</UserData>
</component>
</settings>
<settings pass="specialize">
<component name="Microsoft-Windows-Shell-Setup" {component}>
<ComputerName>{hostname}</ComputerName><TimeZone>UTC</TimeZone>
</component>{drivers}
</settings>
<settings pass="oobeSystem">
<component name="Microsoft-Windows-International-Core" {component}>{LOCALE}</component>
<component name="Microsoft-Windows-Shell-Setup" {component}>
<OOBE>{hide_eula}<HideOnlineAccountScreens>true</HideOnlineAccountScreens><HideWirelessSetupInOOBE>true</HideWirelessSetupInOOBE><ProtectYourPC>3</ProtectYourPC></OOBE>
<UserAccounts><LocalAccounts><LocalAccount wcm:action="add"><Name>{user}</Name><Group>Administrators</Group><Password><Value>{password}</Value><PlainText>true</PlainText></Password></LocalAccount></LocalAccounts></UserAccounts>
<AutoLogon><Enabled>true</Enabled><LogonCount>1</LogonCount><Username>{user}</Username><Password><Value>{password}</Value><PlainText>true</PlainText></Password></AutoLogon>
<FirstLogonCommands>{first_logon}</FirstLogonCommands>
</component>
</settings>
</unattend>
"#
    ))
}

/// Validate every Windows guided-setup answer rule (username, computer name, password, edition,
/// product key) without retaining the rendered answer file in memory.
pub fn validate_answers(answers: &Answers, target: Target, drivers: bool) -> Result<(), String> {
    let _ = Zeroizing::new(autounattend(answers, target, drivers)?);
    Ok(())
}

/// Owns the answer disc. Drop after QEMU opens it, or on abort. No Debug or Serialize on purpose.
pub struct Prepared {
    pub seed: PathBuf,
    _answers: TempDir,
}

/// What the label and boot catalog say this is: 64-bit English (United States) Microsoft media that
/// boots with BIOS, as stock x64 media does beside UEFI, or Arm64 media that boots with UEFI.
/// Evidence of fit, never of authenticity.
pub fn media(iso: &Path) -> Option<Media> {
    let label = crate::volume_id(iso).ok().flatten().unwrap_or_default().to_ascii_uppercase();
    let modes = boot_modes(iso)?;
    if !label.contains("EN-US") {
        return None;
    }
    match () {
        () if label.contains("X64FRE") && modes.bios => Some(Media::X64),
        () if label.contains("A64FRE") && modes.uefi => Some(Media::Arm64),
        () => None,
    }
}

/// Whether this is Microsoft's 64-bit media, in any language, that boots with UEFI. Its disc loader
/// shows "Press any key to boot from CD or DVD" for about five seconds and gives up without a key.
pub fn waits_for_key(iso: &Path) -> bool {
    let label = crate::volume_id(iso).ok().flatten().unwrap_or_default().to_ascii_uppercase();
    ["X64FRE", "A64FRE"].iter().any(|kind| label.contains(kind)) && boot_modes(iso).is_some_and(|modes| modes.uefi)
}

/// Whether this is stock x64 media, which the hosts with a desktop review install.
pub fn fits(iso: &Path) -> bool {
    media(iso) == Some(Media::X64)
}

/// The file's SHA-256, for the user to compare with the value Microsoft publishes.
pub fn sha256(iso: &Path) -> std::io::Result<String> {
    use sha2::{Digest, Sha256};
    use std::io::Read;
    let mut file = std::fs::File::open(iso)?;
    let mut hash = Sha256::new();
    let mut buf = vec![0; 256 * 1024];
    loop {
        // read() may return Interrupted, which io::copy used to retry.
        let count = match file.read(&mut buf) {
            Ok(0) => break,
            Ok(count) => count,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        hash.update(&buf[..count]);
    }
    Ok(crate::catalog::hex(&hash.finalize()))
}

/// Windows media has no pinned digest, so nothing here calls it verified. The label and boot
/// catalog are read as evidence that the answer file fits, and the user must confirm the file.
pub fn prepare(iso: &Path, answers: &Answers, target: Target, drivers: bool) -> Result<Prepared, String> {
    let text = Zeroizing::new(autounattend(answers, target, drivers)?);
    let found = media(iso);
    if found != Some(target.media()) || (target == Target::Uefi && !boot_modes(iso).is_some_and(|modes| modes.uefi)) {
        return Err(match (found, target.media()) {
            (Some(Media::Arm64), Media::X64) => "This is Arm64 Windows media, and this machine is x86-64. Guided setup installs it on an Arm64 machine on an Apple silicon Mac.".into(),
            (Some(Media::X64), Media::Arm64) => "This is x86-64 Windows media, and this machine is Arm64. Choose Microsoft's Arm64 image.".into(),
            (_, Media::Arm64) => "Guided Windows setup on Arm64 needs stock 64-bit English (United States) Microsoft Arm64 media that boots with UEFI. Choose manual install for other media.".into(),
            (_, Media::X64) => "Guided Windows setup needs stock 64-bit English (United States) Microsoft media that boots with BIOS and UEFI. Choose manual install for other media.".into(),
        });
    }
    if !answers.unverified_media {
        return Err(UNVERIFIED.into());
    }
    // Linux keeps the answer disc in memory. A Mac has no such folder: its per-account temporary
    // folder is private to the user, and the disc is deleted once QEMU has opened it.
    let answers = if cfg!(all(target_os = "linux", target_arch = "x86_64")) && target.media() == Media::X64 {
        private_dir(Path::new("/dev/shm"))?
    } else if cfg!(all(target_os = "macos", target_arch = "aarch64")) && target.media() == Media::Arm64 {
        private_dir(&std::env::temp_dir())?
    } else {
        return Err(
            "Guided Windows setup runs on Linux x86-64 for x86-64 media and on an Apple silicon Mac for Arm64 media."
                .into(),
        );
    };
    let seed = seed_iso(answers.path(), "BOXCRAFT", &[("autounattend.xml", text.as_bytes())])?;
    Ok(Prepared { seed, _answers: answers })
}

#[cfg(test)]
mod tests {
    use super::*;

    const PASSWORD: &str = "a<b>&\"c' test";
    fn parsed(text: &str) -> craft_xml::El {
        const NS: craft_xml::Canonical<'static> =
            craft_xml::Canonical::new(&[("u", "urn:schemas-microsoft-com:unattend")]);
        craft_xml::Options::canonical(&NS).strict().parse(text.as_bytes()).unwrap()
    }
    fn answers<'a>() -> Answers<'a> {
        Answers {
            account: Account { user: "tester", hostname: "lab", password: PASSWORD },
            edition: None,
            product_key: None,
            accept_license: false,
            unverified_media: false,
        }
    }

    #[test]
    fn answer_file_creates_the_account_on_disk_zero_and_reports_completion() {
        let text = autounattend(&answers(), Target::Bios, false).unwrap();
        assert!(parsed(&text).is("u:unattend"));
        for part in [
            "<Name>tester</Name><Group>Administrators</Group>",
            "<Username>tester</Username>",
            "<ComputerName>lab</ComputerName>",
            "<Value>a&lt;b&gt;&amp;\"c' test</Value><PlainText>true</PlainText>",
            "<LogonCount>1</LogonCount>",
            "echo BOXCRAFT_INSTALLED&gt;COM1 &amp; shutdown /s /t 0",
            // Without this the first start from disk signed in with no password, seen on build 26300.
            r#"<Order>1</Order><CommandLine>reg add "HKLM\SOFTWARE\Microsoft\Windows NT\CurrentVersion\Winlogon" /v AutoAdminLogon /t REG_SZ /d 0 /f</CommandLine>"#,
            "<InstallTo><DiskID>0</DiskID><PartitionID>1</PartitionID></InstallTo>",
            "BypassTPMCheck",
        ] {
            assert!(text.contains(part), "{part}");
        }
        // Exactly one disk is touched, and nothing the user did not supply is answered for them.
        assert_eq!(text.matches("<DiskID>").count(), 2);
        assert_eq!(text.matches("<DiskID>0</DiskID>").count(), 2);
        for absent in ["AcceptEula", "HideEULAPage", "InstallFrom", PASSWORD] {
            assert!(!text.contains(absent), "{absent}");
        }
        // No key is ever supplied for the user: the element is there and empty.
        assert!(
            text.contains("<UserData><ProductKey><Key></Key><WillShowUI>OnError</WillShowUI></ProductKey></UserData>")
        );
    }

    #[test]
    fn a_uefi_guest_gets_a_gpt_layout_and_no_check_is_skipped() {
        let text = autounattend(&answers(), Target::Uefi, false).unwrap();
        assert!(parsed(&text).is("u:unattend"));
        for part in [
            "<Order>1</Order><Type>EFI</Type><Size>260</Size>",
            "<Order>2</Order><Type>MSR</Type><Size>16</Size>",
            "<Order>3</Order><Type>Primary</Type><Extend>true</Extend>",
            "<PartitionID>1</PartitionID><Format>FAT32</Format>",
            "<PartitionID>3</PartitionID><Format>NTFS</Format>",
            "<InstallTo><DiskID>0</DiskID><PartitionID>3</PartitionID></InstallTo>",
            "echo BOXCRAFT_INSTALLED&gt;COM1 &amp; shutdown /s /t 0",
        ] {
            assert!(text.contains(part), "{part}");
        }
        for absent in ["LabConfig", "Bypass", "RunSynchronous", "<Active>", PASSWORD] {
            assert!(!text.contains(absent), "{absent}");
        }
        assert_eq!(text.matches("<DiskID>0</DiskID>").count(), 2);
        // The review says which of the two happens, and never both.
        assert!(
            notice(Target::Uefi, None).contains("skips none") && !notice(Target::Uefi, None).contains("to skip its")
        );
        assert!(
            notice(Target::Bios, None).contains("to skip its TPM 2.0")
                && !notice(Target::Bios, None).contains("skips none")
        );
    }

    #[test]
    fn an_arm_guest_gets_arm64_components_and_only_the_checks_it_cannot_pass_are_skipped() {
        let with_tpm = autounattend(&answers(), Target::Arm { tpm: true, secure_boot: false }, false).unwrap();
        assert!(parsed(&with_tpm).is("u:unattend"));
        assert!(with_tpm.contains(r#"processorArchitecture="arm64""#) && !with_tpm.contains("amd64"));
        // UEFI layout, as the x86-64 UEFI case, and the same completion line.
        assert!(with_tpm.contains("<Order>1</Order><Type>EFI</Type><Size>260</Size>"));
        assert!(with_tpm.contains("echo BOXCRAFT_INSTALLED&gt;COM1 &amp; shutdown /s /t 0"));
        // Without Secure Boot firmware that check is skipped. A TPM the machine has is left for Setup to check.
        assert!(with_tpm.contains("BypassSecureBootCheck") && !with_tpm.contains("BypassTPMCheck"));
        let without = autounattend(&answers(), Target::Arm { tpm: false, secure_boot: false }, false).unwrap();
        assert!(without.contains("BypassSecureBootCheck") && without.contains("BypassTPMCheck"));
        assert!(!autounattend(&answers(), Target::Uefi, false).unwrap().contains("arm64"));
        // With Secure Boot firmware, Setup checks it itself, and with the TPM too nothing is skipped.
        let checked = autounattend(&answers(), Target::Arm { tpm: true, secure_boot: true }, false).unwrap();
        // No message: the answer file holds the account and its password.
        assert!(!checked.contains("LabConfig") && !checked.contains("Bypass"));
        let no_tpm = autounattend(&answers(), Target::Arm { tpm: false, secure_boot: true }, false).unwrap();
        assert!(no_tpm.contains("BypassTPMCheck") && !no_tpm.contains("BypassSecureBootCheck"));
        // The review names what is skipped, and nothing more.
        let told = notice(Target::Arm { tpm: true, secure_boot: false }, None);
        let told_without = notice(Target::Arm { tpm: false, secure_boot: false }, None);
        assert!(told.contains("skip its Secure Boot check") && told.contains("checks the TPM itself"));
        assert!(told_without.contains("skip its TPM 2.0 and Secure Boot checks"));
        let told_checked = notice(Target::Arm { tpm: true, secure_boot: true }, None);
        assert!(told_checked.contains("skips none") && !told_checked.contains("to skip its"), "{told_checked}");
    }

    #[test]
    fn the_network_driver_is_added_from_whichever_drive_holds_the_disc_and_only_when_asked() {
        let arm = autounattend(&answers(), Target::Arm { tpm: true, secure_boot: false }, true).unwrap();
        assert!(parsed(&arm).is("u:unattend"));
        // The folder is the disc's own for Windows 11 on this architecture, and no drive letter is assumed.
        // The disc is found by its network driver, and every driver's folder for this Windows is added.
        assert!(arm.contains(r"if exist %d:\NetKVM\w11\ARM64\netkvm.inf for /d %f in (%d:\*)"));
        assert!(arm.contains(r"pnputil /add-driver %f\w11\ARM64\*.inf") && !arm.contains("/install"));
        assert!(arm.contains("for %d in (D E F") && !arm.contains("amd64"));
        // It runs before the account exists, so it comes before the oobeSystem pass.
        let (driver, oobe) = (arm.find("pnputil").unwrap(), arm.find(r#"pass="oobeSystem""#).unwrap());
        assert!(arm.find(r#"pass="specialize""#).unwrap() < driver && driver < oobe);
        let x64 = autounattend(&answers(), Target::Uefi, true).unwrap();
        assert!(x64.contains(r"%f\w11\amd64\*.inf") && !x64.contains("ARM64"));
        // Setup still sees no network to ask about, with or without the driver.
        for text in [&arm, &x64] {
            assert!(text.contains("<HideWirelessSetupInOOBE>true</HideWirelessSetupInOOBE>"));
            assert!(text.contains("<HideOnlineAccountScreens>true</HideOnlineAccountScreens>"));
        }
        // The first sign-in installs the guest agent from the disc before the last command powers off.
        let (agent, last) = (arm.find("sc create QEMU-GA").unwrap(), arm.find("shutdown /s").unwrap());
        assert!(oobe < agent && agent < last && arm.contains(GUEST_AGENT));
        // The end of setup goes to the VirtIO serial port too, before the machine powers off.
        let port = arm.find(r"\\.\Global\boxcraft.install").unwrap();
        assert!(agent < port && port < last);
        assert!(arm.contains("msiexec /a") && !arm.contains("msiexec /i"), "only extracted, never run");
        // `cmd /c "..."` drops its first and last quote, so a command whose own closing quote is missing
        // loses a path's: a copy to Program Files then fails on the space.
        for command in arm_agent_commands().iter().chain([&add_drivers(Media::Arm64)]) {
            assert!(command.starts_with(r#"cmd /c ""#) && command.ends_with('"'), "{command}");
            assert_eq!(command.matches('"').count() % 2, 0, "{command}");
        }
        let without = autounattend(&answers(), Target::Arm { tpm: true, secure_boot: false }, false).unwrap();
        assert!(!without.contains("pnputil") && !without.contains("NetKVM") && !without.contains("QEMU-GA"));
        assert!(!without.contains("boxcraft.install"));
        // The review names the disc and where it comes from only when it is used.
        let told = notice(Target::Arm { tpm: true, secure_boot: false }, Some(false));
        assert!(told.contains(crate::catalog::virtio_win().url) && told.contains("SHA-256 is checked"));
        // A package that carries the drivers says so and promises no download.
        let bundled = notice(Target::Arm { tpm: true, secure_boot: false }, Some(true));
        assert!(bundled.contains("Nothing is downloaded") && !bundled.contains(crate::catalog::virtio_win().url));
        assert!(!notice(Target::Arm { tpm: true, secure_boot: false }, None).contains("VirtIO"));
        // The command for an installed guest finds the disc the same way and installs on the devices.
        let typed = add_drivers(Media::Arm64);
        assert!(typed.contains(r"%f\w11\ARM64\*.inf /install") && !typed.contains("%%"));
    }

    #[test]
    fn a_pc_runs_the_agents_own_installer_and_reports_on_its_serial_port_alone() {
        for target in [Target::Bios, Target::Uefi] {
            let text = autounattend(&answers(), target, true).unwrap();
            assert!(parsed(&text).is("u:unattend"));
            let (agent, last) = (text.find("msiexec /i").unwrap(), text.find("shutdown /s").unwrap());
            assert!(text.find(r#"pass="oobeSystem""#).unwrap() < agent && agent < last, "{target:?}");
            assert!(!text.contains("msiexec /a") && !text.contains("sc create"), "{target:?}: extracted as on Arm");
            // One command waits for the installer, then reports and powers off: nothing else can power
            // the machine off under it. Its loop is closed first, or it would do all that per drive.
            let command = text.split("<CommandLine>").find(|command| command.contains("msiexec")).unwrap();
            let command = command.split("</CommandLine>").next().unwrap();
            let (loops, then) = command.split_once(" /norestart) &amp; ").unwrap();
            assert!(
                loops.starts_with(r#"cmd /c "(for %d in "#) && loops.contains(r#"start "" /wait msiexec /i"#),
                "{command}"
            );
            assert_eq!(then, format!(r#"echo {MARKER}&gt;COM1 &amp; shutdown /s /t 0""#));
            assert_eq!(text.matches("shutdown /s").count(), 1, "{target:?}");
            // A PC's Windows has COM1, so nothing waits for a port of the driver disc.
            assert!(text.contains(&format!("{MARKER}&gt;COM1")) && !text.contains("boxcraft.install"), "{target:?}");
            assert!(!autounattend(&answers(), target, false).unwrap().contains("msiexec"), "{target:?}");
            // The review says what a PC gets the disc for, and promises nothing about its screen or network.
            let told = notice(target, Some(true));
            assert!(told.contains("memory balloon") && told.contains("guest agent"), "{told}");
            assert!(!told.contains("network adapter") && !told.contains("800 × 600"), "{told}");
        }
        assert!(without_drivers(Media::X64).contains("has its network"));
        assert!(without_drivers(Media::Arm64).contains("no network"));
    }

    #[test]
    fn edition_key_and_licence_appear_only_as_supplied() {
        let key = "ABCDE-12345-FGHIJ-67890-KLMNO";
        let chosen =
            Answers { edition: Some("Windows 11 Pro"), product_key: Some(key), accept_license: true, ..answers() };
        let text = autounattend(&chosen, Target::Bios, false).unwrap();
        parsed(&text);
        assert!(text.contains("<Key>/IMAGE/NAME</Key><Value>Windows 11 Pro</Value>"));
        assert!(text.contains(&format!("<ProductKey><Key>{key}</Key>")));
        assert!(text.contains("<AcceptEula>true</AcceptEula>") && text.contains("<HideEULAPage>true</HideEULAPage>"));
        for edition in ["", " Pro", "Pro</Value>", "Pro\n"] {
            assert!(autounattend(&Answers { edition: Some(edition), ..answers() }, Target::Bios, false).is_err());
        }
        for key in ["", "ABCDE", "ABCDE-12345-FGHIJ-67890-KLMN<", "ABCDE-12345-FGHIJ-67890-KLMNOP"] {
            assert!(autounattend(&Answers { product_key: Some(key), ..answers() }, Target::Uefi, false).is_err());
        }
        for (user, host) in [
            ("administrator", "lab"),
            ("guest", "lab"),
            ("abcdefghijklmnopqrstu", "lab"),
            ("abcdefghijklmnopqrstuvwxyzabcdef", "lab"),
            ("tester", "sixteen-letters-x"),
            ("tester", "123"),
        ] {
            let account = Account { user, hostname: host, password: PASSWORD };
            assert!(autounattend(&Answers { account, ..answers() }, Target::Bios, false).is_err(), "{user}/{host}");
        }
        // A 20-character local account name is at Windows's limit and stays accepted.
        let max_user = Account { user: "abcdefghijklmnopqrst", ..answers().account };
        assert!(autounattend(&Answers { account: max_user, ..answers() }, Target::Bios, false).is_ok());
    }

    #[test]
    fn media_is_read_but_never_called_verified() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("installer.iso");
        // `platform` is the boot catalog's platform ID: 0 for BIOS, 0xef for UEFI.
        let image_for = |label: &[u8], bootable: bool, platform: u8| {
            let mut image = vec![0; 24 * 2048];
            image[16 * 2048..16 * 2048 + 7].copy_from_slice(b"\x01CD001\x01");
            image[16 * 2048 + 40..16 * 2048 + 40 + label.len()].copy_from_slice(label);
            image[17 * 2048..17 * 2048 + 30].copy_from_slice(b"\0CD001\x01EL TORITO SPECIFICATION");
            image[17 * 2048 + 71] = 19;
            let catalog = &mut image[19 * 2048..];
            catalog[0] = 1;
            catalog[1] = platform;
            // The validation entry's 16-bit words sum to zero.
            let sum = u16::from_le_bytes([1, platform]).wrapping_add(0xaa55);
            catalog[28..30].copy_from_slice(&sum.wrapping_neg().to_le_bytes());
            catalog[30..32].copy_from_slice(&[0x55, 0xaa]);
            catalog[32] = if bootable { 0x88 } else { 0 };
            catalog[38] = 4;
            catalog[40] = 20;
            std::fs::write(&path, image).unwrap();
        };
        let image = |label: &[u8], bootable: bool| image_for(label, bootable, 0);
        let confirmed = Answers { unverified_media: true, ..answers() };
        for (label, bootable) in [
            (&b"DEBIAN 13.8.0 AMD64 N"[..], true),
            (b"CCCOMA_A64FRE_EN-US_DV9", true),
            (b"CCCOMA_X64FRE_DE-DE_DV9", true),
            (b"CCCOMA_X64FRE_EN-US_DV9", false),
        ] {
            image(label, bootable);
            assert!(matches!(prepare(&path, &confirmed, Target::Bios, false), Err(e) if e.contains("stock 64-bit")));
        }
        image(b"CCCOMA_X64FRE_EN-US_DV9", true);
        // A recognizable label is evidence only. Without the user's confirmation nothing is staged.
        assert!(fits(&path));
        assert!(matches!(prepare(&path, &answers(), Target::Bios, false), Err(e) if e == UNVERIFIED));
        // This synthetic disc has a BIOS boot entry only, so the UEFI install refuses it.
        assert!(matches!(prepare(&path, &confirmed, Target::Uefi, false), Err(e) if e.contains("BIOS and UEFI")));
        // Arm64 media boots with UEFI only, and is never taken for x64 media or the other way round.
        image_for(b"CCCOMA_A64FRE_EN-US_DV9", true, 0xef);
        assert_eq!((media(&path), fits(&path)), (Some(Media::Arm64), false));
        // Only Microsoft's media that boots with UEFI waits for a key, whatever its language.
        assert!(waits_for_key(&path));
        for (label, platform) in [(&b"CCCOMA_X64FRE_DE-DE_DV9"[..], 0xef), (b"CCCOMA_X64FRE_EN-US_DV9", 0)] {
            image_for(label, true, platform);
            assert_eq!(waits_for_key(&path), platform == 0xef);
        }
        image_for(b"DEBIAN 13.8.0 AMD64 N", true, 0xef);
        assert!(!waits_for_key(&path));
        image_for(b"CCCOMA_A64FRE_EN-US_DV9", true, 0xef);
        assert!(
            matches!(prepare(&path, &confirmed, Target::Bios, false), Err(e) if e.contains("This is Arm64 Windows media"))
        );
        assert!(
            matches!(prepare(&path, &answers(), Target::Arm { tpm: true, secure_boot: false }, false), Err(e) if e == UNVERIFIED)
        );
        image_for(b"CCCOMA_X64FRE_EN-US_DV9", true, 0);
        assert!(
            matches!(prepare(&path, &confirmed, Target::Arm { tpm: true, secure_boot: false }, false), Err(e) if e.contains("This is x86-64 Windows media"))
        );
        std::fs::write(&path, b"abc").unwrap();
        assert_eq!(sha256(&path).unwrap(), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        assert!(super::super::recipe_for(&path).is_none());
    }
}
