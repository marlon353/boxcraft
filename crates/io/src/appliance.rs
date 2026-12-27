use super::Error;
use boxcraft_model::{Architecture, Firmware};
use craft_ovf::{InspectOptions, MAX_DESCRIPTOR_BYTES};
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

/// The namespace of BoxCraft's own optional section. Other products skip a section marked
/// `ovf:required="false"`, as DSP0243 asks of them.
pub(crate) const BOXCRAFT_NS: &str = "https://github.com/storytold/boxcraft/ovf/1";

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

pub(crate) fn inspect_options() -> InspectOptions {
    InspectOptions::with_extension_namespace(BOXCRAFT_NS)
}

pub(crate) fn map_declared(src: craft_ovf::Declared) -> Declared {
    let architecture = src.architecture.map(|arch| match arch {
        craft_ovf::Architecture::X86 => Architecture::X86,
        craft_ovf::Architecture::X86_64 => Architecture::X86_64,
        craft_ovf::Architecture::Aarch64 => Architecture::Aarch64,
        _ => Architecture::Native,
    });
    let architecture = architecture.filter(|arch| *arch != Architecture::Native);
    let firmware = src.firmware.map(|fw| match fw {
        craft_ovf::Firmware::Bios => Firmware::Bios,
        craft_ovf::Firmware::Uefi => Firmware::Uefi,
        _ => Firmware::Auto,
    });
    let firmware = firmware.filter(|fw| *fw != Firmware::Auto);
    Declared {
        architecture,
        firmware,
        guest: src.guest,
        cpus: src.cpus,
        memory_mib: src.memory_mib,
        tpm_left_out: src.tpm_left_out,
    }
}

pub(crate) fn map_ovf_error(err: craft_ovf::Error) -> Error {
    match err {
        craft_ovf::Error::InvalidOvaPreview => {
            Error::Appliance("Expected a regular .ovf file first in the OVA, within the 4 MiB preview limit")
        }
        craft_ovf::Error::ExpectedEnvelope => Error::Appliance("Expected an OVF envelope"),
        craft_ovf::Error::NoVirtualSystems => Error::Appliance("No virtual systems in the OVF envelope"),
        craft_ovf::Error::InvalidSingleDiskDescriptor => {
            Error::Appliance("Expected one OVF virtual system with one raw or stream-optimized VMDK disk")
        }
        craft_ovf::Error::InvalidArchive => {
            Error::Appliance("Expected a complete descriptor-first OVA with simple regular members")
        }
        craft_ovf::Error::MissingDisk => Error::Appliance("The OVA's disk is missing"),
        craft_ovf::Error::UnsafeFilename => {
            Error::Appliance("Appliance member names must be local filenames, without paths or URLs")
        }
        craft_ovf::Error::InvalidDiskSize => {
            Error::Appliance("Expected a sector-aligned disk up to 128 GiB matching its declared file size")
        }
        craft_ovf::Error::InvalidXmlCharacter => {
            Error::Appliance("The machine or guest name contains a character XML cannot represent")
        }
        craft_ovf::Error::Xml(msg) => Error::Disk(format!("Invalid OVF XML ({msg})")),
        craft_ovf::Error::Io(io_err) => Error::File(io_err),
        _ => Error::Appliance("Expected an OVF envelope"),
    }
}

/// Read only the prefix needed for an OVF-first OVA. A preview makes no
/// assertion about later members, signatures or whether the guest can boot.
pub fn inspect(path: &Path) -> Result<Appliance, Error> {
    if !path.is_file() {
        return Err(Error::Appliance("Choose a regular OVF or OVA file"));
    }
    let mut bytes = Vec::new();
    File::open(path)?.take((MAX_DESCRIPTOR_BYTES + 512) as u64).read_to_end(&mut bytes)?;
    let options = inspect_options();
    let parsed = if path.extension().is_some_and(|s| s.eq_ignore_ascii_case("ova")) {
        craft_ovf::inspect_ova_prefix(&bytes, &options)
    } else {
        craft_ovf::inspect_descriptor(&bytes, &options)
    }
    .map_err(map_ovf_error)?;
    Ok(Appliance {
        systems: parsed.systems,
        disks: parsed.disks,
        networks: parsed.networks,
        disk_bytes: parsed.disk_bytes,
        machine: parsed.machine.map(map_declared),
    })
}
