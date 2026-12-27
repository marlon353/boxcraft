//! Library-defined named virtual networks: create, edit, start/stop and delete named subnets and segments.
//! Every validation and state change lives in `boxcraft_engine::Manager`; this page shows its state and asks
//! before deleting a network.
use crate::{action, caption, gaps, heading, problem, section};
use boxcraft_engine::{MachineId, Manager, VirtualNetwork, VirtualNetworkMode};
use craft_behavior::IconId;
use craft_theme::Variant;
use craft_ui::buttons::Button;
use craft_ui::contract::{Bind, Props as _, Show as _, ShowContainer as _, Sizing, TooltipSpec};
use craft_ui::display::{Badge, Divider, Text};
use craft_ui::form::{Field, FieldGroup};
use craft_ui::text::TextField;
use egui::Ui;

pub(super) enum Event {
    Close,
    GoTo(MachineId),
    Said { text: String, renamed: Option<(String, String)> },
}

pub(super) struct Page {
    editing: Option<String>,
    name: String,
    mode: VirtualNetworkMode,
    ipv4: String,
    dhcp_start: String,
    ipv6: String,
    dns_domain: String,
    confirm_delete: Option<String>,
    focus_question: bool,
    error: String,
}

impl Page {
    pub(super) fn new() -> Self {
        Self {
            editing: None,
            name: String::new(),
            mode: VirtualNetworkMode::Nat,
            ipv4: String::new(),
            dhcp_start: String::new(),
            ipv6: String::new(),
            dns_domain: String::new(),
            confirm_delete: None,
            focus_question: false,
            error: String::new(),
        }
    }

    fn reset_form(&mut self) {
        self.editing = None;
        self.name.clear();
        self.mode = VirtualNetworkMode::Nat;
        self.ipv4.clear();
        self.dhcp_start.clear();
        self.ipv6.clear();
        self.dns_domain.clear();
        self.error.clear();
    }

    fn load_for_edit(&mut self, net: &VirtualNetwork) {
        self.editing = Some(net.name.clone());
        self.name = net.name.clone();
        self.mode = net.mode;
        self.ipv4 = net.ipv4_subnet.clone().unwrap_or_default();
        self.dhcp_start = net.dhcp_start.clone().unwrap_or_default();
        self.ipv6 = net.ipv6_subnet.clone().unwrap_or_default();
        self.dns_domain = net.dns_domain.clone().unwrap_or_default();
        self.confirm_delete = None;
        self.error.clear();
    }

    fn form_network(&self, active: bool) -> VirtualNetwork {
        let opt = |value: &str| {
            let trimmed = value.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        };
        let internal = self.mode == VirtualNetworkMode::Internal;
        VirtualNetwork {
            name: self.name.trim().to_owned(),
            mode: self.mode,
            ipv4_subnet: opt(&self.ipv4),
            dhcp_start: (!internal).then(|| opt(&self.dhcp_start)).flatten(),
            ipv6_subnet: opt(&self.ipv6),
            dns_domain: (!internal).then(|| opt(&self.dns_domain)).flatten(),
            active,
        }
    }

    pub(super) fn show(&mut self, ui: &mut Ui, manager: &mut Manager) -> Option<Event> {
        let mut event = None;
        heading(ui, "Virtual networks");
        caption(
            ui,
            "Library-defined virtual networks for QEMU disk guests. NAT and Isolated networks use their own \
             non-overlapping subnets, built-in DHCP and optional IPv6 or DNS domain. Internal networks isolate \
             Linux QEMU guests on a private Layer-2 segment with no route to the host or LAN.",
        );
        ui.add_space(gaps(ui).stack);

        let networks = manager.networks().to_vec();
        if networks.is_empty() {
            caption(
                ui,
                "No named virtual networks yet. Create one below, then choose Named network in a machine's Network \
                 settings.",
            );
        } else {
            for net in &networks {
                let attached: Vec<(MachineId, String)> =
                    manager.network_machines(&net.name).into_iter().map(|m| (m.id, m.config.name.clone())).collect();
                ui.push_id(&net.name, |ui| {
                    self.network_row(ui, manager, net, &attached, &mut event);
                });
                Divider::horizontal().show(ui);
            }
        }

        ui.add_space(gaps(ui).section);
        self.editor_form(ui, manager, &mut event);
        event
    }

    fn network_row(
        &mut self,
        ui: &mut Ui,
        manager: &mut Manager,
        net: &VirtualNetwork,
        attached: &[(MachineId, String)],
        event: &mut Option<Event>,
    ) {
        ui.horizontal_wrapped(|ui| {
            Text::new(net.name.clone()).show(ui);
            Badge::new(net.mode.label()).show(ui);
            Badge::new(if net.active { "Active" } else { "Stopped" }).show(ui);
        });
        caption(ui, &network_summary(net));
        if attached.is_empty() {
            caption(ui, "No machines attached.");
        } else {
            ui.horizontal_wrapped(|ui| {
                caption(ui, "Attached machines:");
                for (id, name) in attached {
                    if Button::new(name.clone()).variant(Variant::GHOST).show(ui).clicked() {
                        *event = Some(Event::GoTo(*id));
                    }
                }
            });
        }
        ui.add_space(gaps(ui).inline);
        ui.horizontal_wrapped(|ui| {
            if Button::new("Edit").variant(Variant::SECONDARY).show(ui).clicked() {
                self.load_for_edit(net);
            }
            let toggle_label = if net.active { "Stop" } else { "Start" };
            if Button::new(toggle_label).variant(Variant::SECONDARY).show(ui).clicked() {
                match manager.set_network_active(&net.name, !net.active) {
                    Ok(updated) => {
                        self.error.clear();
                        let state = if updated.active { "started" } else { "stopped" };
                        *event = Some(Event::Said {
                            text: format!("Virtual network {} {state}.", updated.name),
                            renamed: None,
                        });
                    }
                    Err(error) => self.error = error.to_string(),
                }
            }
            let can_delete = attached.is_empty();
            let mut delete_btn =
                Button::new("Delete…").icon(IconId::new("trash")).variant(Variant::DANGER).enabled(can_delete);
            if !can_delete {
                delete_btn =
                    delete_btn.tooltip(TooltipSpec::new("Detach every machine from this network before deleting it."));
            }
            if delete_btn.show(ui).clicked() {
                self.confirm_delete = Some(net.name.clone());
                self.focus_question = true;
            }
        });

        if self.confirm_delete.as_deref() == Some(net.name.as_str()) {
            ui.add_space(gaps(ui).inline);
            Text::new(format!("Delete virtual network {}?", net.name)).show(ui);
            caption(ui, "This removes the network definition from this library and cannot be undone.");
            let focus = !ui.is_sizing_pass() && std::mem::take(&mut self.focus_question);
            let mut delete_now = false;
            let mut cancel_delete = false;
            ui.horizontal_wrapped(|ui| {
                delete_now = action(ui, "Delete network", "trash", Variant::DANGER);
                let stay = Button::new("Cancel").icon(IconId::new("x_circle")).variant(Variant::SECONDARY).show(ui);
                if focus {
                    stay.response.request_focus();
                }
                cancel_delete = stay.clicked();
            });
            if cancel_delete {
                self.confirm_delete = None;
            } else if delete_now {
                match manager.delete_network(&net.name) {
                    Ok(()) => {
                        if self.editing.as_deref() == Some(net.name.as_str()) {
                            self.reset_form();
                        }
                        self.confirm_delete = None;
                        self.error.clear();
                        *event =
                            Some(Event::Said { text: format!("Deleted virtual network {}.", net.name), renamed: None });
                    }
                    Err(error) => {
                        self.confirm_delete = None;
                        self.error = error.to_string();
                    }
                }
            }
        }
    }

    fn editor_form(&mut self, ui: &mut Ui, manager: &mut Manager, event: &mut Option<Event>) {
        section(ui, if self.editing.is_some() { "Edit virtual network" } else { "New virtual network" });
        if let Some(original) = &self.editing {
            caption(ui, &format!("Editing {original}. Renaming updates every attached machine atomically."));
        }
        ui.horizontal_wrapped(|ui| {
            Text::new("Mode").show(ui);
            for mode in VirtualNetworkMode::ALL {
                let selected = self.mode == mode;
                if Button::new(mode.label())
                    .variant(if selected { Variant::PRIMARY } else { Variant::SECONDARY })
                    .selected(selected)
                    .show(ui)
                    .clicked()
                {
                    self.mode = mode;
                }
            }
        });
        caption(ui, mode_note(self.mode));
        ui.add_space(gaps(ui).inline);

        FieldGroup::new("Virtual network fields").show(ui, |ui, _| {
            Field::new("Name").show(ui, |ui, _| {
                TextField::new("Name", Bind::bound(&mut self.name))
                    .id_salt("vnet_name")
                    .placeholder("lab-a")
                    .sizing(Sizing::Fill)
                    .show(ui)
            });
            let ipv4_label = if self.mode == VirtualNetworkMode::Internal {
                "IPv4 subnet (optional label)"
            } else {
                "IPv4 subnet (CIDR)"
            };
            Field::new(ipv4_label).show(ui, |ui, _| {
                TextField::new(ipv4_label, Bind::bound(&mut self.ipv4))
                    .id_salt("vnet_ipv4")
                    .placeholder("192.168.100.0/24")
                    .sizing(Sizing::Fill)
                    .show(ui)
            });
            if self.mode != VirtualNetworkMode::Internal {
                Field::new("DHCP start (optional)").show(ui, |ui, _| {
                    TextField::new("DHCP start (optional)", Bind::bound(&mut self.dhcp_start))
                        .id_salt("vnet_dhcp")
                        .placeholder("192.168.100.15")
                        .sizing(Sizing::Fill)
                        .show(ui)
                });
            }
            let ipv6_label = if self.mode == VirtualNetworkMode::Internal {
                "IPv6 subnet (optional label)"
            } else {
                "IPv6 subnet (optional)"
            };
            Field::new(ipv6_label).show(ui, |ui, _| {
                TextField::new(ipv6_label, Bind::bound(&mut self.ipv6))
                    .id_salt("vnet_ipv6")
                    .placeholder("fd00:100::/64")
                    .sizing(Sizing::Fill)
                    .show(ui)
            });
            if self.mode != VirtualNetworkMode::Internal {
                Field::new("DNS domain (optional)").show(ui, |ui, _| {
                    TextField::new("DNS domain (optional)", Bind::bound(&mut self.dns_domain))
                        .id_salt("vnet_dns")
                        .placeholder("lab.internal")
                        .sizing(Sizing::Fill)
                        .show(ui)
                });
            }
        });

        if !self.error.is_empty() {
            ui.add_space(gaps(ui).inline);
            problem(ui, &self.error);
        }
        ui.add_space(gaps(ui).stack);
        ui.horizontal_wrapped(|ui| {
            let submit = if self.editing.is_some() { "Save network" } else { "Create network" };
            if action(ui, submit, "check", Variant::PRIMARY) {
                let original = self.editing.clone();
                let result = if let Some(ref original) = original {
                    let active = manager.network(original).is_none_or(|net| net.active);
                    manager.update_network(original, self.form_network(active))
                } else {
                    manager.create_network(self.form_network(true))
                };
                match result {
                    Ok(saved) => {
                        let verb = if original.is_some() { "Saved" } else { "Created" };
                        let renamed = original
                            .filter(|prev| !prev.eq_ignore_ascii_case(&saved.name) || prev != &saved.name)
                            .map(|prev| (prev, saved.name.clone()));
                        self.reset_form();
                        *event = Some(Event::Said { text: format!("{verb} virtual network {}.", saved.name), renamed });
                    }
                    Err(error) => self.error = error.to_string(),
                }
            }
            if self.editing.is_some() && Button::new("Cancel edit").variant(Variant::SECONDARY).show(ui).clicked() {
                self.reset_form();
            }
            if crate::cancel(ui) {
                *event = Some(Event::Close);
            }
        });
    }
}

pub(super) fn network_summary(net: &VirtualNetwork) -> String {
    let mut parts = Vec::new();
    if let Some(ipv4) = &net.ipv4_subnet {
        parts.push(format!("IPv4 {ipv4}"));
    }
    if let Some(dhcp) = &net.dhcp_start {
        parts.push(format!("DHCP from {dhcp}"));
    }
    if let Some(ipv6) = &net.ipv6_subnet {
        parts.push(format!("IPv6 {ipv6}"));
    }
    if let Some(domain) = &net.dns_domain {
        parts.push(format!("DNS {domain}"));
    }
    if parts.is_empty() {
        match net.mode {
            VirtualNetworkMode::Internal => "Isolated Layer-2 Ethernet segment (no built-in DHCP).".into(),
            _ => "No subnet details saved.".into(),
        }
    } else {
        parts.join("   ·   ")
    }
}

fn mode_note(mode: VirtualNetworkMode) -> &'static str {
    match mode {
        VirtualNetworkMode::Nat => {
            "NAT: guests get DHCP on this subnet and reach the LAN and internet. Host reaches guests via port forwarding."
        }
        VirtualNetworkMode::Isolated => {
            "Isolated: guests get DHCP on this subnet with outbound host, LAN and internet traffic blocked. Port forwarding still works."
        }
        VirtualNetworkMode::Internal => {
            "Internal: private Ethernet segment shared only by Linux QEMU guests attached to this network. No route to host or internet and no built-in DHCP."
        }
    }
}

impl crate::Desktop {
    pub(super) fn open_virtual_networks(&mut self) {
        if let Err(error) = self.manager.reload() {
            self.message = error.to_string();
        }
        self.networks = Some(Page::new());
    }

    pub(super) fn virtual_networks_page(&mut self, ui: &mut Ui) {
        let Some(page) = &mut self.networks else { return };
        match page.show(ui, &mut self.manager) {
            Some(Event::Close) => {
                self.networks = None;
                self.sync_editor_networks(None);
            }
            Some(Event::GoTo(id)) => self.select(Some(id)),
            Some(Event::Said { text, renamed }) => {
                self.message = text;
                self.sync_editor_networks(renamed.as_ref().map(|(a, b)| (a.as_str(), b.as_str())));
            }
            None => {}
        }
    }

    /// Refresh the open machine editor's view of library networks after creating, editing, renaming or deleting one.
    pub(super) fn sync_editor_networks(&mut self, renamed: Option<(&str, &str)>) {
        let networks = self.manager.networks().to_vec();
        if let Some(editor) = &mut self.editor {
            editor.virtual_networks = networks;
            if let Some((previous, current)) = renamed {
                editor.rename_virtual_network(previous, current);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use boxcraft_engine::{Definition, Network};
    use craft_ui::testing::Fixture;
    use std::{cell::RefCell, rc::Rc};

    #[test]
    fn virtual_networks_page_creates_toggles_refuses_in_use_delete_and_deletes_after_detach() {
        let dir = tempfile::tempdir().unwrap();
        let manager = Rc::new(RefCell::new(Manager::open(Some(dir.path().join("library.json"))).unwrap()));
        let page = Rc::new(RefCell::new(Page::new()));

        // Create a NAT network via the form.
        {
            let mut p = page.borrow_mut();
            p.name = "lab-a".into();
            p.mode = VirtualNetworkMode::Nat;
            p.ipv4 = "192.168.100.0/24".into();
            p.dhcp_start = "192.168.100.20".into();
            p.dns_domain = "lab.internal".into();
        }
        let render = {
            let manager = Rc::clone(&manager);
            let page = Rc::clone(&page);
            move |ui: &mut Ui| {
                let _ = page.borrow_mut().show(ui, &mut manager.borrow_mut());
            }
        };
        let mut fixture = Fixture::new(render);
        fixture.room(egui::vec2(960., 900.)).settle();
        let create_btn = fixture.by_label("Create network").expect("Create network button");
        fixture.click(&create_btn);
        fixture.settle();
        assert_eq!(manager.borrow().networks().len(), 1);
        assert_eq!(manager.borrow().networks()[0].name, "lab-a");

        // Attach a machine; Delete… must be disabled while attached, and Stop toggles active state.
        let id = manager
            .borrow_mut()
            .create(Definition {
                name: "Guest".into(),
                network: Network::Named,
                virtual_network: "lab-a".into(),
                ..Default::default()
            })
            .unwrap();
        fixture.settle();
        let delete_key = fixture.by_label("Delete…").expect("Delete button");
        assert!(fixture.tree().is_disabled_key(delete_key.node), "Delete must be disabled while a machine is attached");

        let stop_btn = fixture.by_label("Stop").expect("Stop button");
        fixture.click(&stop_btn);
        fixture.settle();
        assert!(!manager.borrow().network("lab-a").unwrap().active);

        let start_btn = fixture.by_label("Start").expect("Start button");
        fixture.click(&start_btn);
        fixture.settle();
        assert!(manager.borrow().network("lab-a").unwrap().active);

        // Edit and rename the attached network; verify the attached machine follows the rename.
        let edit_btn = fixture.by_label("Edit").expect("Edit button");
        fixture.click(&edit_btn);
        fixture.settle();
        page.borrow_mut().name = "subnet-a".into();
        let save_btn = fixture.by_label("Save network").expect("Save network button");
        fixture.click(&save_btn);
        fixture.settle();
        assert!(manager.borrow().network("subnet-a").is_some());
        assert_eq!(manager.borrow().get(id).unwrap().config.virtual_network, "subnet-a");

        // Internal networks preserve stored IPv6 subnets on edit.
        let internal_v6 = VirtualNetwork {
            name: "seg-v6".into(),
            mode: VirtualNetworkMode::Internal,
            ipv4_subnet: Some("10.55.0.0/24".into()),
            dhcp_start: None,
            ipv6_subnet: Some("fd00:55::/64".into()),
            dns_domain: None,
            active: true,
        };
        page.borrow_mut().load_for_edit(&internal_v6);
        assert_eq!(page.borrow().form_network(true).ipv6_subnet.as_deref(), Some("fd00:55::/64"));
        page.borrow_mut().reset_form();

        // Exercise Edit -> Cancel edit and switching to Internal mode (which hides DHCP/DNS fields).
        let edit_btn = fixture.by_label("Edit").expect("Edit button");
        fixture.click(&edit_btn);
        fixture.settle();
        let internal_btn = fixture.by_label("Internal").expect("Internal mode button");
        fixture.click(&internal_btn);
        fixture.settle();
        let cancel_edit = fixture.by_label("Cancel edit").expect("Cancel edit button");
        fixture.click(&cancel_edit);
        fixture.settle();
        assert!(page.borrow().editing.is_none());

        // Detach the machine, then confirm deletion in two steps.
        let mut cfg = manager.borrow().get(id).unwrap().config.clone();
        cfg.network = Network::Disconnected;
        cfg.virtual_network.clear();
        manager.borrow_mut().update(id, cfg).unwrap();
        fixture.settle();

        let delete_key = fixture.by_label("Delete…").expect("Delete button");
        assert!(!fixture.tree().is_disabled_key(delete_key.node));
        fixture.click(&delete_key);
        fixture.settle();
        let confirm = fixture.by_label("Delete network").expect("Confirm delete button");
        fixture.click(&confirm);
        fixture.settle();
        assert!(manager.borrow().networks().is_empty());
    }
}
