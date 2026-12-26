//! NAT preferences and library-defined virtual networks.
use super::{DiskEngine, Error, Forward, Machine, MachineId, Manager, Network, VirtualNetwork};

/// Where QEMU runs disk guests with its user-mode network, which forwards loopback ports to the guest.
const FORWARDING_HOST: bool =
    cfg!(any(all(target_os = "linux", target_arch = "x86_64"), all(target_os = "macos", target_arch = "aarch64")));
const APPLE: &str = "Port forwarding is not available for this machine: Apple's Virtualization framework runs its disk, and BoxCraft has no way to forward a port to a guest there. Machines whose disk QEMU runs can forward ports. Saved rules are kept and stay inactive.";
const HYPERV: &str = "Port forwarding is not available for this machine: Hyper-V runs its disk on the Default Switch, where this computer reaches the guest at the guest's own address. Saved rules are kept and stay inactive.";
const OTHER_HOST: &str = "Port forwarding requires a Linux x86-64 host or an Apple silicon Mac, where QEMU runs the disk. Saved rules are kept and stay inactive here.";

impl Manager {
    /// Whether this host applies port forwarding rules to this machine, and if not, why. Only QEMU's
    /// user-mode network forwards ports, so the machine's disk must be one QEMU runs here.
    pub fn forwarding(&self, id: MachineId) -> Result<(), String> {
        self.get(id).map_err(|e| e.to_string())?;
        match self.disk_engine(id) {
            Some(DiskEngine::Apple) => Err(APPLE.into()),
            Some(DiskEngine::HyperV) => Err(HYPERV.into()),
            _ if !FORWARDING_HOST => Err(OTHER_HOST.into()),
            Some(DiskEngine::Qemu) | None => Ok(()),
        }
    }

    /// Replace all rules after verifying the machine is idle and the library is current. Rules are
    /// refused where nothing would apply them. Clearing them is possible everywhere.
    pub fn set_forwards(&mut self, id: MachineId, forwards: Vec<Forward>) -> Result<(), Error> {
        let _lease = self.edit_guard(id)?;
        if !forwards.is_empty() {
            self.forwarding(id).map_err(Error::ManagedDisk)?;
        }
        let mut next = self.library.clone();
        let machine = next.machines.iter_mut().find(|m| m.id == id).ok_or(Error::Missing(id))?;
        machine.forwards = forwards;
        self.commit(next)
    }

    /// All named virtual networks defined in this library.
    pub fn networks(&self) -> &[VirtualNetwork] {
        &self.library.networks
    }

    /// Look up one named virtual network case-insensitively.
    pub fn network(&self, name: &str) -> Option<&VirtualNetwork> {
        self.library.network(name)
    }

    /// Machines attached to the named virtual network.
    pub fn network_machines(&self, name: &str) -> Vec<&Machine> {
        self.library
            .machines
            .iter()
            .filter(|m| m.config.network == Network::Named && m.config.virtual_network.eq_ignore_ascii_case(name))
            .collect()
    }

    /// Create a named virtual network in the library after validating subnets, DHCP, DNS and overlaps.
    pub fn create_network(&mut self, network: VirtualNetwork) -> Result<VirtualNetwork, Error> {
        network.validate().map_err(boxcraft_io::Error::from)?;
        let mut next = self.library.clone();
        next.networks.push(network.clone());
        self.commit(next)?;
        Ok(network)
    }

    /// Edit (and optionally rename) an existing named virtual network. Refused while any attached guest runs.
    pub fn update_network(&mut self, existing_name: &str, updated: VirtualNetwork) -> Result<VirtualNetwork, Error> {
        updated.validate().map_err(boxcraft_io::Error::from)?;
        let Some(index) = self.library.networks.iter().position(|n| n.name.eq_ignore_ascii_case(existing_name)) else {
            return Err(Error::ManagedDisk(format!("Virtual network {existing_name} was not found")));
        };
        let canonical = self.library.networks[index].name.clone();
        let mut attached: Vec<(MachineId, String)> =
            self.network_machines(&canonical).into_iter().map(|m| (m.id, m.config.name.clone())).collect();
        attached.sort_by_key(|(id, _)| *id);
        if let Some((_, running_name)) = attached.iter().find(|(id, _)| self.is_running(*id)) {
            return Err(Error::ManagedDisk(format!(
                "Power off {running_name} before editing virtual network {canonical}"
            )));
        }
        let mut _leases = Vec::with_capacity(attached.len());
        for (id, _) in &attached {
            _leases.push(self.edit_guard(*id)?);
        }
        let mut next = self.library.clone();
        next.networks[index] = updated.clone();
        if !canonical.eq_ignore_ascii_case(&updated.name) || canonical != updated.name {
            for machine in &mut next.machines {
                if machine.config.virtual_network.eq_ignore_ascii_case(&canonical) {
                    machine.config.virtual_network = updated.name.clone();
                }
            }
        }
        self.commit(next)?;
        Ok(updated)
    }

    /// Start or stop a named virtual network. Stopping is refused while any attached guest is running.
    pub fn set_network_active(&mut self, name: &str, active: bool) -> Result<VirtualNetwork, Error> {
        let Some(index) = self.library.networks.iter().position(|n| n.name.eq_ignore_ascii_case(name)) else {
            return Err(Error::ManagedDisk(format!("Virtual network {name} was not found")));
        };
        let canonical = self.library.networks[index].name.clone();
        let mut _leases = Vec::new();
        if !active {
            let mut attached: Vec<(MachineId, String)> =
                self.network_machines(&canonical).into_iter().map(|m| (m.id, m.config.name.clone())).collect();
            attached.sort_by_key(|(id, _)| *id);
            if let Some((_, running_name)) = attached.iter().find(|(id, _)| self.is_running(*id)) {
                return Err(Error::ManagedDisk(format!(
                    "Power off {running_name} before stopping virtual network {canonical}"
                )));
            }
            for (id, _) in &attached {
                _leases.push(self.edit_guard(*id)?);
            }
        }
        let mut next = self.library.clone();
        next.networks[index].active = active;
        let updated = next.networks[index].clone();
        self.commit(next)?;
        Ok(updated)
    }

    /// Delete a named virtual network. Refused while any machine still references it.
    pub fn delete_network(&mut self, name: &str) -> Result<(), Error> {
        let Some(index) = self.library.networks.iter().position(|n| n.name.eq_ignore_ascii_case(name)) else {
            return Err(Error::ManagedDisk(format!("Virtual network {name} was not found")));
        };
        let canonical = self.library.networks[index].name.clone();
        let users: Vec<String> = self.network_machines(&canonical).into_iter().map(|m| m.config.name.clone()).collect();
        if !users.is_empty() {
            return Err(Error::ManagedDisk(format!(
                "Virtual network {canonical} is in use by {}. Switch those machines to another network before deleting it.",
                users.join(", ")
            )));
        }
        let mut next = self.library.clone();
        next.networks.remove(index);
        self.commit(next)
    }

    /// The frame count, times, bytes and most common protocols of one finished capture, never its
    /// frames. The name must be one `captures` lists. A capture still being recorded, or one that is
    /// damaged, gives the reason instead.
    pub fn capture_summary(&self, id: MachineId, name: &str) -> Result<crate::CaptureSummary, String> {
        let capture = self.captures(id)?.into_iter().find(|c| c.name == name).ok_or("No capture with this name")?;
        if capture.recording {
            return Err("This capture is still being recorded. Stop it to read its summary.".into());
        }
        boxcraft_io::capture::summarize(&self.captures_dir(id)?.join(&capture.name), crate::CAPTURE_LIMIT)
    }

    /// The captures of a machine, oldest first, each with its summary or the reason it has none.
    pub fn summarized_captures(&self, id: MachineId) -> Result<Vec<SummarizedCapture>, String> {
        Ok(self
            .captures(id)?
            .into_iter()
            .map(|capture| {
                let summary = self.capture_summary(id, &capture.name);
                let (summary, summary_unavailable) = match summary {
                    Ok(summary) => (Some(summary), None),
                    Err(reason) => (None, Some(reason)),
                };
                SummarizedCapture { capture, summary, summary_unavailable }
            })
            .collect())
    }
}

/// A capture as listed, with what `capture_summary` found in it.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct SummarizedCapture {
    #[serde(flatten)]
    pub capture: crate::TrafficCapture,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<crate::CaptureSummary>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary_unavailable: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::{Forward, Manager};
    use crate::{Definition, Network, Transport};
    use std::fs;

    #[test]
    fn rules_follow_the_machine_and_reject_conflicting_changes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lab.json");
        let mut manager = Manager::open(Some(path.clone())).unwrap();
        let id = manager.create(Definition { name: "Lab".into(), ..Default::default() }).unwrap();
        let mut stale = Manager::open(Some(path.clone())).unwrap();
        let tcp = Forward { protocol: Transport::Tcp, host_port: 2222, guest_port: 22 };
        let udp = Forward { protocol: Transport::Udp, ..tcp };
        if !super::FORWARDING_HOST {
            // Nothing on this host would apply the rules, so none are saved.
            assert!(manager.set_forwards(id, vec![tcp]).is_err());
            assert!(manager.get(id).unwrap().forwards.is_empty());
            return;
        }
        manager.set_forwards(id, vec![tcp, udp]).unwrap();
        assert!(stale.set_forwards(id, vec![]).is_err());
        // A QEMU disk has the Internal network on Linux only, and off Linux it is refused when saved.
        let internal_refused = manager.runs_on_qemu(id) && cfg!(not(target_os = "linux"));
        for network in [Network::Nat, Network::HostOnly, Network::Internal, Network::Disconnected] {
            let mut config = manager.get(id).unwrap().config.clone();
            config.network = network;
            if network == Network::Internal && internal_refused {
                assert!(manager.update(id, config).unwrap_err().to_string().starts_with("The Internal network"));
                continue;
            }
            manager.update(id, config).unwrap();
            manager.reload().unwrap();
            assert_eq!(manager.get(id).unwrap().forwards, [tcp, udp]);
        }
        let before = fs::read(&path).unwrap();
        for bad in [
            vec![tcp, Forward { guest_port: 23, ..tcp }],
            vec![Forward { host_port: 1023, ..udp }],
            vec![Forward { guest_port: 0, ..tcp }],
            (2000..2033).map(|host_port| Forward { host_port, ..tcp }).collect(),
        ] {
            assert!(manager.set_forwards(id, bad).is_err());
            assert_eq!(manager.get(id).unwrap().forwards, [tcp, udp]);
            assert_eq!(fs::read(&path).unwrap(), before);
        }
        manager.set_forwards(id, vec![]).unwrap();
        assert!(!fs::read_to_string(path).unwrap().contains("forwards"));
    }

    #[test]
    fn rules_are_offered_only_for_a_disk_qemu_runs() {
        use crate::Disk;
        use boxcraft_io::storage;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lab.json");
        let mut manager = Manager::open(Some(path.clone())).unwrap();
        let id = manager.create(Definition { name: "Lab".into(), ..Default::default() }).unwrap();
        let config = manager.get(id).unwrap().config.clone();
        let disk = Disk { id, gib: 1, architecture: config.architecture, firmware: config.firmware };
        let machine = manager.library.machines.iter_mut().find(|m| m.id == id).unwrap();
        machine.disk = Some(disk);
        let folder = storage::directory(&path, id).unwrap();
        for part in [folder.parent().unwrap(), &folder] {
            #[cfg(unix)]
            std::os::unix::fs::DirBuilderExt::mode(&mut fs::DirBuilder::new(), 0o700).create(part).unwrap();
            #[cfg(not(unix))]
            fs::DirBuilder::new().create(part).unwrap();
        }
        fs::write(folder.join("spec.json"), b"{}").unwrap();
        assert_eq!(manager.disk_engine(id), Some(crate::DiskEngine::Qemu));
        assert_eq!(manager.forwarding(id).is_ok(), super::FORWARDING_HOST, "a QEMU disk");
        // The host's own engine keeps the disk it made, and has no port forwarding.
        let native = if cfg!(target_os = "macos") {
            "apple-disk.json"
        } else if cfg!(target_os = "windows") {
            "hyperv-disk.json"
        } else {
            return;
        };
        fs::write(folder.join(native), b"{}").unwrap();
        assert!(manager.disk_engine(id).is_some_and(|engine| engine != crate::DiskEngine::Qemu));
        assert!(manager.forwarding(id).is_err());
    }

    #[test]
    fn clipboard_sharing_is_off_until_chosen_and_unknown_choices_fail_closed() {
        use crate::Clipboard;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lab.json");
        let mut manager = Manager::open(Some(path.clone())).unwrap();
        let id = manager.create(Definition { name: "Lab".into(), ..Default::default() }).unwrap();
        assert!(manager.get(id).unwrap().config.clipboard.is_off());
        assert!(!fs::read_to_string(&path).unwrap().contains("clipboard"));
        let one_way = Clipboard { to_guest: true, to_host: false, automatic: false };
        let config = Definition { clipboard: one_way, ..manager.get(id).unwrap().config.clone() };
        // A QEMU disk shares the clipboard on Linux and a Mac, and elsewhere it is refused when saved. A
        // library saved on those hosts still holds it.
        if manager.runs_on_qemu(id) && cfg!(not(any(target_os = "linux", target_os = "macos"))) {
            assert!(manager.update(id, config).unwrap_err().to_string().starts_with("Clipboard sharing"));
            let saved = fs::read_to_string(&path).unwrap();
            let shared =
                saved.replacen("\"name\": \"Lab\"", "\"name\": \"Lab\", \"clipboard\": {\"to_guest\": true}", 1);
            assert_ne!(saved, shared);
            fs::write(&path, shared).unwrap();
        } else {
            manager.update(id, config).unwrap();
        }
        manager.reload().unwrap();
        assert_eq!(manager.get(id).unwrap().config.clipboard, one_way);
        let saved = fs::read_to_string(&path).unwrap();
        assert!(saved.contains("\"to_guest\": true") && !saved.contains("to_host"));
        fs::write(&path, saved.replace("\"to_guest\": true", "\"to_guest\": true, \"files\": true")).unwrap();
        assert!(manager.reload().is_err());
    }

    #[test]
    fn the_tpm_is_off_until_chosen_and_then_snapshots_and_exports_are_refused() {
        use crate::SnapshotAction::Create;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lab.json");
        let mut manager = Manager::open(Some(path.clone())).unwrap();
        let id = manager.create(Definition { name: "Lab".into(), ..Default::default() }).unwrap();
        assert!(!fs::read_to_string(&path).unwrap().contains("tpm"));
        // Without the TPM these fail for another reason: the machine has no disk.
        assert!(!manager.snapshots(id).unwrap_err().contains("TPM"));
        manager.update(id, Definition { tpm: true, ..manager.get(id).unwrap().config.clone() }).unwrap();
        manager.reload().unwrap();
        assert!(fs::read_to_string(&path).unwrap().contains("\"tpm\": true"));
        #[cfg_attr(not(all(target_os = "linux", target_arch = "x86_64")), allow(unused_mut))]
        let mut refused = vec![
            manager.snapshots(id).map(drop),
            manager.snapshot(id, "Before", Create),
            manager.rename_snapshot(id, "Before", "After"),
        ];
        #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
        refused.extend([
            manager.export_disk(id, &dir.path().join("out.vdi"), Default::default()).map(drop),
            manager
                .export_appliance(id, &dir.path().join("out.ova"), crate::ApplianceExport::Ova, Default::default())
                .map(drop),
        ]);
        for result in refused {
            assert!(result.unwrap_err().contains("cannot include this machine's TPM state"));
        }
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2, "only the library and its lock");
    }

    #[test]
    fn traffic_capture_needs_a_running_disk_guest_and_never_takes_a_path() {
        let dir = tempfile::tempdir().unwrap();
        let mut manager = Manager::open(Some(dir.path().join("lab.json"))).unwrap();
        let id =
            manager.create(Definition { name: "Lab".into(), network: Network::Nat, ..Default::default() }).unwrap();
        assert!(manager.captures(id).is_err() && manager.captures_dir(id).is_err());
        assert!(manager.capture_traffic(id, true).is_err() && manager.capture_traffic(id, false).is_err());
        let outside = dir.path().join("lab.json");
        assert!(manager.delete_capture(id, outside.to_str().unwrap()).is_err() && outside.exists());
        assert!(manager.capture_summary(id, outside.to_str().unwrap()).is_err());
        assert!(manager.summarized_captures(id).is_err());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2, "only the library and its lock");
    }

    #[test]
    fn edited_json_cannot_bind_outside_loopback_or_skip_port_validation() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lab.json");
        let mut manager = Manager::open(Some(path.clone())).unwrap();
        let id = manager.create(Definition { name: "Lab".into(), ..Default::default() }).unwrap();
        // Saved as a library from another host would carry it, since set_forwards refuses rules where
        // nothing applies them. The reload checks below hold on every host.
        let mut next = manager.library.clone();
        next.machines.iter_mut().find(|m| m.id == id).unwrap().forwards = vec!["tcp:2222:22".parse().unwrap()];
        manager.commit(next).unwrap();
        let valid = fs::read_to_string(&path).unwrap();
        let field = "\"host_port\": 2222";
        assert!(valid.contains(field));
        for replacement in ["\"host_port\": 0", "\"host_port\": 2222, \"bind\": \"0.0.0.0\""] {
            fs::write(&path, valid.replace(field, replacement)).unwrap();
            assert!(manager.reload().is_err());
        }
        assert_eq!(manager.get(id).unwrap().forwards[0].host_port, 2222);
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    #[test]
    #[ignore = "requires qemu-img"]
    fn busy_disk_refuses_changes_and_clones_have_no_listeners() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lab.json");
        let mut manager = Manager::open(Some(path)).unwrap();
        let id = manager
            .create(Definition { name: "Source".into(), disk_gib: 1, network: Network::Nat, ..Default::default() })
            .unwrap();
        manager.allocate_disk(id).unwrap();
        let rule = "tcp:2222:22".parse().unwrap();
        manager.set_forwards(id, vec![rule]).unwrap();
        let lease = manager.lease(id).unwrap();
        assert!(manager.set_forwards(id, vec![]).is_err());
        drop(lease);
        let clone = manager.clone_machine(id, "Copy".into()).unwrap();
        assert!(manager.get(clone).unwrap().forwards.is_empty());
        assert_eq!(manager.get(id).unwrap().forwards, [rule]);
    }

    #[test]
    fn named_virtual_networks_support_crud_overlap_rejection_rename_and_delete_protection() {
        use crate::{VirtualNetwork, VirtualNetworkMode};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lab.json");
        let mut manager = Manager::open(Some(path.clone())).unwrap();
        assert!(manager.networks().is_empty());

        let lab_a = VirtualNetwork {
            name: "lab-a".into(),
            mode: VirtualNetworkMode::Nat,
            ipv4_subnet: Some("192.168.100.0/24".into()),
            dhcp_start: Some("192.168.100.20".into()),
            ipv6_subnet: Some("fd00:100::/64".into()),
            dns_domain: Some("lab-a.internal".into()),
            active: true,
        };
        let lab_b = VirtualNetwork {
            name: "lab-b".into(),
            mode: VirtualNetworkMode::Isolated,
            ipv4_subnet: Some("192.168.200.0/24".into()),
            dhcp_start: Some("192.168.200.20".into()),
            ipv6_subnet: None,
            dns_domain: None,
            active: true,
        };
        manager.create_network(lab_a.clone()).unwrap();
        manager.create_network(lab_b.clone()).unwrap();
        assert_eq!(manager.networks().len(), 2);

        let overlap = VirtualNetwork {
            name: "bad".into(),
            ipv4_subnet: Some("192.168.100.0/25".into()),
            dhcp_start: None,
            ipv6_subnet: None,
            dns_domain: None,
            ..lab_a.clone()
        };
        assert!(manager.create_network(overlap).unwrap_err().to_string().contains("overlaps"));

        let vm = manager
            .create(Definition {
                name: "Web".into(),
                network: Network::Named,
                virtual_network: "lab-a".into(),
                ..Default::default()
            })
            .unwrap();
        assert!(manager.delete_network("lab-a").unwrap_err().to_string().contains("Web"));

        let retained_vm = manager
            .create(Definition {
                name: "Standby".into(),
                network: Network::Nat,
                virtual_network: "lab-a".into(),
                ..Default::default()
            })
            .unwrap();
        let renamed = VirtualNetwork { name: "subnet-a".into(), ..lab_a };
        manager.update_network("lab-a", renamed).unwrap();
        manager.reload().unwrap();
        assert_eq!(manager.get(vm).unwrap().config.virtual_network, "subnet-a");
        assert_eq!(manager.get(retained_vm).unwrap().config.virtual_network, "subnet-a");

        // Concurrent writers creating non-overlapping networks both survive conflict rebase.
        let mut peer_a = Manager::open(Some(path.clone())).unwrap();
        let mut peer_b = Manager::open(Some(path.clone())).unwrap();
        peer_a
            .create_network(VirtualNetwork {
                name: "peer-a".into(),
                mode: VirtualNetworkMode::Nat,
                ipv4_subnet: Some("192.168.210.0/24".into()),
                dhcp_start: None,
                ipv6_subnet: None,
                dns_domain: None,
                active: true,
            })
            .unwrap();
        peer_b
            .create_network(VirtualNetwork {
                name: "peer-b".into(),
                mode: VirtualNetworkMode::Isolated,
                ipv4_subnet: Some("192.168.220.0/24".into()),
                dhcp_start: None,
                ipv6_subnet: None,
                dns_domain: None,
                active: true,
            })
            .unwrap();
        manager.reload().unwrap();
        assert!(manager.network("peer-a").is_some() && manager.network("peer-b").is_some());

        // Stopping a network whose attachment set changed concurrently is refused as a conflict so leases are rechecked.
        let mut stale = Manager::open(Some(path.clone())).unwrap();
        let mut attacher = Manager::open(Some(path.clone())).unwrap();
        let mut attach_cfg = attacher.get(retained_vm).unwrap().config.clone();
        attach_cfg.network = Network::Named;
        attach_cfg.virtual_network = "peer-a".into();
        attacher.update(retained_vm, attach_cfg).unwrap();
        assert!(stale.set_network_active("peer-a", false).is_err());
        let mut detach_cfg = attacher.get(retained_vm).unwrap().config.clone();
        detach_cfg.network = Network::Nat;
        detach_cfg.virtual_network.clear();
        attacher.update(retained_vm, detach_cfg).unwrap();
        manager.reload().unwrap();

        manager.delete_network("peer-a").unwrap();
        manager.delete_network("peer-b").unwrap();

        assert!(!manager.set_network_active("subnet-a", false).unwrap().active);
        assert!(manager.set_network_active("subnet-a", true).unwrap().active);

        let mut cfg = manager.get(vm).unwrap().config.clone();
        cfg.network = Network::Disconnected;
        cfg.virtual_network.clear();
        manager.update(vm, cfg).unwrap();
        manager.delete_network("subnet-a").unwrap();
        manager.delete_network("lab-b").unwrap();
        assert!(manager.networks().is_empty());
        assert!(!fs::read_to_string(&path).unwrap().contains("networks"));
    }
}
