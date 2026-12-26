//! Guided setup as every front end runs it: which kind of setup the media takes, the consents
//! each kind needs and whether Windows gets the VirtIO driver disc. A front end gathers the
//! answers in its own way, words a [`Refusal`] in its own terms and shows each [`Report`].
use crate::guided::{self, Account, windows};
use crate::{LiveSession, MachineId, Manager};
use std::path::Path;

/// The answers guided setup takes. The password and the product key are never stored or reported.
pub struct Request<'a> {
    pub iso: &'a Path,
    pub account: Account<'a>,
    /// Consent to an online recipe downloading packages from its distribution's servers.
    pub online: bool,
    /// Windows media: the edition as Setup names it. None lets Setup ask.
    pub edition: Option<&'a str>,
    /// Windows media: None installs without a key.
    pub product_key: Option<&'a str>,
    /// Windows media: the user accepts the Microsoft Software License Terms.
    pub accept_license: bool,
    /// Windows media: the user compared the file's SHA-256 with Microsoft's and trusts it.
    pub unverified_media: bool,
    /// Windows media: leave the VirtIO driver disc out, and with it the guest agent.
    pub no_virtio_drivers: bool,
}

/// Why guided setup did not start, so each front end can name its own flag or argument.
#[derive(Debug, PartialEq, Eq)]
pub enum Refusal {
    /// Windows media BoxCraft cannot verify, and the user has not confirmed it. Show [`windows::UNVERIFIED`] and the digest.
    UnverifiedMedia { sha256: String },
    /// An online recipe, and the user has not agreed to its downloads. Show the notice.
    Online { notice: String },
    /// Windows answers were given for media that is not Windows.
    WindowsOnly,
    /// The engine's own reason, already in words.
    Other(String),
}

impl From<String> for Refusal {
    fn from(reason: String) -> Self {
        Self::Other(reason)
    }
}

/// What guided setup tells the user while it prepares, in order.
#[derive(Debug, PartialEq, Eq)]
pub enum Report<'a> {
    /// What Windows Setup checks and what is fetched, before anything is.
    Notice(&'a str),
    /// The driver disc was left out as asked, and what Windows is without because of it.
    DriversLeftOut(&'static str),
    /// The driver disc is about to be prepared, and may be downloaded. A front end says how to decline it.
    PreparingDrivers,
    /// A step of preparing the driver disc.
    DriverPhase(&'a str),
    /// A step of a recipe's setup.
    Phase(&'a str),
}

/// A started guided setup.
pub struct Started {
    pub session: LiveSession,
    /// The recipe's name, or the kind of Windows media.
    pub recipe: Option<String>,
    /// Windows only: where the VirtIO drivers came from, or None when none were attached.
    pub virtio_drivers: Option<String>,
    pub windows: bool,
    /// A recipe only: how its guest gets the QEMU guest agent, as said before the install started.
    pub guest_agent: Option<String>,
}

impl Manager {
    /// Starts guided setup from `request.iso` onto a new disk of machine `id`: a catalog recipe, or
    /// stock English (United States) Windows 11 media. `report` is called with each step; returning
    /// false cancels before the disk is made where the step allows it.
    pub fn guided_install(
        &mut self,
        id: MachineId,
        request: &Request,
        report: &mut dyn FnMut(Report) -> bool,
    ) -> Result<Started, Refusal> {
        let iso = request.iso;
        let recipe = guided::recipe_for(iso);
        let account = Account { ..request.account };
        if recipe.is_none() && windows::media(iso).is_some() {
            if !request.unverified_media {
                let sha256 = windows::sha256(iso).map_err(|error| error.to_string())?;
                return Err(Refusal::UnverifiedMedia { sha256 });
            }
            let answers = windows::Answers {
                account,
                edition: request.edition,
                product_key: request.product_key,
                accept_license: request.accept_license,
                unverified_media: request.unverified_media,
            };
            let target = self.windows_target(id)?;
            // Refused before the driver disc, which may be a large download.
            self.needs_new_disk(id)?;
            let drivers = !request.no_virtio_drivers;
            windows::validate_answers(&answers, target, drivers)?;
            let bundled = crate::bundled_drivers().is_some();
            report(Report::Notice(&windows::notice(target, drivers.then_some(bundled))));
            if !drivers {
                report(Report::DriversLeftOut(windows::without_drivers(target.media())));
            }
            // The notice has said what is fetched and from where, before anything is.
            let disc = if drivers {
                report(Report::PreparingDrivers);
                let mut last = "";
                Some(self.driver_disc(&mut |phase, _, _| {
                    let go_on = phase == last || report(Report::DriverPhase(phase));
                    last = phase;
                    go_on
                })?)
            } else {
                None
            };
            let session = self.install_windows(id, iso, &answers, disc.as_ref())?;
            return Ok(Started {
                session,
                recipe: Some("Windows 11, unverified media".into()),
                virtio_drivers: disc.as_ref().map(crate::DriverDisc::describe),
                windows: true,
                guest_agent: None,
            });
        }
        if request.edition.is_some()
            || request.product_key.is_some()
            || request.accept_license
            || request.unverified_media
            || request.no_virtio_drivers
        {
            return Err(Refusal::WindowsOnly);
        }
        // An x86-64 image on a Mac, or an Arm64 one on a PC, is refused with the image to use, before
        // anything is said about its install.
        if let Some(refusal) = recipe.and_then(guided::Recipe::host_refusal) {
            return Err(Refusal::Other(refusal));
        }
        if let Some(notice) = recipe.and_then(|recipe| recipe.online_notice()).filter(|_| !request.online) {
            return Err(Refusal::Online { notice });
        }
        let guest_agent = recipe.map(|recipe| recipe.agent_notice());
        if let Some(notice) = &guest_agent {
            report(Report::Notice(notice));
        }
        let mut last = String::new();
        let session = self.install(id, iso, &account, request.online, &mut |phase| {
            if phase == last {
                return true;
            }
            last = phase.to_owned();
            report(Report::Phase(phase))
        })?;
        Ok(Started {
            session,
            recipe: recipe.map(|recipe| recipe.name()),
            virtio_drivers: None,
            windows: false,
            guest_agent,
        })
    }
}
