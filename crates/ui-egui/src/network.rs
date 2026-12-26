//! Stage edits until the whole set of loopback rules can be saved atomically.
use super::*;
use crate::drives::Response;
use boxcraft_engine::{Forward, Machine, Network, Transport};

#[derive(Default)]
pub(super) struct Rules {
    rows: Vec<Row>,
    next_id: usize,
    error: String,
}

struct Row {
    id: usize,
    protocol: Transport,
    host: String,
    guest: String,
}

impl Row {
    fn read(&self) -> Result<Forward, String> {
        format!("{}:{}:{}", self.protocol, self.host.trim(), self.guest.trim())
            .parse::<Forward>()
            .map_err(|_| "Enter a host port from 1024 to 65535 and a guest port from 1 to 65535.".into())
    }

    fn show(&mut self, ui: &mut Ui) -> bool {
        ui.horizontal_wrapped(|ui| {
            for (protocol, label) in [(Transport::Tcp, "TCP"), (Transport::Udp, "UDP")] {
                let selected = protocol == self.protocol;
                if Button::new(label)
                    .selected(selected)
                    .variant(if selected { Variant::PRIMARY } else { Variant::SECONDARY })
                    .show(ui)
                    .clicked()
                {
                    self.protocol = protocol;
                }
            }
            Text::new("127.0.0.1").show(ui);
            port(ui, "Host port", &mut self.host);
            Text::new("→").show(ui);
            port(ui, "Guest port", &mut self.guest);
            action(ui, "Remove", "trash", Variant::GHOST)
        })
        .inner
    }
}

fn port(ui: &mut Ui, label: &'static str, text: &mut String) {
    ui.allocate_ui(egui::vec2(100., 30.), |ui| {
        TextField::new(label, Bind::bound(text)).id_salt(label).placeholder(label).sizing(Sizing::Fill).show(ui);
    });
}

impl Rules {
    pub fn new(saved: &[Forward]) -> Self {
        let mut rules = Rules::default();
        for rule in saved {
            rules.push(rule.protocol, rule.host_port.to_string(), rule.guest_port.to_string());
        }
        rules
    }

    fn push(&mut self, protocol: Transport, host: String, guest: String) {
        self.rows.push(Row { id: self.next_id, protocol, host, guest });
        self.next_id += 1;
    }

    fn read(&self) -> Result<Vec<Forward>, String> {
        self.rows.iter().enumerate().map(|(n, row)| row.read().map_err(|e| format!("Rule {}. {e}", n + 1))).collect()
    }

    pub fn show(
        &mut self,
        ui: &mut Ui,
        machine: &Machine,
        named_mode: Option<boxcraft_engine::VirtualNetworkMode>,
    ) -> Response {
        heading(ui, &format!("Port forwarding   ·   {}", machine.config.name));
        caption(
            ui,
            "Only this computer can reach the guest through these ports. Live ISO and guided setup never use them.",
        );
        let forwards_active = matches!(machine.config.network, Network::Nat | Network::HostOnly)
            || (machine.config.network == Network::Named
                && matches!(
                    named_mode,
                    Some(boxcraft_engine::VirtualNetworkMode::Nat | boxcraft_engine::VirtualNetworkMode::Isolated)
                ));
        if !forwards_active {
            Text::new(
                "Rules are inactive. Choose NAT, Host-only or a Named NAT/Isolated network in Settings to enable them on the next disk boot.",
            )
            .show(ui);
        }
        ui.add_space(12.);
        section(ui, "Host port to guest port");
        caption(
            ui,
            "Each protocol needs a unique host port. For example, forward TCP port 2222 to guest port 22 for SSH.",
        );
        Divider::horizontal().show(ui);
        let mut remove = None;
        for (i, row) in self.rows.iter_mut().enumerate() {
            if ui.push_id(row.id, |ui| row.show(ui)).inner {
                remove = Some(i);
            }
        }
        if let Some(i) = remove {
            self.rows.remove(i);
            self.error.clear();
        }
        if self.rows.is_empty() {
            caption(ui, "No ports forwarded.");
        }
        ui.horizontal_wrapped(|ui| {
            if Button::new("Add rule")
                .icon(IconId::new("plus"))
                .variant(Variant::SECONDARY)
                .enabled(self.rows.len() < Forward::MAX_RULES)
                .show(ui)
                .clicked()
            {
                self.push(Transport::Tcp, String::new(), String::new());
            }
            caption(ui, &format!("{} of {} rules", self.rows.len(), Forward::MAX_RULES));
        });
        Divider::horizontal().show(ui);
        if !self.error.is_empty() {
            problem(ui, &self.error);
        }
        let mut result = Response::None;
        ui.horizontal_wrapped(|ui| {
            if action(ui, "Save rules", "check", Variant::PRIMARY) {
                match self.read() {
                    Ok(rules) => result = Response::SaveRules(rules),
                    Err(e) => self.error = e,
                }
            }
            if super::cancel(ui) {
                result = Response::Back;
            }
        });
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stages_tcp_and_udp_without_partially_saving_invalid_edits() {
        let existing = "tcp:2222:22".parse::<Forward>().unwrap();
        let mut rules = Rules::new(&[existing]);
        rules.push(Transport::Udp, "2222".into(), String::new());
        assert!(rules.read().is_err());
        rules.rows[1].guest = "53".into();
        assert_eq!(rules.read().unwrap(), [existing, "udp:2222:53".parse().unwrap()]);
        rules.rows[0].host = "80".into();
        assert!(rules.read().is_err());
        rules.rows.clear();
        assert!(rules.read().unwrap().is_empty());
    }
}
