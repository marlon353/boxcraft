//! The opt-in remote display: its port and address, and the password for one session.
//! The password leaves this page only on its way to QEMU and is never saved.
use super::*;
use crate::drives::Response;
use boxcraft_engine::{Machine, RemoteDisplay};
use craft_ui::choice::Checkbox;
use zeroize::Zeroizing;

pub(super) struct Page {
    port: String,
    address: String,
    /// The separate agreement to an address other computers can reach. Never saved.
    expose: bool,
    password: Zeroizing<String>,
    running: bool,
    /// Where the guest listens right now, read from QEMU.
    pub listening: Option<String>,
    /// Opened right after a start. Leaving the page continues to the console.
    pub at_start: bool,
    pub error: String,
}

pub(super) enum Action {
    /// Save the setting and, when the guest runs, listen with this password.
    On {
        setting: RemoteDisplay,
        password: Zeroizing<String>,
        exposure_confirmed: bool,
    },
    Off,
}

impl Page {
    pub fn new(machine: &Machine, running: bool, listening: Option<String>) -> Self {
        let saved = machine.config.remote_display;
        Self {
            port: saved.map_or("5901".into(), |s| s.port.to_string()),
            address: saved.map_or(RemoteDisplay::LOOPBACK, |s| s.address()).to_string(),
            expose: false,
            password: Zeroizing::default(),
            running,
            listening,
            at_start: false,
            error: String::new(),
        }
    }

    fn address(&self) -> Option<std::net::IpAddr> {
        self.address.trim().parse().ok()
    }

    fn read(&self) -> Result<RemoteDisplay, String> {
        let port = self.port.trim().parse().ok().filter(|port| *port >= 1024);
        let port = port.ok_or("Enter a port from 1024 to 65535.")?;
        let address = self.address().ok_or("Enter an IP address such as 127.0.0.1. Host names are not accepted.")?;
        let setting = RemoteDisplay { port, address: Some(address) };
        if setting.exposed() && !self.expose {
            return Err("Tick the box to accept that other computers can reach this address, or use 127.0.0.1.".into());
        }
        if self.running && self.password.is_empty() {
            return Err("Enter a password. BoxCraft never opens the remote display without one.".into());
        }
        Ok(setting)
    }

    pub fn show(&mut self, ui: &mut Ui, machine: &Machine) -> Response {
        heading(ui, &format!("Remote display   ·   {}", machine.config.name));
        caption(
            ui,
            "Lets another VNC client see this guest's screen and use its keyboard and mouse while it runs from disk. Off unless you turn it on here. Guided setup and live ISO sessions never listen.",
        );
        ui.add_space(gaps(ui).stack);
        ui.horizontal(|ui| {
            Icon::new(IconId::new("warning").into()).show(ui);
            Text::new("This is weakly protected").role(TypeRole::Title).show(ui);
        });
        Text::new("VNC's password check is old and weak: only 8 characters count, a recorded sign-in can be cracked offline and nothing slows down guessing. The screen, keystrokes and pointer travel unencrypted. Keep the address 127.0.0.1, which only programs on this computer can reach, and connect from another computer through an SSH tunnel, for example ssh -L 5901:127.0.0.1:5901 you@this-computer.").show(ui);
        ui.add_space(gaps(ui).stack);
        if self.at_start {
            Text::new("This machine's remote display is saved. Enter the password to open it for this session, or continue without it and nothing will listen.").show(ui);
        }
        match (&self.listening, self.running) {
            (Some(address), _) => {
                Text::new(format!("Listening on {address} now. Applying a change disconnects its clients.")).show(ui)
            }
            (None, true) => Text::new("Not listening.").show(ui),
            (None, false) => Text::new(
                "The machine is off. After the next start from disk BoxCraft asks for the password, and nothing listens before you give it.",
            )
            .show(ui),
        };
        ui.add_space(space(ui).pad.regular);
        section(ui, "Listener");
        crate::install::field(ui, "Port", &mut self.port, "1024 to 65535", false);
        crate::install::field(ui, "Address", &mut self.address, "127.0.0.1", false);
        if self.address() != Some(RemoteDisplay::LOOPBACK) {
            ui.horizontal(|ui| {
                Icon::new(IconId::new("warning").into()).show(ui);
                Text::new("Not this computer only").role(TypeRole::Title).show(ui);
            });
            Text::new("Every computer that can reach this address can watch the unencrypted traffic and try passwords for as long as the guest runs. BoxCraft does not check or change your firewall. BoxCraft asks for this agreement again each time it opens the listener.").show(ui);
            Checkbox::new(Bind::bound(&mut self.expose))
                .label("Let other computers reach this guest's screen and keyboard at this address")
                .show(ui);
        } else {
            self.expose = false;
        }
        if self.running {
            crate::install::field(ui, "Password", &mut self.password, "Exactly 8 letters, digits or symbols", true);
            caption(ui, "Never saved. BoxCraft asks for it again after each start. Use one you use nowhere else.");
        }
        Divider::horizontal().show(ui);
        if !self.error.is_empty() {
            problem(ui, &self.error);
        }
        let mut result = Response::None;
        ui.horizontal_wrapped(|ui| {
            let label = match (self.running, self.listening.is_some()) {
                (false, _) => "Save",
                (true, false) => "Turn on",
                (true, true) => "Apply",
            };
            if action(ui, label, "check", Variant::PRIMARY) {
                match self.read() {
                    Ok(setting) => {
                        result = Response::RemoteDisplay(Action::On {
                            setting,
                            password: std::mem::take(&mut self.password),
                            exposure_confirmed: self.expose,
                        })
                    }
                    Err(error) => self.error = error,
                }
            }
            if (machine.config.remote_display.is_some() || self.listening.is_some())
                && action(ui, "Turn off", "x_circle", Variant::SECONDARY)
            {
                result = Response::RemoteDisplay(Action::Off);
            }
            let back =
                if self.at_start { Button::new("Continue without it").show(ui).clicked() } else { super::cancel(ui) };
            if back {
                result = Response::Back;
            }
        });
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use boxcraft_engine::{Definition, MachineId};

    #[test]
    fn exposure_and_a_missing_password_are_refused_before_anything_is_saved() {
        let machine = Machine {
            id: MachineId::nil(),
            config: Definition { name: "Lab".into(), ..Default::default() },
            disk: None,
            forwards: vec![],
            shares: vec![],
            data_disks: vec![],
            created: None,
        };
        let mut page = Page::new(&machine, false, None);
        assert_eq!((page.port.as_str(), page.address.as_str()), ("5901", "127.0.0.1"));
        assert_eq!(page.read().unwrap(), RemoteDisplay { port: 5901, address: Some(RemoteDisplay::LOOPBACK) });
        for (port, address) in [("80", "127.0.0.1"), ("", "127.0.0.1"), ("5901", "localhost"), ("5901", "")] {
            (page.port, page.address) = (port.into(), address.into());
            assert!(page.read().is_err(), "{port} {address}");
        }
        (page.port, page.address) = ("5901".into(), "0.0.0.0".into());
        assert!(page.read().unwrap_err().contains("Tick the box"));
        page.expose = true;
        assert!(page.read().unwrap().exposed());
        // A running guest never gets a listener without a password.
        page.running = true;
        assert!(page.read().unwrap_err().contains("password"));
        page.password.push_str("synth-01");
        assert!(page.read().is_ok());
    }
}
