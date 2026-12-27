//! Explicit one-session assignments and saved host USB resolution. Never bind a PCI device or change permissions.
use boxcraft_model::UsbDevice;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
#[derive(Debug, Clone, Eq, PartialEq, Serialize)]
pub struct Device {
    pub id: String,
    pub label: String,
    pub gpu: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bus: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub port: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vendor: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub product: Option<String>,
    pub blocked: Option<String>,
    /// What the owner still has to do by hand, in order. BoxCraft never runs these.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub steps: Vec<String>,
    /// Known risks of passing this adapter, such as a card that may not reset.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    /// The whole host preparation for a GPU, with what is already done. BoxCraft never runs it.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub guide: Vec<SetupStep>,
}

/// A host USB device currently attached to a running QEMU disk guest.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub struct AttachedUsb {
    /// QEMU qdev ID used with QMP `device_add` / `device_del` (for example `usb-046d-c52b`).
    pub id: String,
    /// Host device ID (`bus:addr:vendor:product`) as reported by [`devices`].
    pub device_id: String,
    pub vendor: String,
    pub product: String,
    pub bus: u16,
    pub addr: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub port: Option<String>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub label: String,
}

#[derive(Default, Debug, Clone)]
pub struct Passthrough {
    pub usb: Option<String>,
    pub gpu: Option<String>,
    /// Host USB device IDs already held by other running guests in the library: `(device_id, owner_name)`.
    pub held_usb: Vec<(String, String)>,
    /// Set when sibling USB ownership could not be determined, so saved USB rules are skipped safely.
    pub held_usb_error: Option<String>,
}

impl Passthrough {
    pub fn is_empty(&self) -> bool {
        self.usb.is_none() && self.gpu.is_none()
    }
    pub(crate) fn validate(&self, inventory: &[Device]) -> Result<(), String> {
        for (id, gpu) in [(&self.usb, false), (&self.gpu, true)] {
            let Some(id) = id else { continue };
            let d = inventory
                .iter()
                .find(|d| d.gpu == gpu && d.id == *id)
                .ok_or("Device unavailable. Refresh the hardware list.")?;
            if let Some(reason) = &d.blocked {
                return Err(reason.clone());
            }
        }
        Ok(())
    }
}

/// Parse `bus:addr:vendor:product` from a host USB [`Device::id`].
pub fn parse_usb_device_id(id: &str) -> Result<(u16, u16, String, String), String> {
    let parts: Vec<_> = id.split(':').collect();
    let [bus, addr, vendor, product] = parts[..] else { return Err("Invalid USB selection".into()) };
    let bus: u16 = bus.parse().map_err(|_| "Invalid USB bus number".to_owned())?;
    let addr: u16 = addr.parse().map_err(|_| "Invalid USB device address".to_owned())?;
    if ![vendor, product].iter().all(|s| s.len() == 4 && s.bytes().all(|c| c.is_ascii_hexdigit())) {
        return Err("Invalid USB vendor/product ID".into());
    }
    Ok((bus, addr, vendor.to_ascii_lowercase(), product.to_ascii_lowercase()))
}

fn device_matches_rule(device: &Device, rule: &UsbDevice) -> bool {
    if device.gpu {
        return false;
    }
    let matches_ids = device.vendor.as_deref().is_some_and(|v| v.eq_ignore_ascii_case(&rule.vendor))
        && device.product.as_deref().is_some_and(|p| p.eq_ignore_ascii_case(&rule.product));
    if !matches_ids {
        return false;
    }
    match (rule.bus, &rule.port) {
        (Some(bus), Some(port)) => device.bus == Some(bus) && device.port.as_deref() == Some(port.as_str()),
        _ => true,
    }
}

/// Match a user-supplied USB query (`bus:addr:vid:pid`, `vid:pid`, or `vid:pid@bus-port`) against host inventory,
/// preserving any protection or permission explanation.
pub fn match_host_usb<'a>(query: &str, inventory: &'a [Device]) -> Result<&'a Device, String> {
    match_host_usb_excluding(query, inventory, &[])
}

/// Match a user-supplied USB query while skipping devices already held by other guests for broad
/// (`vid:pid` / `vid:pid@bus-port`) queries. Exact four-component IDs (`bus:addr:vid:pid`) stay strict.
pub fn match_host_usb_excluding<'a>(
    query: &str,
    inventory: &'a [Device],
    held_by_others: &[(String, String)],
) -> Result<&'a Device, String> {
    let held_owner = |id: &str| held_by_others.iter().find(|(dev_id, _)| dev_id == id).map(|(_, owner)| owner.as_str());
    let trimmed = query.trim();
    if let Some(exact) = inventory.iter().find(|d| !d.gpu && d.id == trimmed) {
        if let Some(reason) = &exact.blocked {
            return Err(reason.clone());
        }
        if let Some(owner) = held_owner(&exact.id) {
            return Err(format!("USB device {} is already in use by {owner}.", exact.id));
        }
        return Ok(exact);
    }
    // A four-component inventory ID (`bus:addr:vid:pid`) names one specific host device: never broaden to another.
    if trimmed.split(':').count() == 4 {
        return Err(format!("USB device {trimmed} is unavailable. Refresh the hardware list."));
    }
    let parsed: UsbDevice = trimmed.parse()?;
    let matches: Vec<&Device> = inventory.iter().filter(|d| device_matches_rule(d, &parsed)).collect();
    if matches.is_empty() {
        return Err(format!("USB device {trimmed} is unavailable. Refresh the hardware list."));
    }
    if let Some(ready) = matches.iter().copied().find(|d| d.blocked.is_none() && held_owner(&d.id).is_none()) {
        return Ok(ready);
    }
    if let Some(held) = matches.iter().copied().find(|d| d.blocked.is_none())
        && let Some(owner) = held_owner(&held.id)
    {
        return Err(format!("USB device {} is already in use by {owner}.", held.id));
    }
    Err(matches[0].blocked.clone().unwrap_or_else(|| "Device unavailable. Refresh the hardware list.".into()))
}

/// Resolve saved USB device rules against current host inventory and sibling running guests.
/// Missing, blocked or already-held devices become warnings instead of refusing to start the guest.
pub fn resolve_saved_usb(
    saved: &[UsbDevice],
    inventory: &[Device],
    held_by_others: &[(String, String)],
    already_claimed: &[String],
) -> (Vec<AttachedUsb>, Vec<String>) {
    let mut attached = Vec::new();
    let mut warnings = Vec::new();
    let mut claimed: HashSet<String> = already_claimed.iter().cloned().collect();
    // Resolve port-pinned rules before broad vendor:product rules so a broad rule never steals a pinned unit.
    let mut ordered: Vec<&UsbDevice> = saved.iter().collect();
    ordered.sort_by_key(|r| r.bus.is_none() || r.port.is_none());
    for rule in ordered {
        let candidates: Vec<&Device> = inventory.iter().filter(|d| device_matches_rule(d, rule)).collect();
        if candidates.is_empty() {
            warnings.push(format!("USB device {} is not connected; started without it.", rule.display_name()));
            continue;
        }
        let held_owner =
            |id: &str| held_by_others.iter().find(|(dev_id, _)| dev_id == id).map(|(_, owner)| owner.as_str());
        let chosen = candidates
            .iter()
            .copied()
            .find(|d| d.blocked.is_none() && held_owner(&d.id).is_none() && !claimed.contains(&d.id))
            .or_else(|| candidates.iter().copied().find(|d| !claimed.contains(&d.id)))
            .unwrap_or(candidates[0]);
        if claimed.contains(&chosen.id) {
            warnings.push(format!(
                "USB device {} matched a device already attached to this guest; started without a duplicate.",
                rule.display_name()
            ));
            continue;
        }
        if let Some(owner) = held_owner(&chosen.id) {
            warnings
                .push(format!("USB device {} is already in use by {owner}; started without it.", rule.display_name()));
            continue;
        }
        if let Some(reason) = &chosen.blocked {
            warnings.push(format!("USB device {} was skipped: {reason}.", rule.display_name()));
            continue;
        }
        let Ok((bus, addr, vendor, product)) = parse_usb_device_id(&chosen.id) else {
            warnings.push(format!(
                "USB device {} has an unrecognized host address; started without it.",
                rule.display_name()
            ));
            continue;
        };
        claimed.insert(chosen.id.clone());
        let label = if rule.label.trim().is_empty() { chosen.label.clone() } else { rule.label.trim().to_owned() };
        attached.push(AttachedUsb {
            id: rule.qdev_id(),
            device_id: chosen.id.clone(),
            vendor,
            product,
            bus,
            addr,
            port: chosen.port.clone(),
            label,
        });
    }
    (attached, warnings)
}

#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
pub fn devices() -> Vec<Device> {
    Vec::new()
}

#[cfg(any(all(test, unix), all(target_os = "linux", target_arch = "x86_64")))]
pub(crate) fn usb_devices_at(
    root: &std::path::Path,
    sandboxed: bool,
    check_rw: impl Fn(&std::path::Path) -> Result<(), std::io::Error>,
) -> Vec<Device> {
    use std::fs;
    use std::path::Path;
    fn value(path: &Path, key: &str) -> String {
        fs::read_to_string(path.join(key)).unwrap_or_default().trim().to_owned()
    }
    let mut list = Vec::new();
    let usb = root.join("sys/bus/usb/devices");
    for item in fs::read_dir(usb).into_iter().flatten().flatten() {
        let path = item.path();
        let Ok(bus) = value(&path, "busnum").parse::<u16>() else { continue };
        let Ok(addr) = value(&path, "devnum").parse::<u16>() else { continue };
        let vid = value(&path, "idVendor").to_ascii_lowercase();
        let pid = value(&path, "idProduct").to_ascii_lowercase();
        if ![&vid, &pid].iter().all(|id| id.len() == 4 && id.bytes().all(|c| c.is_ascii_hexdigit()))
            || value(&path, "bDeviceClass") == "09"
        {
            continue;
        }
        let devpath = value(&path, "devpath");
        let port = (!devpath.is_empty()
            && devpath.len() <= UsbDevice::MAX_PORT_CHARS
            && devpath.split('.').all(|seg| !seg.is_empty() && seg.bytes().all(|b| b.is_ascii_digit())))
        .then_some(devpath);
        let interfaces: Vec<_> = fs::read_dir(&path)
            .into_iter()
            .flatten()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains(':'))
            .map(|e| value(&e.path(), "bInterfaceClass"))
            .collect();
        let expected = value(&path, "bNumInterfaces").parse::<usize>().ok();
        let dev_rel = format!("dev/bus/usb/{bus:03}/{addr:03}");
        let dev_node = root.join(&dev_rel);
        let blocked = if interfaces.is_empty()
            || Some(interfaces.len()) != expected
            || interfaces.iter().any(|c| c.len() != 2)
        {
            Some("Unable to verify USB interfaces".into())
        } else if interfaces.iter().any(|c| matches!(c.as_str(), "03" | "08" | "09")) {
            Some("Input, storage and hub interfaces are protected".into())
        } else if !dev_node.exists() {
            Some(if sandboxed {
                "The Flatpak sandbox hides USB devices (/dev/bus/usb). Use BoxCraft outside Flatpak for USB passthrough"
                    .into()
            } else {
                "USB node unavailable".into()
            })
        } else if let Err(err) = check_rw(&dev_node) {
            Some(if err.kind() == std::io::ErrorKind::PermissionDenied {
                format!(
                    "Permission denied on /{dev_rel}. Add a udev rule or grant this user read/write access to that USB device node"
                )
            } else {
                format!("Cannot open /{dev_rel}: {err}")
            })
        } else {
            None
        };
        list.push(Device {
            id: format!("{bus}:{addr}:{vid}:{pid}"),
            label: value(&path, "product"),
            gpu: false,
            bus: Some(bus),
            port,
            vendor: Some(vid),
            product: Some(pid),
            blocked,
            steps: Vec::new(),
            warnings: Vec::new(),
            guide: Vec::new(),
        });
    }
    list
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub fn devices() -> Vec<Device> {
    use std::path::Path;
    let mut list = usb_devices_at(Path::new("/"), boxcraft_model::tools::sandboxed(), |node| {
        std::fs::OpenOptions::new().read(true).write(true).open(node).map(|_| ())
    });
    for gpu in gpu_readiness_at(Path::new("/")).gpus {
        let mut label = gpu.name.clone().unwrap_or_else(|| format!("GPU {} {}", gpu.vendor, gpu.device));
        // The whole group leaves the host with the GPU, so name the other functions before the choice.
        for other in gpu.group.iter().filter(|m| gpu.blocked.is_none() && m.address != gpu.address) {
            label += &format!(" + {}", other.address);
        }
        list.push(Device {
            id: gpu.address,
            label,
            gpu: true,
            bus: None,
            port: None,
            vendor: None,
            product: None,
            blocked: gpu.blocked,
            steps: gpu.steps,
            warnings: gpu.warnings,
            guide: gpu.guide,
        });
    }
    list.sort_by(|a, b| a.id.cmp(&b.id));
    list
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct GroupMember {
    pub address: String,
    pub class: String,
    pub name: Option<String>,
    pub driver: Option<String>,
    pub boot_display: bool,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct Gpu {
    pub address: String,
    pub vendor: String,
    pub device: String,
    pub name: Option<String>,
    pub boot_display: bool,
    pub driver: Option<String>,
    pub iommu_group: Option<String>,
    /// Every device in the IOMMU group, this GPU included. Empty when the IOMMU is off.
    pub group: Vec<GroupMember>,
    /// None when the group can be passed to a guest as it is.
    pub blocked: Option<String>,
    /// Ordered instructions for the owner. BoxCraft never runs them.
    pub steps: Vec<String>,
    /// The PCI address of the card this SR-IOV virtual function belongs to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub virtual_function_of: Option<String>,
    /// How many SR-IOV virtual functions the card can be split into, when it says.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub virtual_functions: Option<u32>,
    /// The resets the kernel can apply to the card, such as "flr bus". Empty when it reports none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reset_methods: Option<String>,
    /// Known risks of passing this adapter.
    pub warnings: Vec<String>,
    /// The whole host preparation for this adapter on this computer, in order, with what is done.
    pub guide: Vec<SetupStep>,
}

/// One stage of preparing the host. BoxCraft never runs the commands: the owner pastes them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct SetupStep {
    pub title: String,
    /// What BoxCraft read says this stage is already in place.
    pub done: bool,
    pub detail: String,
    /// Shell lines to run in order, each needing administrator rights where it says sudo.
    pub commands: Vec<String>,
}

/// What the host's own files say about how it boots and what it lets this user lock.
#[derive(Debug, Clone, Default, Serialize)]
pub struct HostSetup {
    /// "intel", "amd" or None when /proc/cpuinfo does not say.
    pub cpu_vendor: Option<&'static str>,
    /// The ID from os-release, such as fedora.
    pub distribution: Option<String>,
    /// "debian", "fedora", "arch", "suse" or "other", from os-release ID and ID_LIKE.
    pub family: &'static str,
    /// "kernelstub", "grubby", "systemd-boot", "grub" or "unknown", from the tools and files present.
    pub bootloader: &'static str,
    /// "update-initramfs", "dracut", "mkinitcpio" or "unknown".
    pub initramfs: &'static str,
    /// The soft limit on locked memory for BoxCraft and the QEMU it starts. None is unlimited or unread.
    pub locked_memory_bytes: Option<u64>,
    /// Whether /proc/self/limits could be read at all.
    pub locked_memory_read: bool,
    /// Running as root or with CAP_IPC_LOCK, which the limit does not bind.
    pub locked_memory_exempt: bool,
    pub memory_mib: Option<u64>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct GpuReadiness {
    /// False on hosts where BoxCraft has no GPU passthrough path. Nothing else is reported then.
    pub supported: bool,
    pub iommu_enabled: bool,
    /// IOMMU switches found on the kernel command line. Recent kernels enable the IOMMU without one.
    pub iommu_parameters: Vec<String>,
    /// "loaded", "available" (installed, not loaded) or "missing".
    pub vfio_pci: &'static str,
    pub host: HostSetup,
    pub gpus: Vec<Gpu>,
    /// Said with every report until the steps have been followed on physical hardware.
    pub note: &'static str,
    /// Hyper-V GPU partitioning, reported on a Windows host only.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub partitioning: Option<crate::gpu_partition::GpuPartitioning>,
}

/// One host PCI function as reported by Linux, without a passthrough verdict.
#[derive(Debug, Clone, Serialize)]
pub struct PciFunction {
    pub address: String,
    pub class: String,
    pub vendor: String,
    pub device: String,
    pub name: Option<String>,
    pub driver: Option<String>,
    pub iommu_group: Option<String>,
}

/// Inspect Linux PCI devices without opening a guest, binding drivers or changing privileges.
pub fn pci_devices() -> std::io::Result<Vec<PciFunction>> {
    #[cfg(target_os = "linux")]
    return pci_devices_at(std::path::Path::new("/"));
    #[cfg(not(target_os = "linux"))]
    Err(std::io::Error::new(std::io::ErrorKind::Unsupported, "PCI device inventory requires a Linux host"))
}

#[cfg(target_os = "linux")]
fn pci_devices_at(root: &std::path::Path) -> std::io::Result<Vec<PciFunction>> {
    let names = pci_ids(root);
    let mut devices = Vec::new();
    let entries = std::fs::read_dir(root.join("sys/bus/pci/devices"))
        .map_err(|error| std::io::Error::new(error.kind(), format!("Cannot read the Linux PCI inventory: {error}")))?;
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        let class = read(&path, "class");
        let vendor = read(&path, "vendor");
        let device = read(&path, "device");
        // A function removed while scanning may no longer have any readable attributes.
        if class.is_empty() && vendor.is_empty() && device.is_empty() {
            continue;
        }
        devices.push(PciFunction {
            address: entry.file_name().to_string_lossy().into_owned(),
            name: pci_name(&names, &vendor, &device),
            driver: link(&path, "driver"),
            iommu_group: link(&path, "iommu_group"),
            class,
            vendor,
            device,
        });
    }
    devices.sort_by(|a, b| a.address.cmp(&b.address));
    Ok(devices)
}

/// Every passthrough report says this until the steps have been followed on a real card.
pub const NOT_CHECKED_ON_HARDWARE: &str = "GPU passthrough and these steps have not yet been checked on physical hardware. They come from published kernel, QEMU and distribution documentation.";

/// Read-only report of what GPU passthrough still needs on this host.
pub fn gpu_readiness() -> GpuReadiness {
    if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
        gpu_readiness_at(std::path::Path::new("/"))
    } else if cfg!(target_os = "windows") {
        GpuReadiness { partitioning: Some(crate::gpu_partition::host_report()), ..Default::default() }
    } else {
        GpuReadiness::default()
    }
}

/// The functions QEMU must receive for one GPU, or why the group is refused.
#[cfg(qemu_host)]
pub(crate) fn gpu_functions(root: &std::path::Path, address: &str) -> Result<Vec<String>, String> {
    let gpu = gpu_readiness_at(root)
        .gpus
        .into_iter()
        .find(|g| g.address == address)
        .ok_or("Device unavailable. Refresh the hardware list.")?;
    match gpu.blocked {
        Some(reason) => Err(reason),
        None => Ok(gpu.group.into_iter().map(|m| m.address).collect()),
    }
}

/// QEMU pins every page of a guest that has a PCI device, so the locked-memory limit must hold the
/// guest's memory and some room for the device's own mappings. Refused before launch with the fix.
#[cfg(qemu_host)]
pub(crate) fn locked_memory_fits(root: &std::path::Path, memory_mib: u32) -> Result<(), String> {
    let host = host_setup(root);
    let needed = (u64::from(memory_mib) + LOCKED_MEMORY_HEADROOM_MIB) << 20;
    match host.locked_memory_bytes {
        Some(limit) if !host.locked_memory_exempt && limit < needed => Err(format!(
            "A guest with a GPU needs {} MiB of locked memory (its {memory_mib} MiB and {LOCKED_MEMORY_HEADROOM_MIB} MiB for the device) and the limit for BoxCraft is {} MiB. Raise it with the locked-memory step in gpu-readiness or USB & GPU, then log out and in again.",
            needed >> 20,
            limit >> 20
        )),
        _ => Ok(()),
    }
}

/// Room beyond the guest's memory for the device's own pinned mappings, as libvirt allows.
const LOCKED_MEMORY_HEADROOM_MIB: u64 = 1024;

pub(crate) fn read(path: &std::path::Path, key: &str) -> String {
    std::fs::read_to_string(path.join(key)).unwrap_or_default().trim().to_owned()
}

pub(crate) fn link(path: &std::path::Path, key: &str) -> Option<String> {
    Some(std::fs::read_link(path.join(key)).ok()?.file_name()?.to_string_lossy().into_owned())
}

/// The system's PCI ID list, when one is installed.
pub(crate) fn pci_ids(root: &std::path::Path) -> String {
    ["usr/share/hwdata/pci.ids", "usr/share/misc/pci.ids"]
        .iter()
        .find_map(|p| std::fs::read_to_string(root.join(p)).ok())
        .unwrap_or_default()
}

/// "Maker Model" for a vendor and device ID such as 0x10de, from the PCI ID list.
pub(crate) fn pci_name(names: &str, vendor: &str, device: &str) -> Option<String> {
    let hex = |id: &str| id.trim_start_matches("0x").to_owned();
    let (vendor, device) = (hex(vendor), hex(device));
    if vendor.len() != 4 || device.len() != 4 {
        return None;
    }
    let mut lines = names.lines().skip_while(|l| !l.starts_with(&vendor));
    let maker = lines.next()?.get(4..)?.trim();
    let model = lines
        .take_while(|l| l.starts_with(['\t', '#']))
        .find_map(|l| l.strip_prefix('\t')?.strip_prefix(device.as_str()))?;
    Some(format!("{maker} {}", model.trim()))
}

/// The effective user, its groups and capabilities, from /proc/self/status.
#[derive(Debug, Clone, Default)]
pub(crate) struct Identity {
    pub uid: u32,
    pub gid: u32,
    pub groups: Vec<u32>,
    pub capabilities: u64,
}

pub(crate) fn identity(root: &std::path::Path) -> Option<Identity> {
    let status = std::fs::read_to_string(root.join("proc/self/status")).ok()?;
    let field = |key: &str| status.lines().find_map(|l| l.strip_prefix(key)).map(str::split_whitespace);
    let effective = |key: &str| field(key)?.nth(1)?.parse::<u32>().ok();
    Some(Identity {
        uid: effective("Uid:")?,
        gid: effective("Gid:")?,
        groups: field("Groups:").map(|ids| ids.filter_map(|id| id.parse().ok()).collect()).unwrap_or_default(),
        capabilities: field("CapEff:").and_then(|mut v| u64::from_str_radix(v.next()?, 16).ok()).unwrap_or(0),
    })
}

/// Whether the owner, group and mode let this user read and write `path`. An access control list is not
/// read, so a node opened to the user only by one is reported as not writable.
pub(crate) fn mode_allows(path: &std::path::Path, id: &Identity) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let Ok(md) = std::fs::metadata(path) else { return false };
        let mode = md.mode();
        if id.uid == 0 {
            true
        } else if md.uid() == id.uid {
            mode & 0o600 == 0o600
        } else if md.gid() == id.gid || id.groups.contains(&md.gid()) {
            mode & 0o060 == 0o060
        } else {
            mode & 0o006 == 0o006
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (path, id);
        false
    }
}

/// The numeric ID of a group named in /etc/group.
fn group_id(root: &std::path::Path, name: &str) -> Option<u32> {
    std::fs::read_to_string(root.join("etc/group"))
        .ok()?
        .lines()
        .find_map(|l| l.strip_prefix(name)?.strip_prefix(':')?.split(':').nth(1)?.parse().ok())
}

/// Whether any of the usual folders holds `program`.
fn has_program(root: &std::path::Path, program: &str) -> bool {
    ["usr/bin", "usr/sbin", "bin", "sbin"].iter().any(|dir| root.join(dir).join(program).exists())
}

/// The distribution family from os-release: debian, fedora, arch, suse or other, and its ID.
pub(crate) fn distribution(root: &std::path::Path) -> (&'static str, Option<String>) {
    let text = ["etc/os-release", "usr/lib/os-release"]
        .iter()
        .find_map(|p| std::fs::read_to_string(root.join(p)).ok())
        .unwrap_or_default();
    let field = |key: &str| {
        text.lines()
            .find_map(|l| l.strip_prefix(key)?.strip_prefix('='))
            .map(|v| v.trim().trim_matches(['"', '\'']).to_ascii_lowercase())
    };
    let id = field("ID");
    let words = format!("{} {}", id.as_deref().unwrap_or(""), field("ID_LIKE").unwrap_or_default());
    let words: Vec<_> = words.split_whitespace().collect();
    let family = if words.iter().any(|w| matches!(*w, "debian" | "ubuntu")) {
        "debian"
    } else if words.iter().any(|w| matches!(*w, "fedora" | "rhel" | "centos")) {
        "fedora"
    } else if words.iter().any(|w| matches!(*w, "arch" | "archlinux")) {
        "arch"
    } else if words.iter().any(|w| w.contains("suse")) {
        "suse"
    } else {
        "other"
    };
    (family, id.filter(|id| !id.is_empty()))
}

/// How this host boots and what it lets this user lock, read from files only.
fn host_setup(root: &std::path::Path) -> HostSetup {
    use std::fs;
    let cpuinfo = fs::read_to_string(root.join("proc/cpuinfo")).unwrap_or_default();
    let cpu_vendor = cpuinfo.lines().find_map(|l| {
        let (key, value) = l.split_once(':')?;
        (key.trim() == "vendor_id").then(|| match value.trim() {
            "GenuineIntel" => Some("intel"),
            "AuthenticAMD" | "HygonGenuine" => Some("amd"),
            _ => None,
        })?
    });
    let (family, distribution) = distribution(root);
    let loader_entries = ["boot/loader/entries", "efi/loader/entries", "boot/efi/loader/entries"];
    let bootloader = if has_program(root, "kernelstub") {
        "kernelstub"
    } else if has_program(root, "grubby") {
        "grubby"
    } else if root.join("etc/kernel/cmdline").exists() || loader_entries.iter().any(|d| root.join(d).is_dir()) {
        "systemd-boot"
    } else if root.join("etc/default/grub").exists() {
        "grub"
    } else {
        "unknown"
    };
    let initramfs = if has_program(root, "update-initramfs") {
        "update-initramfs"
    } else if has_program(root, "dracut") {
        "dracut"
    } else if has_program(root, "mkinitcpio") {
        "mkinitcpio"
    } else {
        "unknown"
    };
    // "Max locked memory  8388608  8388608  bytes": the soft limit is the one QEMU inherits and meets.
    let limits = fs::read_to_string(root.join("proc/self/limits")).unwrap_or_default();
    let soft = limits.lines().find_map(|l| l.strip_prefix("Max locked memory")?.split_whitespace().next());
    let locked_memory_bytes = match soft {
        Some("unlimited") | None => None,
        Some(bytes) => bytes.parse().ok(),
    };
    // Root, or CAP_IPC_LOCK (bit 14), may lock past the limit.
    let locked_memory_exempt = identity(root).is_some_and(|id| id.uid == 0 || id.capabilities & (1 << 14) != 0);
    let memory_mib = fs::read_to_string(root.join("proc/meminfo"))
        .ok()
        .and_then(|t| {
            t.lines().find_map(|l| l.strip_prefix("MemTotal:")?.trim().strip_suffix("kB")?.trim().parse::<u64>().ok())
        })
        .map(|kib| kib / 1024);
    HostSetup {
        cpu_vendor,
        distribution,
        family,
        bootloader,
        initramfs,
        locked_memory_bytes,
        locked_memory_read: soft.is_some(),
        locked_memory_exempt,
        memory_mib,
    }
}

/// `root` stands in for `/` so tests can supply a synthetic sysfs tree. Only reads.
fn gpu_readiness_at(root: &std::path::Path) -> GpuReadiness {
    use std::fs;
    use std::path::Path;
    const VFIO: &str = "vfio-pci";
    let value = read;
    let names = pci_ids(root);
    let name = |vendor: &str, device: &str| pci_name(&names, vendor, device);
    let pci = root.join("sys/bus/pci/devices");
    let member = |address: String| {
        let path = pci.join(&address);
        let class = value(&path, "class");
        let boot_vga = value(&path, "boot_vga");
        // Only VGA-class devices carry boot_vga. One without a readable answer stays protected, except an
        // SR-IOV virtual function, which never drives the host's screen.
        let virtual_function = path.join("physfn").exists();
        let boot_display = !virtual_function
            && (boot_vga == "1"
                || value(&path, "boot_display") == "1"
                || (class.starts_with("0x0300") && boot_vga != "0"));
        GroupMember {
            name: name(&value(&path, "vendor"), &value(&path, "device")),
            driver: link(&path, "driver"),
            address,
            class,
            boot_display,
        }
    };
    let entries = |dir: &Path| {
        let mut list: Vec<_> = fs::read_dir(dir)
            .into_iter()
            .flatten()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        list.sort();
        list
    };
    let iommu_enabled = !entries(&root.join("sys/kernel/iommu_groups")).is_empty();
    // A Flatpak sandbox shows the PCI devices but neither their IOMMU groups nor /dev/vfio.
    let sandboxed = root.join(".flatpak-info").exists();
    let iommu_parameters = fs::read_to_string(root.join("proc/cmdline"))
        .unwrap_or_default()
        .split_whitespace()
        .filter(|p| ["intel_iommu=", "amd_iommu=", "iommu="].iter().any(|key| p.starts_with(key)))
        .map(str::to_owned)
        .collect();
    let release = value(&root.join("proc/sys/kernel"), "osrelease");
    let vfio_pci = if root.join("sys/bus/pci/drivers").join(VFIO).exists() {
        "loaded"
    } else if entries(&root.join("lib/modules").join(release).join("kernel/drivers/vfio/pci"))
        .iter()
        .any(|f| f.starts_with("vfio-pci.ko"))
    {
        "available"
    } else {
        "missing"
    };
    let host = host_setup(root);
    let who = identity(root);
    // Every PCI function's vendor:device pair, to tell when binding by ID would also take another card.
    let all_ids: Vec<(String, String, Option<String>)> = entries(&pci)
        .into_iter()
        .map(|a| {
            let path = pci.join(&a);
            let id = format!(
                "{}:{}",
                value(&path, "vendor").trim_start_matches("0x"),
                value(&path, "device").trim_start_matches("0x")
            );
            let driver = link(&path, "driver");
            (a, id, driver)
        })
        .collect();
    let slot = |address: &str| address.rsplit_once('.').map(|(slot, _)| slot.to_owned());
    let mut gpus = Vec::new();
    for address in entries(&pci) {
        let path = pci.join(&address);
        if !value(&path, "class").starts_with("0x03") {
            continue;
        }
        let iommu_group = link(&path, "iommu_group");
        let group: Vec<_> = entries(&path.join("iommu_group/devices")).into_iter().map(member).collect();
        let this = member(address.clone());
        let foreign: Vec<_> = group.iter().filter(|m| slot(&m.address) != slot(&address)).collect();
        let unbound: Vec<_> = group.iter().filter(|m| m.driver.as_deref() != Some(VFIO)).collect();
        let mut steps = Vec::new();
        let blocked = if sandboxed {
            steps.push(
                "GPU passthrough cannot work from the Flatpak: its sandbox hides the host's IOMMU groups and \
                 /dev/vfio, so BoxCraft cannot check or pass a card. Use BoxCraft outside Flatpak for it."
                    .to_owned(),
            );
            Some("Not available in the Flatpak sandbox".to_owned())
        } else if this.boot_display || group.iter().any(|m| m.boot_display) {
            steps.push(
                "The host shows its own screen on this adapter, or that could not be ruled out. Use a second GPU \
                 for guests. BoxCraft will not take the host display."
                    .to_owned(),
            );
            Some("Boot display, or not verified as spare".to_owned())
        } else if !iommu_enabled || !group.iter().any(|m| m.address == address) {
            steps.push(
                "Enable VT-d (Intel) or the AMD IOMMU in firmware setup. Remove intel_iommu=off, amd_iommu=off and \
                 iommu=off from the kernel command line, on Intel add intel_iommu=on if the kernel does not enable \
                 it by default, then reboot."
                    .to_owned(),
            );
            steps.push("Run this report again after the reboot to see the IOMMU group.".to_owned());
            Some("The IOMMU is off or gives this device no group".to_owned())
        } else if !foreign.is_empty() {
            let list: Vec<_> =
                foreign.iter().map(|m| format!("{} ({})", m.address, m.name.as_deref().unwrap_or(&m.class))).collect();
            steps.push(format!(
                "IOMMU group {} also holds {}. Move the card to a slot with its own group or use another GPU. \
                 BoxCraft does not split a group.",
                iommu_group.as_deref().unwrap_or("?"),
                list.join(", ")
            ));
            Some("Shares its IOMMU group with other devices".to_owned())
        } else if !unbound.is_empty() {
            match vfio_pci {
                "loaded" => {}
                "available" => steps.push("Load the driver: sudo modprobe vfio-pci".to_owned()),
                _ => steps.push("Install a kernel that provides the vfio-pci driver (CONFIG_VFIO_PCI).".to_owned()),
            }
            for m in &unbound {
                let (a, sys) = (&m.address, format!("/sys/bus/pci/devices/{}", m.address));
                let (using, unbind) = match &m.driver {
                    Some(d) => (
                        format!("Stop everything that uses {a} (host driver {d}), then give"),
                        format!(" && echo {a} | sudo tee {sys}/driver/unbind"),
                    ),
                    None => (format!("Give {a}"), String::new()),
                };
                steps.push(format!(
                    "{using} it to vfio-pci: sudo driverctl set-override {a} vfio-pci (kept across reboots). \
                     Without driverctl, until the next reboot: echo vfio-pci | sudo tee {sys}/driver_override{unbind} \
                     && echo {a} | sudo tee /sys/bus/pci/drivers_probe"
                ));
            }
            let list: Vec<_> = unbound
                .iter()
                .map(|m| format!("{} ({})", m.address, m.driver.as_deref().unwrap_or("no driver")))
                .collect();
            Some(format!("Not bound to vfio-pci: {}", list.join(", ")))
        } else if !iommu_group.as_ref().is_some_and(|g| root.join("dev/vfio").join(g).exists()) {
            steps.push(format!(
                "/dev/vfio/{} is missing although every function is on vfio-pci. Check that the vfio modules are \
                 loaded and read the kernel log.",
                iommu_group.as_deref().unwrap_or("?")
            ));
            Some("Missing VFIO device".to_owned())
        } else {
            None
        };
        let shared = !foreign.is_empty();
        let virtual_function_of = link(&path, "physfn");
        let virtual_functions = value(&path, "sriov_totalvfs").parse::<u32>().ok().filter(|n| *n > 0);
        let reset_methods = path.join("reset_method").exists().then(|| value(&path, "reset_method"));
        let vendor = value(&path, "vendor");
        let mut gpu = Gpu {
            device: value(&path, "device"),
            name: this.name,
            boot_display: this.boot_display,
            driver: this.driver,
            address,
            iommu_group,
            group,
            blocked,
            steps,
            virtual_function_of,
            virtual_functions,
            reset_methods,
            vendor,
            warnings: Vec::new(),
            guide: Vec::new(),
        };
        gpu.warnings = warnings(&gpu, &value(&path, "class"));
        if !sandboxed && !gpu.boot_display && !shared {
            // The card's functions: its IOMMU group, or with the IOMMU off the functions of its slot.
            let card: Vec<&(String, String, Option<String>)> = all_ids
                .iter()
                .filter(|(a, ..)| match gpu.group.is_empty() {
                    true => slot(a) == slot(&gpu.address),
                    false => gpu.group.iter().any(|m| m.address == *a),
                })
                .collect();
            // Binding by ID at boot would also take any other function with the same IDs.
            let others: Vec<&str> = all_ids
                .iter()
                .filter(|f| !card.contains(f) && card.iter().any(|c| c.1 == f.1))
                .map(|(a, ..)| a.as_str())
                .collect();
            gpu.guide = guide(root, &gpu, &host, who.as_ref(), iommu_enabled, &card, &others);
        }
        gpus.push(gpu);
    }
    GpuReadiness {
        supported: true,
        iommu_enabled,
        iommu_parameters,
        vfio_pci,
        host,
        gpus,
        note: NOT_CHECKED_ON_HARDWARE,
        partitioning: None,
    }
}

/// Risks the owner should weigh before passing this adapter.
fn warnings(gpu: &Gpu, class: &str) -> Vec<String> {
    let mut list = Vec::new();
    if gpu.boot_display {
        list.push(
            "This adapter shows the host's own screen, or BoxCraft cannot rule that out, so it is never passed to a \
             guest. Passing it would need the host desktop, and BoxCraft with it, to stop."
                .to_owned(),
        );
    }
    if let Some(parent) = &gpu.virtual_function_of {
        list.push(format!(
            "An SR-IOV virtual function of {parent}. The host keeps using {parent} while a guest has this function."
        ));
    }
    if let Some(count) = gpu.virtual_functions {
        list.push(format!(
            "This card can be split into up to {count} SR-IOV virtual functions, so a guest can have one while the \
             host keeps the card. Create them with: echo {count} | sudo tee /sys/bus/pci/devices/{}/sriov_numvfs \
             Each then appears here as its own adapter. Whether the driver offers this depends on the card and the \
             kernel: on Intel, the xe driver from Panther Lake onwards.",
            gpu.address
        ));
    }
    match gpu.vendor.as_str() {
        "0x1002" => list.push(format!(
            "AMD cards differ by generation in whether they reset when a guest stops (the AMD reset bug). Some need \
             the separate vendor-reset kernel module, and some can hang the host when a guest starts a second time. \
             BoxCraft does not promise the card returns to the host. Resets the kernel offers for it: {}.",
            match gpu.reset_methods.as_deref() {
                Some("") => "none",
                Some(methods) => methods,
                None => "not reported",
            }
        )),
        "0x10de" => list.push(
            "NVIDIA's GeForce driver accepts a virtual machine from release 465 on. An older driver in the guest \
             stops with error 43."
                .to_owned(),
        ),
        _ => {}
    }
    if class.starts_with("0x0302") {
        list.push(
            "A 3D controller usually has no display outputs of its own, as in many laptops. The guest can use the \
             card, but its picture needs a monitor on another adapter or streaming from inside the guest."
                .to_owned(),
        );
    }
    list
}

/// The commands that prepare this host for one adapter, in order. Nothing here runs them.
fn guide(
    root: &std::path::Path,
    gpu: &Gpu,
    host: &HostSetup,
    who: Option<&Identity>,
    iommu_enabled: bool,
    card: &[&(String, String, Option<String>)],
    others_with_same_ids: &[&str],
) -> Vec<SetupStep> {
    let mut steps = Vec::new();
    // 1. The IOMMU, through firmware and the kernel command line.
    let parameters = match host.cpu_vendor {
        Some("amd") => "iommu=pt",
        _ => "intel_iommu=on iommu=pt",
    };
    let (commands, how) = match host.bootloader {
        "kernelstub" => {
            (vec![format!("sudo kernelstub --add-options \"{parameters}\"")], "kernelstub keeps the boot entries")
        }
        "grubby" => {
            (vec![format!("sudo grubby --update-kernel=ALL --args=\"{parameters}\"")], "grubby edits every boot entry")
        }
        "systemd-boot" => (
            Vec::new(),
            "systemd-boot: add them to the options line of each file in /boot/loader/entries, or to /etc/kernel/cmdline when this system builds unified kernel images, and rebuild those with the initramfs command of the next step",
        ),
        "grub" => {
            let update = match host.family {
                "debian" => "sudo update-grub",
                "fedora" | "suse" => "sudo grub2-mkconfig -o /boot/grub2/grub.cfg",
                _ => "sudo grub-mkconfig -o /boot/grub/grub.cfg",
            };
            (
                vec![
                    format!("sudo sed -i 's/^GRUB_CMDLINE_LINUX_DEFAULT=\"/&{parameters} /' /etc/default/grub"),
                    update.to_owned(),
                ],
                "GRUB reads them from /etc/default/grub",
            )
        }
        _ => (
            Vec::new(),
            "BoxCraft did not recognise this system's boot loader: add them where it keeps the kernel command line",
        ),
    };
    let vendor_note = match host.cpu_vendor {
        Some("amd") => {
            "AMD processors have the IOMMU on by default once it is enabled in firmware setup (often called IOMMU or AMD-Vi)."
        }
        Some("intel") => "Intel processors need VT-d enabled in firmware setup and intel_iommu=on.",
        _ => "On Intel enable VT-d in firmware setup and keep intel_iommu=on; on AMD enable the IOMMU and drop it.",
    };
    steps.push(SetupStep {
        title: "Turn on the IOMMU".to_owned(),
        done: iommu_enabled && !gpu.group.is_empty(),
        detail: format!(
            "{vendor_note} Add the kernel parameters {parameters} ({how}), then restart. iommu=pt leaves the host's own devices untranslated."
        ),
        commands,
    });
    // 2. vfio-pci takes the card at boot, before its host driver.
    let mut ids: Vec<&str> = card.iter().map(|(_, id, _)| id.as_str()).collect();
    ids.sort();
    ids.dedup();
    let mut drivers: Vec<&str> =
        card.iter().filter_map(|(.., driver)| driver.as_deref()).filter(|d| *d != "vfio-pci").collect();
    drivers.sort();
    drivers.dedup();
    let bound = !gpu.group.is_empty() && gpu.group.iter().all(|m| m.driver.as_deref() == Some("vfio-pci"));
    let (commands, detail) = if !others_with_same_ids.is_empty() {
        let commands =
            card.iter().map(|(a, ..)| format!("sudo driverctl set-override {a} vfio-pci")).collect::<Vec<_>>();
        (
            commands,
            format!(
                "{} has the same vendor and device ID, so binding by ID at boot would take it too. driverctl binds \
                 this card by its address instead and keeps that across restarts. Stop everything that uses the card first.",
                others_with_same_ids.join(", ")
            ),
        )
    } else {
        let mut lines = vec![format!("options vfio-pci ids={}", ids.join(","))];
        lines.extend(drivers.iter().map(|d| format!("softdep {d} pre: vfio-pci")));
        let quoted: Vec<_> = lines.iter().map(|l| format!("'{l}'")).collect();
        let mut commands =
            vec![format!("printf '%s\\n' {} | sudo tee /etc/modprobe.d/boxcraft-vfio.conf", quoted.join(" "))];
        let rebuild = match host.initramfs {
            "update-initramfs" => Some((
                "printf '%s\\n' vfio vfio_iommu_type1 vfio_pci | sudo tee -a /etc/initramfs-tools/modules",
                "sudo update-initramfs -u -k all",
            )),
            "dracut" => Some((
                "echo 'force_drivers+=\" vfio vfio_iommu_type1 vfio_pci \"' | sudo tee /etc/dracut.conf.d/boxcraft-vfio.conf",
                "sudo dracut -f --regenerate-all",
            )),
            "mkinitcpio" => Some((
                "echo 'MODULES+=(vfio_pci vfio vfio_iommu_type1)' | sudo tee /etc/mkinitcpio.conf.d/boxcraft-vfio.conf",
                "sudo mkinitcpio -P",
            )),
            _ => None,
        };
        let mut detail = format!(
            "The card's functions ({}) go to vfio-pci at boot, before {}. ",
            ids.join(", "),
            if drivers.is_empty() { "any host driver".to_owned() } else { drivers.join(", ") }
        );
        match rebuild {
            Some((modules, command)) => {
                commands.push(modules.to_owned());
                commands.push(command.to_owned());
                detail.push_str("The initramfs is rebuilt so this happens early. Restart afterwards.");
                if host.initramfs == "mkinitcpio" {
                    detail.push_str(
                        " mkinitcpio reads /etc/mkinitcpio.conf.d from version 38; on an older one add the modules to MODULES in /etc/mkinitcpio.conf.",
                    );
                }
            }
            None => detail.push_str(
                "BoxCraft did not find update-initramfs, dracut or mkinitcpio: add vfio_pci to this system's initramfs with its own tool, then restart.",
            ),
        }
        (commands, detail)
    };
    steps.push(SetupStep { title: "Give the card to vfio-pci at boot".to_owned(), done: bound, detail, commands });
    // 3. The kvm group, which the device node and the memory limit below are given to.
    let kvm = group_id(root, "kvm");
    let member = who.zip(kvm).is_some_and(|(id, kvm)| id.gid == kvm || id.groups.contains(&kvm));
    let mut commands = Vec::new();
    if kvm.is_none() {
        commands.push("sudo groupadd --system kvm".to_owned());
    }
    commands.push("sudo usermod -aG kvm \"$USER\"".to_owned());
    steps.push(SetupStep {
        title: "Join the kvm group".to_owned(),
        done: member,
        detail: "The next two steps give the card's device node and a larger locked-memory limit to the kvm group. Log out and in afterwards for the membership to apply.".to_owned(),
        commands,
    });
    // 4. The group's device node, for this user. Its number is known once the IOMMU is on.
    let (title, done, detail, commands) = match &gpu.iommu_group {
        Some(group) => (
            format!("Let your user open /dev/vfio/{group}"),
            who.is_some_and(|id| mode_allows(&root.join("dev/vfio").join(group), id)),
            format!(
                "QEMU runs as you and opens /dev/vfio/{group}. A udev rule gives it to the kvm group. BoxCraft reads the node's owner, group and mode, not an access control list."
            ),
            vec![
                format!(
                    "echo 'SUBSYSTEM==\"vfio\", KERNEL==\"{group}\", GROUP=\"kvm\", MODE=\"0660\"' | sudo tee /etc/udev/rules.d/72-boxcraft-vfio.rules"
                ),
                "sudo udevadm control --reload && sudo udevadm trigger --subsystem-match=vfio".to_owned(),
            ],
        ),
        None => (
            "Let your user open the card's /dev/vfio node".to_owned(),
            false,
            "The node is numbered after the card's IOMMU group, which appears once the IOMMU is on. Choose Check again after the restart for its udev rule.".to_owned(),
            Vec::new(),
        ),
    };
    steps.push(SetupStep { title, done, detail, commands });
    // 5. Locked memory: QEMU pins every page of a guest that has a PCI device.
    let limit_mib = host.locked_memory_bytes.map(|b| b >> 20);
    let enough = host.locked_memory_exempt
        || match (limit_mib, host.memory_mib) {
            (None, _) => host.locked_memory_read,
            (Some(limit), Some(total)) => limit >= total,
            (Some(_), None) => false,
        };
    let kib = host.memory_mib.map_or("unlimited".to_owned(), |mib| ((mib + 1) * 1024).to_string());
    steps.push(SetupStep {
        title: "Raise the locked-memory limit".to_owned(),
        done: enough,
        detail: format!(
            "QEMU pins all of a guest's memory while it has a GPU, so the limit must hold the guest's memory and {LOCKED_MEMORY_HEADROOM_MIB} MiB more. It is {} now, and BoxCraft refuses a start that would not fit. This allows the kvm group to lock as much as the computer has. Log out and in afterwards. If the limit has not changed, the session takes it from systemd: set DefaultLimitMEMLOCK there as well.",
            match limit_mib {
                None if host.locked_memory_read => "unlimited".to_owned(),
                None => "unknown, because /proc/self/limits could not be read".to_owned(),
                Some(mib) => format!("{mib} MiB"),
            }
        ),
        commands: vec![format!(
            "printf '%s\\n' '@kvm soft memlock {kib}' '@kvm hard memlock {kib}' | sudo tee /etc/security/limits.d/boxcraft-vfio.conf"
        )],
    });
    steps
}

#[test]
fn unknown_or_protected_devices_are_refused() {
    let usb = Passthrough { usb: Some("3:7:aaaa:0001".into()), ..Default::default() };
    assert!(usb.validate(&[]).is_err());
    let item = Device {
        id: usb.usb.clone().unwrap(),
        label: "keyboard".into(),
        gpu: false,
        bus: Some(3),
        port: Some("1.2".into()),
        vendor: Some("aaaa".into()),
        product: Some("0001".into()),
        blocked: Some("protected".into()),
        steps: Vec::new(),
        warnings: Vec::new(),
        guide: Vec::new(),
    };
    assert!(usb.validate(&[item]).is_err());
}

#[cfg(unix)]
#[test]
fn usb_discovery_and_saved_resolution_preserve_permissions_and_warn_without_failing() {
    let root = tempfile::tempdir().unwrap();
    let add_usb = |dir_name: &str,
                   bus: &str,
                   dev: &str,
                   vid: &str,
                   pid: &str,
                   devpath: &str,
                   if_class: &str,
                   product: &str,
                   make_node: bool| {
        let d = root.path().join("sys/bus/usb/devices").join(dir_name);
        std::fs::create_dir_all(d.join(format!("{dir_name}:1.0"))).unwrap();
        std::fs::write(d.join("busnum"), bus).unwrap();
        std::fs::write(d.join("devnum"), dev).unwrap();
        std::fs::write(d.join("idVendor"), vid).unwrap();
        std::fs::write(d.join("idProduct"), pid).unwrap();
        std::fs::write(d.join("devpath"), devpath).unwrap();
        std::fs::write(d.join("bDeviceClass"), "00").unwrap();
        std::fs::write(d.join("bNumInterfaces"), "1").unwrap();
        std::fs::write(d.join("product"), product).unwrap();
        std::fs::write(d.join(format!("{dir_name}:1.0/bInterfaceClass")), if_class).unwrap();
        if make_node {
            let node = root.path().join(format!(
                "dev/bus/usb/{:03}/{:03}",
                bus.parse::<u16>().unwrap(),
                dev.parse::<u16>().unwrap()
            ));
            std::fs::create_dir_all(node.parent().unwrap()).unwrap();
            std::fs::write(node, b"").unwrap();
        }
    };
    // 1. Eligible vendor-specific device (0xff), 2. Denied permission device, 3. Protected HID (03), 4. Missing node.
    add_usb("1-1.2", "1", "4", "1050", "0407", "1.2", "0b", "Smart Card Reader", true);
    add_usb("1-1.3", "1", "5", "1234", "5678", "1.3", "ff", "Locked Probe", true);
    add_usb("1-2", "1", "6", "046d", "c52b", "2", "03", "Keyboard", true);
    add_usb("2-1", "2", "2", "cafe", "babe", "1", "ff", "Sandbox Hidden", false);

    let inv = usb_devices_at(root.path(), true, |node| {
        if node.to_string_lossy().ends_with("001/005") {
            Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
        } else {
            Ok(())
        }
    });
    assert_eq!(inv.len(), 4);
    assert!(match_host_usb("1050:0407@1-1.2", &inv).is_ok());
    assert!(match_host_usb("1:4:1050:0407", &inv).is_ok());
    // A stale four-component inventory ID never broadens to another device with the same vendor/product.
    assert!(match_host_usb("1:99:1050:0407", &inv).unwrap_err().contains("unavailable"));
    assert!(match_host_usb("1234:5678", &inv).unwrap_err().contains("Permission denied on /dev/bus/usb/001/005"));
    assert!(match_host_usb("046d:c52b", &inv).unwrap_err().contains("protected"));
    assert!(match_host_usb("cafe:babe", &inv).unwrap_err().contains("Flatpak sandbox"));

    // Resolve saved devices: ready device attaches, missing/blocked/held warn without failing.
    let saved = vec![
        UsbDevice {
            vendor: "1050".into(),
            product: "0407".into(),
            bus: Some(1),
            port: Some("1.2".into()),
            label: "Reader".into(),
        },
        UsbDevice { vendor: "1234".into(), product: "5678".into(), bus: None, port: None, label: "Probe".into() },
        UsbDevice { vendor: "dead".into(), product: "beef".into(), bus: None, port: None, label: "Unplugged".into() },
    ];
    let (attached, warnings) = resolve_saved_usb(&saved, &inv, &[], &[]);
    assert_eq!(attached.len(), 1);
    assert_eq!(attached[0].id, "usb-1050-0407-b1-1_2");
    assert_eq!(warnings.len(), 2);
    assert!(warnings[0].contains("Permission denied"), "{warnings:?}");
    assert!(warnings[1].contains("not connected"), "{warnings:?}");

    // When held by another guest, warn instead of attaching.
    let (attached_held, warnings_held) =
        resolve_saved_usb(&saved[..1], &inv, &[("1:4:1050:0407".into(), "OtherVM".into())], &[]);
    assert!(attached_held.is_empty());

    // Broad vid:pid attach skips a held unit to pick an identical free unit; exact bus:addr IDs stay strict.
    let mut two = inv.clone();
    let mut second = inv.iter().find(|d| d.id == "1:4:1050:0407").unwrap().clone();
    second.id = "1:7:1050:0407".into();
    second.port = Some("1.4".into());
    two.push(second);
    let held_first = [("1:4:1050:0407".into(), "OtherVM".into())];
    assert_eq!(match_host_usb_excluding("1050:0407", &two, &held_first).unwrap().id, "1:7:1050:0407");
    assert!(match_host_usb_excluding("1:4:1050:0407", &two, &held_first).unwrap_err().contains("OtherVM"));
    assert!(warnings_held[0].contains("already in use by OtherVM"), "{warnings_held:?}");
}

// The trees are synthetic, so these run on every Unix host that builds the QEMU launcher.
#[cfg(all(test, unix, qemu_host))]
mod sysfs_tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::path::Path;

    const GPU: &str = "0000:01:00.0";
    const AUDIO: &str = "0000:01:00.1";

    /// One PCI function in a synthetic tree. `group` None leaves the IOMMU off for it.
    fn function(
        root: &Path,
        address: &str,
        class: &str,
        boot_vga: Option<&str>,
        driver: Option<&str>,
        group: Option<&str>,
    ) {
        let dir = root.join("sys/bus/pci/devices").join(address);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("class"), format!("{class}\n")).unwrap();
        fs::write(dir.join("vendor"), "0x10de\n").unwrap();
        fs::write(dir.join("device"), "0x25b9\n").unwrap();
        if let Some(boot) = boot_vga {
            fs::write(dir.join("boot_vga"), boot).unwrap();
        }
        if let Some(driver) = driver {
            let target = root.join("sys/bus/pci/drivers").join(driver);
            fs::create_dir_all(&target).unwrap();
            symlink(target, dir.join("driver")).unwrap();
        }
        if let Some(group) = group {
            let target = root.join("sys/kernel/iommu_groups").join(group);
            fs::create_dir_all(target.join("devices").join(address)).unwrap();
            symlink(target, dir.join("iommu_group")).unwrap();
            fs::create_dir_all(root.join("dev/vfio")).unwrap();
            fs::write(root.join("dev/vfio").join(group), "").unwrap();
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn inventory_keeps_non_display_functions_and_distinguishes_unreported_groups() {
        let root = tempfile::tempdir().unwrap();
        let nic = "0000:02:00.0";
        function(root.path(), nic, "0x020000", None, Some("igb"), None);
        function(root.path(), AUDIO, "0x040300", None, Some("snd_hda_intel"), Some("7"));
        function(root.path(), GPU, "0x030000", Some("0"), Some("nvidia"), Some("7"));
        let list = pci_devices_at(root.path()).unwrap();
        assert_eq!(list.iter().map(|d| d.address.as_str()).collect::<Vec<_>>(), [GPU, AUDIO, nic]);
        assert_eq!(list[0].iommu_group, list[1].iommu_group);
        assert!(list[0].iommu_group.is_some());
        assert_ne!(list[0].driver, list[1].driver);
        assert!(list[2].iommu_group.is_none());
    }

    fn only(root: &Path) -> Gpu {
        let mut gpus = gpu_readiness_at(root).gpus;
        assert_eq!(gpus.len(), 1);
        gpus.remove(0)
    }

    #[test]
    fn iommu_off_asks_for_the_kernel_parameter_first() {
        let root = tempfile::tempdir().unwrap();
        function(root.path(), GPU, "0x030000", Some("0"), Some("nvidia"), None);
        fs::create_dir_all(root.path().join("proc")).unwrap();
        fs::write(root.path().join("proc/cmdline"), "quiet intel_iommu=off rw\n").unwrap();
        let report = gpu_readiness_at(root.path());
        assert!(!report.iommu_enabled);
        assert_eq!(report.iommu_parameters, ["intel_iommu=off"]);
        assert_eq!(report.vfio_pci, "missing");
        let gpu = &report.gpus[0];
        assert!(gpu.group.is_empty() && gpu.steps[0].contains("intel_iommu=on"));
        assert!(gpu_functions(root.path(), GPU).is_err());
    }

    #[test]
    fn host_driver_gets_bind_commands_and_stays_refused() {
        let root = tempfile::tempdir().unwrap();
        function(root.path(), GPU, "0x030200", None, Some("nvidia"), Some("17"));
        function(root.path(), AUDIO, "0x040300", None, None, Some("17"));
        let modules = root.path().join("lib/modules/1.2.3/kernel/drivers/vfio/pci");
        fs::create_dir_all(&modules).unwrap();
        fs::write(modules.join("vfio-pci.ko.zst"), "").unwrap();
        fs::create_dir_all(root.path().join("proc/sys/kernel")).unwrap();
        fs::write(root.path().join("proc/sys/kernel/osrelease"), "1.2.3\n").unwrap();
        fs::create_dir_all(root.path().join("usr/share/hwdata")).unwrap();
        fs::write(
            root.path().join("usr/share/hwdata/pci.ids"),
            "# comment\n10dd  Other\n\t25b9  Wrong\n10de  Maker\n\t0001  Old\n\t\t10de 25b9  Sub\n\t25b9  Card\n10df  Next\n",
        )
        .unwrap();
        let report = gpu_readiness_at(root.path());
        assert!(report.iommu_enabled);
        assert_eq!(report.vfio_pci, "available");
        let gpu = &report.gpus[0];
        assert_eq!(gpu.name.as_deref(), Some("Maker Card"));
        assert!(!gpu.boot_display, "a 3D controller has no boot_vga and is not the boot display");
        assert_eq!(gpu.driver.as_deref(), Some("nvidia"));
        assert_eq!(
            gpu.blocked.as_deref(),
            Some("Not bound to vfio-pci: 0000:01:00.0 (nvidia), 0000:01:00.1 (no driver)")
        );
        assert_eq!(gpu.steps.len(), 3);
        assert!(gpu.steps[0].contains("modprobe vfio-pci"));
        assert!(gpu.steps[1].contains("driverctl set-override 0000:01:00.0 vfio-pci"));
        assert!(gpu.steps[1].contains("0000:01:00.0/driver/unbind"));
        assert!(gpu.steps[2].contains("0000:01:00.1") && !gpu.steps[2].contains("unbind"));
        assert!(gpu_functions(root.path(), GPU).is_err());
    }

    #[test]
    fn a_flatpak_sandbox_is_named_as_the_reason() {
        let root = tempfile::tempdir().unwrap();
        function(root.path(), GPU, "0x030000", Some("0"), Some("vfio-pci"), Some("17"));
        fs::write(root.path().join(".flatpak-info"), "").unwrap();
        let gpu = only(root.path());
        assert_eq!(gpu.blocked.as_deref(), Some("Not available in the Flatpak sandbox"));
        assert!(gpu.steps[0].contains("outside Flatpak"), "{:?}", gpu.steps);
        assert!(gpu_functions(root.path(), GPU).is_err());
    }

    #[test]
    fn gpu_and_audio_on_vfio_pass_together() {
        let root = tempfile::tempdir().unwrap();
        function(root.path(), GPU, "0x030000", Some("0"), Some("vfio-pci"), Some("17"));
        function(root.path(), AUDIO, "0x040300", None, Some("vfio-pci"), Some("17"));
        let gpu = only(root.path());
        assert_eq!((gpu.blocked, gpu.steps.len(), gpu.group.len()), (None, 0, 2));
        assert_eq!(gpu_functions(root.path(), GPU).unwrap(), [GPU, AUDIO]);
        assert!(gpu_functions(root.path(), AUDIO).is_err(), "only a display function can be chosen");

        // One function still on a host driver refuses the whole group.
        let audio = root.path().join("sys/bus/pci/devices").join(AUDIO).join("driver");
        fs::remove_file(&audio).unwrap();
        symlink(root.path().join("sys/bus/pci/drivers/snd_hda_intel"), &audio).unwrap();
        assert!(gpu_functions(root.path(), GPU).unwrap_err().contains("0000:01:00.1 (snd_hda_intel)"));

        // All bound, but no group node to hand to QEMU.
        fs::remove_file(&audio).unwrap();
        symlink(root.path().join("sys/bus/pci/drivers/vfio-pci"), &audio).unwrap();
        fs::remove_file(root.path().join("dev/vfio/17")).unwrap();
        assert_eq!(gpu_functions(root.path(), GPU).unwrap_err(), "Missing VFIO device");
    }

    #[test]
    fn unrelated_device_in_the_group_is_refused_even_on_vfio() {
        let root = tempfile::tempdir().unwrap();
        function(root.path(), GPU, "0x030000", Some("0"), Some("vfio-pci"), Some("17"));
        function(root.path(), "0000:01:01.0", "0x0c0330", None, Some("vfio-pci"), Some("17"));
        let gpu = only(root.path());
        assert_eq!(gpu.blocked.as_deref(), Some("Shares its IOMMU group with other devices"));
        assert!(gpu.steps[0].contains("0000:01:01.0") && gpu.steps.len() == 1);
        assert!(gpu_functions(root.path(), GPU).is_err());
    }

    #[test]
    fn boot_display_is_refused_even_when_isolated_on_vfio() {
        let root = tempfile::tempdir().unwrap();
        function(root.path(), GPU, "0x030000", Some("1"), Some("vfio-pci"), Some("17"));
        // A VGA adapter whose boot_vga cannot be read is not assumed spare.
        function(root.path(), "0000:02:00.0", "0x030000", None, Some("vfio-pci"), Some("18"));
        for gpu in gpu_readiness_at(root.path()).gpus {
            assert!(gpu.boot_display && gpu.steps.len() == 1);
            assert!(gpu_functions(root.path(), &gpu.address).unwrap_err().starts_with("Boot display"));
        }
    }

    #[test]
    fn qemu_receives_every_function_of_the_group() {
        let root = tempfile::tempdir().unwrap();
        function(root.path(), GPU, "0x030000", Some("0"), Some("vfio-pci"), Some("17"));
        function(root.path(), AUDIO, "0x040300", None, Some("vfio-pci"), Some("17"));
        let mut cmd = std::process::Command::new("qemu");
        let devices = Passthrough { gpu: Some(GPU.into()), ..Default::default() };
        crate::live::add_devices_at(root.path(), &mut cmd, &devices).unwrap();
        let args: Vec<_> = cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        assert_eq!(args, ["-device", "vfio-pci,host=0000:01:00.0", "-device", "vfio-pci,host=0000:01:00.1"]);
    }

    /// Overwrite a function's vendor and device IDs.
    fn ids(root: &Path, address: &str, vendor: &str, device: &str) {
        let dir = root.join("sys/bus/pci/devices").join(address);
        fs::write(dir.join("vendor"), vendor).unwrap();
        fs::write(dir.join("device"), device).unwrap();
    }

    /// The files that say how a host boots, which processor it has and what this user may lock.
    fn host(root: &Path, os_release: &str, programs: &[&str], cpu: &str, locked: &str) {
        use std::os::unix::fs::MetadataExt;
        for (dir, text) in [("etc", os_release), ("proc", "")] {
            fs::create_dir_all(root.join(dir)).unwrap();
            if dir == "etc" {
                fs::write(root.join("etc/os-release"), text).unwrap();
            }
        }
        for program in programs {
            let (dir, name) = program.rsplit_once('/').unwrap();
            fs::create_dir_all(root.join(dir)).unwrap();
            fs::write(root.join(dir).join(name), "").unwrap();
        }
        fs::write(root.join("proc/cpuinfo"), format!("processor\t: 0\nvendor_id\t: {cpu}\n")).unwrap();
        fs::write(root.join("proc/meminfo"), "MemTotal:       32768000 kB\n").unwrap();
        fs::create_dir_all(root.join("proc/self")).unwrap();
        fs::write(root.join("proc/self/limits"), format!("Max cpu time   unlimited  unlimited  seconds\nMax locked memory         {locked}              {locked}              bytes\n")).unwrap();
        // Never the owner of the files and never root, also when the tests run as root, so access comes
        // from the group and its mode bits alone.
        let md = fs::metadata(root).unwrap();
        let (uid, gid) = (if md.uid() == 4242 { 4243 } else { 4242 }, md.gid());
        fs::write(
            root.join("proc/self/status"),
            format!("Name:\ttest\nUid:\t{uid}\t{uid}\t{uid}\t{uid}\nGid:\t{gid}\t{gid}\t{gid}\t{gid}\nGroups:\t{gid}\nCapEff:\t0000000000000000\n"),
        )
        .unwrap();
        fs::write(root.join("etc/group"), format!("wheel:x:10:\nkvm:x:{gid}:\n")).unwrap();
    }

    fn all_commands(gpu: &Gpu) -> String {
        gpu.guide.iter().flat_map(|step| step.commands.clone()).collect::<Vec<_>>().join("\n")
    }

    #[test]
    fn the_guide_follows_each_hosts_boot_loader_initramfs_and_processor() {
        let hosts = [
            ("ID=fedora\n", &["usr/sbin/grubby", "usr/bin/dracut"][..], "GenuineIntel", "grubby", "dracut"),
            (
                "ID=ubuntu\nID_LIKE=debian\n",
                &["usr/sbin/update-initramfs"][..],
                "AuthenticAMD",
                "update-grub",
                "update-initramfs",
            ),
            (
                "ID=pop\nID_LIKE=\"ubuntu debian\"\n",
                &["usr/bin/kernelstub", "usr/sbin/update-initramfs"][..],
                "GenuineIntel",
                "kernelstub",
                "update-initramfs",
            ),
            ("ID=arch\n", &["usr/bin/mkinitcpio"][..], "AuthenticAMD", "", "mkinitcpio"),
        ];
        for (os, programs, cpu, loader, initramfs) in hosts {
            let root = tempfile::tempdir().unwrap();
            let root = root.path();
            function(root, GPU, "0x030000", Some("0"), Some("nvidia"), None);
            function(root, AUDIO, "0x040300", None, Some("snd_hda_intel"), None);
            ids(root, AUDIO, "0x10de", "0x228b");
            host(root, os, programs, cpu, "8388608");
            fs::create_dir_all(root.join("etc/default")).unwrap();
            fs::write(root.join("etc/default/grub"), "GRUB_CMDLINE_LINUX_DEFAULT=\"quiet\"\n").unwrap();
            if os.starts_with("ID=arch") {
                fs::create_dir_all(root.join("boot/loader/entries")).unwrap();
            }
            let gpu = gpu_readiness_at(root).gpus.into_iter().find(|g| g.address == GPU).unwrap();
            let commands = all_commands(&gpu);
            assert!(
                gpu.guide.len() >= 3
                    && gpu.guide.iter().filter(|step| !step.title.contains("kvm")).all(|step| !step.done),
                "{os}: {:?}",
                gpu.guide
            );
            assert!(
                commands.contains(initramfs) && (loader.is_empty() || commands.contains(loader)),
                "{os}: {commands}"
            );
            // Intel needs the switch; AMD has its IOMMU on once firmware setup enables it.
            assert_eq!(commands.contains("intel_iommu=on"), cpu == "GenuineIntel", "{os}");
            assert!(commands.contains("iommu=pt") || loader.is_empty(), "{os}");
            // Without a command, systemd-boot says where the parameters go.
            assert!(!loader.is_empty() || gpu.guide[0].detail.contains("/boot/loader/entries"), "{os}");
            // The card's own IDs go to vfio-pci at boot, before each host driver.
            assert!(commands.contains("ids=10de:228b,10de:25b9") && commands.contains("softdep nvidia pre: vfio-pci"));
            assert!(commands.contains("softdep snd_hda_intel pre: vfio-pci"));
            // The locked-memory limit is raised to the host's memory and the current one is said.
            let locked = gpu.guide.last().unwrap();
            assert!(locked.detail.contains("8 MiB") && locked.commands[0].contains("memlock"), "{locked:?}");
        }
    }

    #[test]
    fn a_prepared_host_has_every_step_done_and_the_launch_check_reads_the_limit() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        function(root, GPU, "0x030000", Some("0"), Some("vfio-pci"), Some("17"));
        function(root, AUDIO, "0x040300", None, Some("vfio-pci"), Some("17"));
        host(root, "ID=fedora\n", &["usr/sbin/grubby", "usr/bin/dracut"], "GenuineIntel", "unlimited");
        let node = root.join("dev/vfio/17");
        fs::set_permissions(&node, fs::Permissions::from_mode(0o660)).unwrap();
        let gpu = only(root);
        assert!(gpu.blocked.is_none() && !gpu.guide.is_empty());
        assert!(gpu.guide.iter().all(|step| step.done), "{:?}", gpu.guide);
        assert_eq!(locked_memory_fits(root, 16384), Ok(()));
        // A node the user cannot write is not called done.
        fs::set_permissions(&node, fs::Permissions::from_mode(0o400)).unwrap();
        let gpu = only(root);
        assert!(gpu.guide.iter().any(|step| !step.done && step.title.contains("/dev/vfio/17")));

        // A limit smaller than the guest refuses the start and names both sizes.
        host(root, "ID=fedora\n", &[], "GenuineIntel", "67108864");
        let refused = locked_memory_fits(root, 4096).unwrap_err();
        assert!(refused.contains("64 MiB") && refused.contains("4096 MiB"), "{refused}");
        // CAP_IPC_LOCK lifts the limit.
        let status = fs::read_to_string(root.join("proc/self/status")).unwrap();
        fs::write(
            root.join("proc/self/status"),
            status.replace("CapEff:\t0000000000000000", "CapEff:\t0000000000004000"),
        )
        .unwrap();
        assert_eq!(locked_memory_fits(root, 4096), Ok(()));
    }

    #[test]
    fn a_twin_card_is_bound_by_address_not_by_id() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        function(root, GPU, "0x030000", Some("0"), Some("nvidia"), Some("17"));
        // The same model in another slot, which an ID at boot would take too.
        function(root, "0000:02:00.0", "0x030000", Some("0"), Some("nvidia"), Some("18"));
        host(root, "ID=fedora\n", &["usr/bin/dracut"], "GenuineIntel", "unlimited");
        let gpu = gpu_readiness_at(root).gpus.into_iter().find(|g| g.address == GPU).unwrap();
        let commands = all_commands(&gpu);
        assert!(commands.contains("driverctl set-override 0000:01:00.0") && !commands.contains("ids="), "{commands}");
        assert!(gpu.guide[1].detail.contains("0000:02:00.0"));
    }

    #[test]
    fn a_virtual_function_of_the_boot_gpu_can_be_passed_and_risks_are_named() {
        use std::os::unix::fs::symlink;
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        let (pf, vf) = ("0000:00:02.0", "0000:00:02.1");
        function(root, pf, "0x030000", Some("1"), Some("xe"), Some("1"));
        fs::write(root.join("sys/bus/pci/devices").join(pf).join("sriov_totalvfs"), "7\n").unwrap();
        function(root, vf, "0x030000", None, Some("vfio-pci"), Some("20"));
        symlink(root.join("sys/bus/pci/devices").join(pf), root.join("sys/bus/pci/devices").join(vf).join("physfn"))
            .unwrap();
        for address in [pf, vf] {
            ids(root, address, "0x8086", "0xb080");
        }
        let gpus = gpu_readiness_at(root).gpus;
        let (host_card, shared) = (&gpus[0], &gpus[1]);
        assert!(host_card.blocked.as_deref().unwrap().starts_with("Boot display") && host_card.guide.is_empty());
        assert!(host_card.warnings.iter().any(|w| w.contains("sriov_numvfs") && w.contains("up to 7")));
        assert!(host_card.warnings.iter().any(|w| w.contains("never passed")));
        assert_eq!((shared.blocked.as_deref(), shared.virtual_function_of.as_deref()), (None, Some(pf)));
        assert!(gpu_functions(root, vf).is_ok());

        // An AMD card says whether the kernel can reset it.
        let amd = tempfile::tempdir().unwrap();
        function(amd.path(), GPU, "0x030000", Some("0"), Some("amdgpu"), Some("17"));
        ids(amd.path(), GPU, "0x1002", "0x744c");
        let path = amd.path().join("sys/bus/pci/devices").join(GPU);
        for (methods, says) in [("", "none"), ("bus\n", "bus")] {
            fs::write(path.join("reset_method"), methods).unwrap();
            let gpu = only(amd.path());
            assert!(
                gpu.warnings.iter().any(|w| w.contains("reset bug") && w.ends_with(&format!("{says}."))),
                "{:?}",
                gpu.warnings
            );
        }
    }

    #[test]
    fn resolve_saved_usb_assigns_pinned_rules_before_broad_rules_on_identical_devices() {
        let dev = |addr: u8, port: &str| Device {
            id: format!("1:{addr}:1050:0407"),
            label: format!("Key {port}"),
            gpu: false,
            bus: Some(1),
            port: Some(port.into()),
            vendor: Some("1050".into()),
            product: Some("0407".into()),
            blocked: None,
            steps: Vec::new(),
            warnings: Vec::new(),
            guide: Vec::new(),
        };
        let inventory = vec![dev(4, "1.1"), dev(5, "1.2")];
        // Broad rule saved first, pinned rule for port 1.1 saved second.
        let broad =
            UsbDevice { vendor: "1050".into(), product: "0407".into(), bus: None, port: None, label: "Any".into() };
        let pinned = UsbDevice {
            vendor: "1050".into(),
            product: "0407".into(),
            bus: Some(1),
            port: Some("1.1".into()),
            label: "Pinned".into(),
        };
        let (attached, warnings) = resolve_saved_usb(&[broad, pinned], &inventory, &[], &[]);
        assert!(warnings.is_empty(), "{warnings:?}");
        assert_eq!(attached.len(), 2);
        assert!(attached.iter().any(|a| a.device_id == "1:4:1050:0407" && a.label == "Pinned"));
        assert!(attached.iter().any(|a| a.device_id == "1:5:1050:0407" && a.label == "Any"));
    }
}
