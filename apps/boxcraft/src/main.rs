#![cfg_attr(target_os = "windows", windows_subsystem = "windows")]

use boxcraft_engine::PreferenceStore;
use boxcraft_ui_egui::{Desktop, NightlyConfig};
use clap::Parser;
use craft_behavior::placement::{Defaults, Placement};
use craft_ui::shell::app::{AppSpec, run};
use std::ffi::OsString;
use std::path::PathBuf;

mod build_channel;
mod build_flavor;
mod launch_profile;
mod nightly_session;
mod profile;
mod profile_root;

// eframe sets the running macOS Dock icon from AppSpec, independently of the bundle icon.
#[cfg(all(target_os = "macos", boxcraft_nightly_v1))]
const APP_ICON: &[u8] = include_bytes!("../../../assets/boxcraft-icon-nightly-macos.png");
#[cfg(all(target_os = "macos", not(boxcraft_nightly_v1)))]
const APP_ICON: &[u8] = include_bytes!("../../../assets/boxcraft-icon-macos.png");
#[cfg(all(not(target_os = "macos"), boxcraft_nightly_v1))]
const APP_ICON: &[u8] = include_bytes!("../../../assets/app-icon/boxcraft-nightly.png");
#[cfg(all(not(target_os = "macos"), not(boxcraft_nightly_v1)))]
const APP_ICON: &[u8] = include_bytes!("../../../assets/boxcraft-icon.png");

#[derive(Parser)]
#[command(version, about = "BoxCraft virtual machine manager")]
struct Args {
    /// Open an alternate machine library.
    #[arg(long)]
    library: Option<PathBuf>,
    /// Run the SSH provider over stdio without opening a window.
    #[arg(long, conflicts_with_all = ["iso", "inspect"])]
    serve_provider: bool,
    /// Allow supported disk start and power operations in provider mode.
    #[arg(long, requires = "serve_provider")]
    allow_provider_power: bool,
    /// Start guided setup from this local ISO. Never starts a VM automatically.
    #[arg(long)]
    iso: Option<PathBuf>,
    /// Preview an OVF or OVA descriptor without importing it.
    #[arg(long, conflicts_with = "iso")]
    inspect: Option<PathBuf>,
}

fn app_identity(nightly: bool) -> (&'static str, &'static str) {
    if nightly { (build_flavor::NIGHTLY_APP_ID, "BoxCraft Nightly") } else { (build_flavor::APP_ID, "BoxCraft") }
}

fn show_startup_refusal(_args: &[OsString], _message: &str) {
    #[cfg(windows)]
    {
        let suppress = std::env::var_os("BOXCRAFT_NO_STARTUP_DIALOG").as_deref() == Some(std::ffi::OsStr::new("1"));
        if launch_profile::is_interactive(_args, suppress) {
            let _ = rfd::MessageDialog::new()
                .set_level(rfd::MessageLevel::Error)
                .set_title("BoxCraft cannot start")
                .set_description(_message)
                .set_buttons(rfd::MessageButtons::Ok)
                .show();
        }
    }
}

fn parse_app_args(launch: &launch_profile::Launch) -> Result<Args, String> {
    if launch.has_launcher_separator()
        && launch.passthrough_args.iter().take_while(|arg| *arg != "--").any(|arg| arg == "--version" || arg == "-V")
    {
        return Err("BoxCraft Nightly does not accept file arguments named --version or -V".into());
    }
    Ok(Args::parse_from(std::iter::once(OsString::from("boxcraft")).chain(launch.passthrough_args.iter().cloned())))
}

fn start_maximized(spec: &AppSpec) {
    // The shared shell reads the "main" placement before it creates the window.
    // Keep its normal size for Restore, while overriding any saved window mode.
    let mut store = spec.placement.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut root = store.get("main").unwrap_or_else(|| Placement::new(spec.defaults.size, 1.));
    root.maximized = true;
    root.fullscreen = false;
    store.set("main", &root);
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    boxcraft_engine::init_sandbox_trampoline();
    let argv: Vec<OsString> = std::env::args_os().skip(1).collect();
    // Plain `--version` / `-V` are answered before profile preparation, updates, or any window.
    if build_flavor::version_query(&argv) {
        println!(
            "{}",
            build_flavor::version_line(
                build_flavor::COMPILED,
                build_flavor::STABLE_VERSION_LINE,
                build_flavor::VERSION,
            )
        );
        return Ok(());
    }
    // The update helper starts stable binaries again after an update. Nightly never runs it.
    if build_flavor::COMPILED == build_flavor::BuildFlavor::Stable
        && let Some(done) = boxcraft_ui_egui::finish_update(&argv)
    {
        return done.map_err(Into::into);
    }

    let raw_argv = argv.clone();
    let launch = match launch_profile::prepare_launch(build_flavor::COMPILED, argv) {
        Ok(launch) => launch,
        Err(error) => {
            let message = launch_profile::failure_message(&error);
            eprintln!("BoxCraft launch profile: {message}");
            show_startup_refusal(&raw_argv, &message);
            return Err(error.into());
        }
    };
    if launch.is_version_query() {
        println!(
            "{}",
            build_flavor::version_line(
                build_flavor::COMPILED,
                build_flavor::STABLE_VERSION_LINE,
                build_flavor::VERSION,
            )
        );
        return Ok(());
    }

    let args = parse_app_args(&launch)?;

    if let Some(root) = launch.profile.root().map(PathBuf::from) {
        let forbidden_roots = profile_root::forbidden_stable_roots();
        if let Some(ref library) = args.library
            && let Err(reason) = profile_root::check_library_path(library, &forbidden_roots)
        {
            eprintln!("{reason}");
            show_startup_refusal(&raw_argv, &reason);
            return Err(reason.into());
        }
        if args.serve_provider {
            let preferred = PreferenceStore::read_at(&root).0;
            let library = if let Some(library) = args.library {
                library
            } else if let Some(library) = preferred.library() {
                if let Err(reason) = profile_root::check_library_path(&library, &forbidden_roots) {
                    eprintln!("{reason}");
                    return Err(reason.into());
                }
                library
            } else {
                profile::default_library(&root)
            };
            return boxcraft_provider::serve(Some(library), args.allow_provider_power);
        }

        let preferences = PreferenceStore::open_at(&root);
        let default_lib = profile::default_library(&root);
        let (manager, note) = match boxcraft_ui_egui::open_library_for_profile(
            args.library,
            preferences.get(),
            Some(default_lib),
            &forbidden_roots,
        ) {
            Ok(opened) => opened,
            Err(error) => {
                let message = error.to_string();
                eprintln!("{message}");
                show_startup_refusal(&raw_argv, &message);
                return Err(error.into());
            }
        };

        let mut session = nightly_session::shared();
        let mut previous_unclean = false;
        match nightly_session::Session::begin_with_health(
            Some(&root),
            build_flavor::VERSION,
            option_env!("BOXCRAFT_NIGHTLY_COMMIT"),
        ) {
            Ok((watch, unavailable)) => {
                previous_unclean = watch.as_ref().is_some_and(nightly_session::Session::previous_unclean);
                if unavailable {
                    eprintln!("Another BoxCraft Nightly holds this profile's session record.");
                }
                session = nightly_session::shared_with(watch);
            }
            Err(error) => {
                eprintln!("Nightly session state unavailable: {error}");
            }
        }

        let (app_id, app_title) = app_identity(true);
        let spec = AppSpec::new(app_id, app_title, Defaults::new([1000., 700.], [790., 520.])).icon(APP_ICON);
        start_maximized(&spec);
        let nightly = NightlyConfig {
            profile_root: root,
            version: build_flavor::VERSION.to_owned(),
            previous_unclean,
            forbidden_roots,
        };
        let exit_session = session.clone();
        let result = run(spec, move |ctx| {
            let mut desktop = Desktop::with_profile(ctx, manager, args.iso, preferences, note, Some(nightly));
            if let Some(path) = args.inspect {
                desktop.preview_appliance(path);
            }
            desktop
        });
        nightly_session::finish_once(&exit_session, previous_unclean);
        result?;
        return Ok(());
    }

    if args.serve_provider {
        // As the CLI: the library chosen in the preferences unless one is named. Nothing is written.
        let library = args.library.or_else(|| PreferenceStore::read().0.library());
        return boxcraft_provider::serve(library, args.allow_provider_power);
    }
    let preferences = PreferenceStore::open();
    let (manager, note) = boxcraft_ui_egui::open_library(args.library, preferences.get())?;
    let (app_id, app_title) = app_identity(false);
    let spec = AppSpec::new(app_id, app_title, Defaults::new([1000., 700.], [790., 520.])).icon(APP_ICON);
    start_maximized(&spec);
    run(spec, move |ctx| {
        let mut desktop = Desktop::with_preferences(ctx, manager, args.iso, preferences, note)
            .with_display_version(build_flavor::DISPLAY_VERSION);
        if let Some(path) = args.inspect {
            desktop.preview_appliance(path);
        }
        desktop
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use craft_ui::shell::app::native_options;

    #[test]
    fn starts_maximized_without_replacing_the_normal_window_size() {
        let spec = AppSpec::new("ai.storyteller.boxcraft.test", "BoxCraft", Defaults::new([1000., 700.], [790., 520.]));
        start_maximized(&spec);
        let first = native_options(&spec).viewport;
        assert_eq!(first.maximized, Some(true));
        assert_eq!(first.fullscreen, Some(false));
        assert_eq!(first.inner_size.map(|size| [size.x, size.y]), Some([1000., 700.]));

        let mut saved = Placement::new([850., 550.], 1.);
        saved.fullscreen = true;
        spec.placement.lock().unwrap().set("main", &saved);
        start_maximized(&spec);
        let restored = native_options(&spec).viewport;
        assert_eq!(restored.maximized, Some(true));
        assert_eq!(restored.fullscreen, Some(false));
        assert_eq!(restored.inner_size.map(|size| [size.x, size.y]), Some([850., 550.]));
    }

    #[test]
    fn nightly_identity_differs_from_stable_without_breaking_stable() {
        assert_eq!(app_identity(false), ("ai.storyteller.boxcraft", "BoxCraft"));
        assert_eq!(app_identity(true), ("ai.storyteller.boxcraft.nightly", "BoxCraft Nightly"));
    }

    #[test]
    fn nightly_launcher_round_trip_parses_boxcraft_options_and_rejects_version_after_separator() {
        let root = if cfg!(windows) { r"C:\nightly-data\profiles\boxcraft" } else { "/nightly-data/profiles/boxcraft" };
        let argv =
            craft_nightly::launch_arguments(std::path::Path::new(root), &["--iso".into(), "/tmp/alpine.iso".into()]);
        let launch = launch_profile::parse_startup(build_flavor::BuildFlavor::NightlyV1, argv).unwrap();
        let parsed = parse_app_args(&launch).unwrap();
        assert_eq!(parsed.iso, Some(PathBuf::from("/tmp/alpine.iso")));

        let after_sep = craft_nightly::launch_arguments(std::path::Path::new(root), &["--version".into()]);
        let launch = launch_profile::parse_startup(build_flavor::BuildFlavor::NightlyV1, after_sep).unwrap();
        assert!(!launch.is_version_query());
        assert!(parse_app_args(&launch).is_err());
    }
}
