//! Disk encryption page. Passphrases live in this form until a request takes them, and nowhere else.
use super::{Divider, Passthrough, PathBuf, Ui, Variant, action, caption, heading, section, space};
use crate::drives::{Request, Response};
use crate::install::entry;
use boxcraft_engine::Machine;
use craft_ui::contract::Show as _;
use zeroize::Zeroizing;

pub(super) const LIMITS: &str = "Encryption covers the contents of this machine's system disk file, using LUKS inside QCOW2. It does not cover the guest's memory while it runs, the EFI variables file, TPM state, the serial log, screenshots or the machine's name and settings. BoxCraft never saves the passphrase and asks for it at every start. A lost passphrase cannot be recovered. Encrypting an existing disk writes a new file and frees the old unencrypted one without wiping it. While a disk is encrypted, snapshots, clones, resizing, export and data disks are unavailable.";

#[derive(Default)]
pub(super) struct Form {
    /// Whether the disk is encrypted, as its image header says.
    encrypted: bool,
    /// A start waiting for the passphrase: its installer disc and devices.
    start: Option<(Option<PathBuf>, Passthrough)>,
    /// That start leaves the guest running in the background, with no console in this window.
    pub background: bool,
    current: Zeroizing<String>,
    new: Zeroizing<String>,
    repeat: Zeroizing<String>,
    /// The first field took the keyboard when the page opened.
    focused: bool,
}

enum Choice {
    Start,
    Create,
    Encrypt,
    Decrypt,
    Change,
}

impl Form {
    pub fn new(encrypted: bool) -> Self {
        Self { encrypted, ..Default::default() }
    }

    pub fn unlock(installer: Option<PathBuf>, devices: Passthrough) -> Self {
        Self { encrypted: true, start: Some((installer, devices)), ..Default::default() }
    }

    /// Move the passphrases out of the form into one request. A refused request clears nothing.
    fn submit(&mut self, choice: Choice) -> Result<Request, String> {
        let current = matches!(choice, Choice::Start | Choice::Decrypt | Choice::Change);
        let new = matches!(choice, Choice::Create | Choice::Encrypt | Choice::Change);
        if current && self.current.is_empty() {
            return Err("Enter the disk's passphrase.".into());
        }
        if new && (self.new.is_empty() || self.new != self.repeat) {
            return Err("Enter the same new passphrase twice.".into());
        }
        let (old, fresh) = (std::mem::take(&mut self.current), std::mem::take(&mut self.new));
        self.repeat = Default::default();
        Ok(match choice {
            Choice::Start => {
                let (installer, devices) = self.start.take().unwrap_or_default();
                Request::Unlock { installer, devices, passphrase: old, background: self.background }
            }
            Choice::Create => Request::AllocateEncrypted(fresh),
            _ => Request::Encryption { old: current.then_some(old), new: new.then_some(fresh) },
        })
    }

    pub fn show(&mut self, ui: &mut Ui, machine: &Machine, message: &mut String) -> Response {
        heading(ui, &format!("Disk encryption   ·   {}", machine.config.name));
        caption(ui, LIMITS);
        ui.add_space(space(ui).pad.regular);
        let mut result = Response::None;
        if action(ui, "Back", "arrow_left_fixed", Variant::GHOST) {
            result = Response::Back;
        }
        Divider::horizontal().show(ui);
        let mut choice = None;
        // The page's first field takes the keyboard once, and Enter in a field runs the action under it.
        let focus = !ui.is_sizing_pass() && !std::mem::replace(&mut self.focused, true);
        let new_fields = |ui: &mut Ui, form: &mut Self, focus| {
            let new = entry(ui, "New passphrase", &mut form.new, "One line, up to 512 bytes", true, focus);
            entry(ui, "Confirm", &mut form.repeat, "Repeat the new passphrase", true, false) || new
        };
        if self.start.is_some() {
            section(ui, "This disk is encrypted");
            let enter = entry(ui, "Passphrase", &mut self.current, "Needed for this start only", true, focus);
            let label = if self.background { "Start in background" } else { "Start VM" };
            if action(ui, label, "play", Variant::PRIMARY) || enter {
                choice = Some(Choice::Start);
            }
        } else if machine.disk.is_none() {
            section(ui, "Create an encrypted disk");
            let enter = new_fields(ui, self, focus);
            if action(ui, "Create encrypted disk", "drive", Variant::PRIMARY) || enter {
                choice = Some(Choice::Create);
            }
        } else if self.encrypted {
            section(ui, "This disk is encrypted");
            // Enter here runs nothing: this passphrase serves both removing and changing.
            entry(ui, "Passphrase", &mut self.current, "Current passphrase", true, focus);
            if action(ui, "Remove encryption", "warning", Variant::SECONDARY) {
                choice = Some(Choice::Decrypt);
            }
            caption(ui, "Removing encryption writes the disk contents to this computer unencrypted.");
            ui.add_space(space(ui).pad.regular);
            section(ui, "Change passphrase");
            let enter = new_fields(ui, self, false);
            if action(ui, "Change passphrase", "refresh", Variant::SECONDARY) || enter {
                choice = Some(Choice::Change);
            }
            caption(
                ui,
                "Enter the current passphrase above as well. The disk keeps its encryption key. Someone who copied the file earlier and knows the old passphrase can still read that copy.",
            );
        } else {
            section(ui, "This disk is not encrypted");
            let enter = new_fields(ui, self, focus);
            if action(ui, "Encrypt disk", "drive", Variant::PRIMARY) || enter {
                choice = Some(Choice::Encrypt);
            }
            caption(
                ui,
                "Large disks take a few minutes. The disk is replaced only after the encrypted copy is verified.",
            );
        }
        match choice.map(|choice| self.submit(choice)) {
            Some(Ok(request)) => result = Response::Run(request),
            Some(Err(error)) => *message = error,
            None => {}
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::{Choice, Form, Request};

    #[test]
    fn requests_take_the_passphrases_out_of_the_form_and_mismatches_are_refused() {
        let mut form = Form::new(false);
        form.new.push_str("only-a-fixture");
        form.repeat.push_str("another-fixture");
        assert!(form.submit(Choice::Encrypt).is_err());
        *form.repeat = "only-a-fixture".into();
        let Ok(Request::Encryption { old: None, new: Some(new) }) = form.submit(Choice::Encrypt) else {
            panic!("expected an encryption request")
        };
        assert_eq!(*new, "only-a-fixture");
        assert!(form.new.is_empty() && form.repeat.is_empty());

        let mut form = Form::unlock(None, Default::default());
        assert!(form.submit(Choice::Start).is_err());
        form.current.push_str("only-a-fixture");
        assert!(matches!(form.submit(Choice::Start), Ok(Request::Unlock { installer: None, background: false, .. })));
        assert!(form.current.is_empty());
        // A start in the background keeps that choice across the passphrase page.
        let mut form = Form::unlock(None, Default::default());
        form.background = true;
        form.current.push_str("only-a-fixture");
        assert!(matches!(form.submit(Choice::Start), Ok(Request::Unlock { background: true, .. })));
        // Changing needs the current passphrase and a confirmed new one.
        let mut form = Form::new(true);
        form.current.push_str("only-a-fixture");
        assert!(form.submit(Choice::Change).is_err() && !form.current.is_empty());
        assert!(matches!(form.submit(Choice::Decrypt), Ok(Request::Encryption { old: Some(_), new: None })));
    }
}
