use super::Error;
use boxcraft_model::{Architecture, Firmware};
use craft_xml::{Canonical, Doctype, Limits, Options};
use serde::Serialize;
use std::fs::File;
use std::io::Read;
use std::path::Path;

#[cfg(any(test, qcow_store))]
pub(crate) mod libvirt;
#[cfg(any(test, qcow_store))]
pub(crate) mod qcow2;
#[cfg(any(test, qcow_store))]
pub(crate) mod raw;
#[cfg(any(test, qcow_store))]
pub(crate) mod vbox;
#[cfg(any(test, qcow_store))]
pub(crate) mod vdi;
#[cfg(any(test, qcow_store))]
pub(crate) mod vhd;
#[cfg(any(test, qcow_store))]
pub(crate) mod vmdk;
#[cfg(any(test, qcow_store))]
pub(crate) mod vmx;

#[cfg(any(test, qcow_store))]
pub(crate) mod export;

const MAX_DESCRIPTOR: usize = 4 * 1024 * 1024;
/// The namespace of BoxCraft's own optional section. Other products skip a section marked
/// `ovf:required="false"`, as DSP0243 asks of them.
const BOXCRAFT_NS: &str = "https://github.com/storytold/boxcraft/ovf/1";
/// The namespace of the `Config` extension VMware's OVF Tool documents. Its `firmware` key is the
/// one widely read way to say that an OVF machine starts with EFI.
const VMW_NS: &str = "http://www.vmware.com/schema/ovf";
const RASD_NS: &str = "http://schemas.dmtf.org/wbem/wscim/1/cim-schema/2/CIM_ResourceAllocationSettingData";
/// What `boxcraft:Tpm` holds when the source machine had a TPM and its state was left out.
const TPM_LEFT_OUT: &str = "state-not-exported";
const OVF: Canonical<'static> = Canonical::new(&[
    ("ovf", "http://schemas.dmtf.org/ovf/envelope/1"),
    ("ovf", "http://schemas.dmtf.org/ovf/envelope/2"),
    ("rasd", RASD_NS),
    ("vmw", VMW_NS),
    ("boxcraft", BOXCRAFT_NS),
]);

#[derive(Debug, Serialize)]
pub struct Appliance {
    pub systems: Vec<String>,
    pub disks: usize,
    pub networks: usize,
    /// The capacity the descriptor states for its disk, when it lists exactly one and says so in
    /// units this reader knows. The disk file itself is not opened.
    pub disk_bytes: Option<u64>,
    /// What the descriptor says about its machine, when it holds exactly one.
    pub machine: Option<Declared>,
}

/// What a descriptor says about its one machine beyond the disk. Each is `None` when the descriptor
/// does not say or says something BoxCraft cannot use, and an import then asks for it.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize)]
pub struct Declared {
    /// From BoxCraft's own section. OVF itself has no architecture field.
    pub architecture: Option<Architecture>,
    /// From BoxCraft's own section, or from VMware's `firmware` key.
    pub firmware: Option<Firmware>,
    /// The guest label of a BoxCraft export, which decides the devices of some machines.
    pub guest: Option<String>,
    pub cpus: Option<u16>,
    pub memory_mib: Option<u32>,
    /// The source machine had a TPM, and the export left its state out.
    pub tpm_left_out: bool,
}

fn declared(system: &craft_xml::El) -> Declared {
    let section = system.child("boxcraft:MachineSection");
    let own = |name: &'static str| section.and_then(|s| s.child_text(name)).map(|text| text.trim().to_owned());
    let hardware = system.child("ovf:VirtualHardwareSection");
    // A resource the descriptor lists once. Two processors or memory items mean alternatives
    // (`ovf:configuration`) or a sum, which only a full OVF reader could resolve.
    let quantity = |kind: &str| {
        let mut items = hardware
            .into_iter()
            .flat_map(|h| h.children("ovf:Item"))
            .filter(|item| item.child_text("rasd:ResourceType").is_some_and(|t| t.trim() == kind));
        let item = items.next().filter(|_| items.next().is_none())?;
        let count = item.child_text("rasd:VirtualQuantity")?.trim().parse::<u64>().ok()?;
        Some((count, item.child_text("rasd:AllocationUnits").map(|u| u.trim().to_owned())))
    };
    let architecture = own("boxcraft:Architecture")
        .and_then(|text| text.parse().ok())
        .filter(|architecture| *architecture != Architecture::Native);
    let vmware = || {
        let mut keys = hardware.into_iter().flat_map(|h| h.children("vmw:Config"));
        let value = keys.find(|c| c.attr("vmw:key") == Some("firmware"))?.attr("vmw:value")?;
        if value.eq_ignore_ascii_case("efi") { Some("uefi".to_owned()) } else { Some(value.to_owned()) }
    };
    let firmware = own("boxcraft:Firmware")
        .or_else(vmware)
        .and_then(|text| text.parse().ok())
        .filter(|firmware| *firmware != Firmware::Auto);
    let guest = own("boxcraft:Guest")
        .filter(|guest| !guest.is_empty() && guest.chars().count() <= 80 && !guest.chars().any(char::is_control));
    let cpus = quantity("3").and_then(|(count, _)| u16::try_from(count).ok()).filter(|n| (1..=1024).contains(n));
    let memory_mib = quantity("4")
        .and_then(|(count, units)| {
            // OVF 1.1 writes programmatic units. OVF 1.0 examples and older exporters name them.
            let bytes: u64 = match units.as_deref()? {
                "byte" | "bytes" => 1,
                "byte * 2^10" | "KiloBytes" => 1 << 10,
                "byte * 2^20" | "MegaBytes" => 1 << 20,
                "byte * 2^30" | "GigaBytes" => 1 << 30,
                _ => return None,
            };
            u32::try_from(count.checked_mul(bytes)? >> 20).ok()
        })
        .filter(|mib| (4..=16_777_216).contains(mib));
    let tpm_left_out = own("boxcraft:Tpm").as_deref() == Some(TPM_LEFT_OUT);
    Declared { architecture, firmware, guest, cpus, memory_mib, tpm_left_out }
}

/// The capacity an `ovf:Disk` states, in bytes. `Ok(None)` when it states none, and `Err` for a
/// number or unit that cannot be read or does not fit.
pub(crate) fn disk_capacity(disk: &craft_xml::El) -> Result<Option<u64>, ()> {
    let multiplier = match disk.attr("ovf:capacityAllocationUnits").unwrap_or("byte") {
        "byte" => 1,
        units => {
            let power = units.strip_prefix("byte * 2^").ok_or(())?.parse::<u32>().map_err(drop)?;
            1_u64.checked_shl(power).ok_or(())?
        }
    };
    disk.attr("ovf:capacity")
        .map(|n| n.parse::<u64>().ok().and_then(|n| n.checked_mul(multiplier)).ok_or(()))
        .transpose()
}

/// Read only the prefix needed for an OVF-first OVA. A preview makes no
/// assertion about later members, signatures or whether the guest can boot.
pub fn inspect(path: &Path) -> Result<Appliance, Error> {
    if !path.is_file() {
        return Err(Error::Appliance("Choose a regular OVF or OVA file"));
    }
    let mut bytes = Vec::new();
    File::open(path)?.take((MAX_DESCRIPTOR + 512) as u64).read_to_end(&mut bytes)?;
    let xml = if path.extension().is_some_and(|s| s.eq_ignore_ascii_case("ova")) {
        first_descriptor(&bytes)?
    } else {
        &bytes
    };
    descriptor(xml)
}

fn first_descriptor(bytes: &[u8]) -> Result<&[u8], Error> {
    let invalid = Error::Appliance("Expected a regular .ovf file first in the OVA, within the 4 MiB preview limit");
    let Some(listing) = craft_tar::tar(bytes, 1) else { return Err(invalid) };
    let Some(member) = listing.members.first() else { return Err(invalid) };
    if member.kind != craft_tar::MemberKind::File
        || !member.name.to_ascii_lowercase().ends_with(".ovf")
        || member.size > MAX_DESCRIPTOR as u64
    {
        return Err(invalid);
    }
    let Ok(start) = usize::try_from(member.data_offset) else { return Err(invalid) };
    bytes.get(start..).and_then(|body| body.get(..member.size as usize)).ok_or(invalid)
}

fn envelope(bytes: &[u8]) -> Result<craft_xml::El, Error> {
    let mut options = Options::canonical(&OVF).strict().with_limits(Limits {
        max_input: MAX_DESCRIPTOR,
        max_depth: 64,
        max_nodes: 100_000,
        max_elements: 50_000,
        max_attrs: 128,
        max_attrs_total: 100_000,
    });
    options.doctype = Doctype::Reject;
    let root = options.parse(bytes)?;
    if !root.is("ovf:Envelope") {
        return Err(Error::Appliance("Expected an OVF envelope"));
    }
    Ok(root)
}

fn descriptor(bytes: &[u8]) -> Result<Appliance, Error> {
    let root = envelope(bytes)?;
    let systems: Vec<_> = root
        .find_all("ovf:VirtualSystem")
        .map(|system| {
            system
                .child_text("ovf:Name")
                .map(|text| text.trim().to_owned())
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| system.attr("ovf:id").unwrap_or("Unnamed").to_owned())
        })
        .collect();
    if systems.is_empty() {
        return Err(Error::Appliance("No virtual systems in the OVF envelope"));
    }
    // Device metadata in an extension can inherit the OVF namespace.
    // Only declarations inside their respective sections describe resources.
    let disks = root.children("ovf:DiskSection").map(|section| section.children("ovf:Disk").count()).sum();
    let networks = root.children("ovf:NetworkSection").map(|section| section.children("ovf:Network").count()).sum();
    let machine = root.find_all("ovf:VirtualSystem").next().filter(|_| systems.len() == 1).map(declared);
    let mut listed = root.children("ovf:DiskSection").flat_map(|section| section.children("ovf:Disk"));
    let disk_bytes = listed
        .next()
        .filter(|_| listed.next().is_none())
        .and_then(|disk| disk_capacity(disk).ok().flatten())
        .filter(|bytes| *bytes > 0);
    Ok(Appliance { systems, disks, networks, disk_bytes, machine })
}
