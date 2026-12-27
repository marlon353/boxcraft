mod storage;
use boxcraft_engine::{Architecture, Definition, Firmware, Manager, plan_install};
use std::fs;

fn sample(name: &str) -> Definition {
    Definition { name: name.into(), ..Definition::default() }
}

#[test]
fn validates_then_commits_and_refuses_a_stale_change_to_the_same_machine() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("nested/library.json");
    let open = || Manager::open(Some(path.clone())).unwrap();
    let mut desktop = open();
    let mut cli = open();
    let id = desktop.create(sample("Lab")).unwrap();
    let before = fs::read(&path).unwrap();
    // A stale writer's new machine is added to what is on disk, unless the other writer took its name.
    assert!(cli.create(sample("lab")).is_err());
    assert_eq!(fs::read(&path).unwrap(), before);
    assert!(desktop.create(sample("lab")).is_err());
    for invalid in [
        sample(" "),
        sample("a\nb"),
        Definition { cpus: 0, ..sample("bad") },
        Definition { disk_gib: 0, ..sample("bad") },
        Definition { memory_mib: u32::MAX, ..sample("bad") },
    ] {
        assert!(desktop.update(id, invalid).is_err());
    }
    assert_eq!(desktop.get(id).unwrap().config.name, "Lab");
    assert_eq!(fs::read(&path).unwrap(), before);
    cli.reload().unwrap();
    cli.update(id, sample("Renamed")).unwrap();
    assert!(desktop.remove(id).is_err());
    assert_eq!(open().get(id).unwrap().config.name, "Renamed");
    cli.remove(id).unwrap();
    assert!(open().machines().is_empty());
}

#[test]
fn damaged_or_newer_inventory_is_preserved() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("library.json");
    let mut desktop = Manager::open(Some(path.clone())).unwrap();
    for contents in [
        r#"{"version":3,"library":{"machines":[]}}"#,
        "broken",
        r#"{"version":1,"library":{"machines":[],"unknown":1}}"#,
    ] {
        fs::write(&path, contents).unwrap();
        assert!(desktop.reload().is_err());
        assert!(desktop.create(sample("test")).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), contents);
    }
}

#[test]
fn iso_label_takes_priority_and_setup_never_modifies_the_image() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("debian-amd64.iso");
    let mut image = vec![0; 18 * 2048];
    let descriptor = &mut image[16 * 2048..];
    descriptor[..7].copy_from_slice(b"\x01CD001\x01");
    descriptor[40..50].copy_from_slice(b"Fedora-ISO");
    fs::write(&path, &image).unwrap();
    let plan = plan_install(&path).unwrap();
    assert_eq!(plan.config.guest, "Fedora");
    assert_eq!(plan.architecture, Some("x86_64"));
    assert_eq!(fs::read(&path).unwrap(), image);
    let renamed = dir.path().join("debian-arm64.iso");
    image[16 * 2048 + 50..16 * 2048 + 56].copy_from_slice(b"-amd64");
    fs::write(&renamed, &image).unwrap();
    let plan = plan_install(&renamed).unwrap();
    assert_eq!(plan.config.guest, "Fedora");
    assert_eq!(plan.architecture, Some("x86_64"));
    fs::write(&path, []).unwrap();
    assert_eq!(plan_install(&path).unwrap().config.guest, "Debian");
}

#[test]
fn profiles_include_manual_fallback_and_windows_firmware_warning() {
    let dir = tempfile::tempdir().unwrap();
    let plan = |name: &str| {
        let path = dir.path().join(name);
        fs::write(&path, []).unwrap();
        plan_install(&path).unwrap()
    };
    let server = plan("ubuntu-24.04.5-live-server-amd64.iso").config;
    assert_eq!(server.guest, "Ubuntu Server");
    assert_eq!((server.cpus, server.memory_mib, server.disk_gib), (2, 4096, 30));
    let unknown = plan("unknown.iso").config;
    assert_eq!((unknown.cpus, unknown.memory_mib, unknown.disk_gib), (1, 2048, 30));
    let windows = plan("Win11_English_x64.iso");
    let alpine = plan("alpine-standard-aarch64.iso");
    assert!(windows.guidance.contains("TPM"));
    assert!(windows.config.memory_mib > alpine.config.memory_mib);
    assert_eq!(alpine.architecture, Some("aarch64"));
    assert!(plan("unknown.iso").config.name.is_empty());

    // Common x86-64 spellings ("x86-64", "64bit", "64-bit") resolve to x86_64 without overriding Arm64 or 32-bit x86.
    for (name, expected_arch, expected_cfg) in [
        ("linuxmint-22.2-cinnamon-64bit.iso", Some("x86_64"), Architecture::X86_64),
        ("Fedora-Workstation-Live-43-1.6.x86-64.iso", Some("x86_64"), Architecture::X86_64),
        ("ubuntu-arm64-64bit.iso", Some("aarch64"), Architecture::Aarch64),
        ("debian-aarch64-64-bit.iso", Some("aarch64"), Architecture::Aarch64),
        ("debian-12-i386.iso", Some("x86"), Architecture::X86),
        ("debian-12-i686.iso", Some("x86"), Architecture::X86),
        ("debian-i386-64bit-host.iso", Some("x86"), Architecture::X86),
        ("linux-32bit.iso", Some("x86"), Architecture::X86),
        ("linux-32bit-64-bit.iso", Some("x86"), Architecture::X86),
        ("riscv-64bit.iso", None, Architecture::Native),
    ] {
        let p = plan(name);
        assert_eq!(p.architecture, expected_arch, "{name}");
        assert_eq!(p.config.architecture, expected_cfg, "{name}");
    }

    // Volume label spelling "64-bit" (as on Linux Mint media) also plans x86_64 when the file is renamed.
    let mint_renamed = dir.path().join("install.iso");
    let mut image = vec![0; 18 * 2048];
    let descriptor = &mut image[16 * 2048..];
    descriptor[..7].copy_from_slice(b"\x01CD001\x01");
    let label = b"Linux Mint 22.2 Cinnamon 64-bit";
    descriptor[40..40 + label.len()].copy_from_slice(label);
    fs::write(&mint_renamed, &image).unwrap();
    let mint_plan = plan_install(&mint_renamed).unwrap();
    assert_eq!(mint_plan.architecture, Some("x86_64"));
    assert_eq!(mint_plan.config.architecture, Architecture::X86_64);
    assert_eq!(mint_plan.config.guest, "Linux Mint");
}

#[test]
fn every_catalog_image_is_recognised_under_its_own_name_and_openbsd_by_its_label() {
    let dir = tempfile::tempdir().unwrap();
    for image in boxcraft_engine::catalog::IMAGES {
        let path = dir.path().join(image.filename);
        fs::write(&path, []).unwrap();
        let plan = plan_install(&path).unwrap();
        assert_ne!(plan.config.guest, "Other", "{}", image.id);
        assert!(!plan.config.name.is_empty() && !plan.source.starts_with("Not recognised"), "{}", image.id);
        // A filename that names no architecture may leave it open, but must not suggest the wrong one.
        assert!(plan.architecture.is_none() || plan.config.architecture == image.arch, "{}", image.id);
    }
    let kde_rolling = dir.path().join("kde-linux_202612250254.iso");
    fs::write(&kde_rolling, []).unwrap();
    assert_eq!(plan_install(&kde_rolling).unwrap().config.guest, "KDE Linux");
    // The OpenBSD discs name the system and the architecture in the label, so a renamed copy is still known.
    for (label, architecture) in [
        (&b"OpenBSD/arm64   8.0 Install CD"[..], Architecture::Aarch64),
        (b"OpenBSD/amd64   8.0 Install CD", Architecture::X86_64),
    ] {
        let path = dir.path().join("install.iso");
        let mut image = vec![0; 18 * 2048];
        let descriptor = &mut image[16 * 2048..];
        descriptor[..7].copy_from_slice(b"\x01CD001\x01");
        descriptor[40..40 + label.len()].copy_from_slice(label);
        fs::write(&path, &image).unwrap();
        let plan = plan_install(&path).unwrap();
        assert_eq!((plan.config.guest.as_str(), plan.source), ("OpenBSD", "Recognised from its volume label"));
        assert_eq!(plan.config.architecture, architecture);
        assert!(!plan.config.name.is_empty());
        plan.config.validate().unwrap();
    }
}

#[test]
fn android_pc_images_keep_architecture_and_manual_install_guidance() {
    let dir = tempfile::tempdir().unwrap();
    for (filename, label, arch) in [
        ("android-x86-9.0-r2.iso", "Android-x86", Architecture::X86),
        ("android-x86_64-9.0-r2.iso", "Android-x86", Architecture::X86_64),
        ("Bliss-v14.10.3-x86_64-OFFICIAL-foss-20240911.iso", "BlissOS", Architecture::X86_64),
        ("android-arm64.iso", "Android", Architecture::Aarch64),
    ] {
        let path = dir.path().join(filename);
        let mut image = vec![0; 18 * 2048];
        let descriptor = &mut image[16 * 2048..];
        descriptor[..7].copy_from_slice(b"\x01CD001\x01");
        descriptor[40..40 + label.len()].copy_from_slice(label.as_bytes());
        fs::write(&path, &image).unwrap();
        let plan = plan_install(&path).unwrap();
        assert_eq!(plan.config.guest, "Android");
        assert_eq!(plan.config.architecture, arch);
        assert!(!plan.config.tpm && plan.config.secure_boot.is_off());
        if arch == Architecture::Aarch64 {
            assert!(plan.guidance.contains("not been qualified"));
        } else {
            assert!(plan.guidance.contains("Install manually"));
        }
        assert_eq!(plan.config.firmware == Firmware::Bios, arch != Architecture::Aarch64);
        if arch != Architecture::Aarch64 {
            assert_eq!(plan.config.display, boxcraft_engine::DisplayAdapter::Vga);
        }
        plan.config.validate().unwrap();
        assert_eq!(fs::read(path).unwrap(), image);
    }
}

#[test]
fn windows_arm_and_tiny11_keep_windows_installation_guidance() {
    let dir = tempfile::tempdir().unwrap();
    for (filename, architecture) in [
        ("Win11_25H2_English_Arm64.iso", Architecture::Aarch64),
        ("tiny11-arm64.iso", Architecture::Aarch64),
        ("tiny11-x64.iso", Architecture::X86_64),
    ] {
        let path = dir.path().join(filename);
        fs::write(&path, []).unwrap();
        let plan = plan_install(&path).unwrap();
        assert_eq!(plan.config.guest, "Windows 11");
        assert_eq!(plan.config.architecture, architecture);
        // A Linux x86-64 host has the guided install for 64-bit x86 media. It suggests UEFI with Secure Boot
        // and the TPM when this computer has the firmware and swtpm, and BIOS otherwise. An Apple silicon Mac
        // has it for Arm64 media, with the Secure Boot check skipped, and suggests the TPM when QEMU can run
        // that disk here and swtpm was found. Without swtpm it says what to install.
        let guided = cfg!(all(target_os = "linux", target_arch = "x86_64")) && architecture == Architecture::X86_64;
        let mac = cfg!(all(target_os = "macos", target_arch = "aarch64"));
        let mac_guided = mac && architecture == Architecture::Aarch64;
        let qemu_arm = mac_guided
            && boxcraft_engine::disk_engines(&plan.config)
                .iter()
                .any(|offer| offer.engine == boxcraft_engine::DiskEngine::Qemu && offer.firmware.is_ok());
        let secure = !plan.config.secure_boot.is_off();
        assert!(!secure || ((guided || mac_guided) && plan.config.tpm));
        if mac_guided {
            let swtpm = boxcraft_engine::swtpm().is_ok();
            // Secure Boot only with the TPM, and only where an Arm Secure Boot build is installed.
            let arm_secure = [boxcraft_engine::SecureBoot::Enforcing, boxcraft_engine::SecureBoot::Capable]
                .into_iter()
                .any(|mode| boxcraft_engine::secure_boot_available(mode, Architecture::Aarch64).is_ok());
            assert_eq!(secure, plan.config.tpm && arm_secure);
            assert_eq!(plan.config.tpm, qemu_arm && swtpm);
            assert_eq!(plan.guidance.contains("brew install swtpm"), !swtpm);
            assert_eq!(plan.guidance.contains("add a TPM, served by swtpm"), plan.config.tpm);
        } else {
            assert_eq!(plan.config.tpm, secure);
        }
        assert_eq!(plan.config.firmware, if guided && !secure { Firmware::Bios } else { Firmware::Uefi });
        assert!(plan.guidance.contains("Secure Boot and TPM 2.0"));
        // The plan never says Windows 11 cannot be installed where `install` would install this media, and
        // where it cannot it names the media this computer does take, when there is one.
        let other_media = (mac && !mac_guided) || (cfg!(all(target_os = "linux", target_arch = "x86_64")) && !guided);
        assert_eq!(plan.guidance.contains("cannot install Windows 11"), !guided && !mac_guided && !other_media);
        assert_eq!(plan.guidance.contains("media only"), other_media);
        assert_eq!(plan.guidance.contains("or boxcraft-cli install) can install"), mac_guided);
        assert_eq!(plan.guidance.contains("skip the Secure Boot check"), mac_guided && !secure);
        assert_eq!(plan.guidance.contains("guided setup can install"), guided && !secure);
        assert_eq!(plan.guidance.contains("Windows Setup runs its own checks"), secure);
        assert_eq!(plan.guidance.contains("skips none of Setup's checks"), mac_guided && secure);
        plan.config.validate().unwrap();
    }
    let path = dir.path().join("Win11_English_x64.iso");
    let mut image = vec![0; 18 * 2048];
    let descriptor = &mut image[16 * 2048..];
    descriptor[..7].copy_from_slice(b"\x01CD001\x01");
    let volume = b"CCCOMA_A64FRE_EN-US_DV9";
    descriptor[40..40 + volume.len()].copy_from_slice(volume);
    fs::write(&path, &image).unwrap();
    let plan = plan_install(&path).unwrap();
    assert_eq!(plan.config.architecture, Architecture::Aarch64);
    assert_eq!(plan.config.guest, "Windows 11");
    // The volume label decides, not the filename: only an Apple silicon Mac installs this Arm64 image.
    let mac = cfg!(all(target_os = "macos", target_arch = "aarch64"));
    let qemu_arm = mac
        && boxcraft_engine::disk_engines(&plan.config)
            .iter()
            .any(|offer| offer.engine == boxcraft_engine::DiskEngine::Qemu && offer.firmware.is_ok());
    assert_eq!(plan.guidance.contains("or boxcraft-cli install) can install"), mac);
    assert!(!plan.guidance.contains("guided setup can install"));
    assert_eq!(plan.config.tpm, qemu_arm && boxcraft_engine::tpm_for(&plan.config).is_ok());
    assert_eq!(fs::read(&path).unwrap(), image);

    let path = dir.path().join("tiny11-x86.iso");
    fs::write(&path, []).unwrap();
    let plan = plan_install(&path).unwrap();
    // 32-bit media is told it needs a 64-bit installer, and its plan can still be saved as proposed.
    assert!(plan.guidance.contains("requires a 64-bit installer"));
    plan.config.check_firmware().unwrap();
}

#[test]
fn blank_and_unknown_installers_use_boxes_defaults_with_editable_storage() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("unknown.iso");
    fs::write(&path, []).unwrap();
    for config in [Definition::default(), plan_install(&path).unwrap().config] {
        assert_eq!((config.cpus, config.memory_mib, config.disk_gib), (1, 2048, 30));
        Definition { name: "Tiny".into(), disk_gib: 8, ..config }.validate().unwrap();
    }
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[test]
fn an_online_recipe_needs_explicit_consent_before_anything_is_read_or_created() {
    use boxcraft_engine::guided;
    let dir = tempfile::tempdir().unwrap();
    let mut manager = Manager::open(Some(dir.path().join("lab.json"))).unwrap();
    let id = manager.create(sample("Lab")).unwrap();
    let account = guided::Account { user: "tester", hostname: "lab", password: "memory-only test!" };
    // An online recipe for another architecture is refused here before any consent, with the image to use.
    for recipe in guided::RECIPES.iter().filter(|recipe| recipe.online.is_some() && recipe.host_refusal().is_none()) {
        let image = boxcraft_engine::catalog::IMAGES.iter().find(|image| image.id == recipe.image).unwrap();
        // A sparse file of the right size is only a candidate. Nothing may read it before consent.
        let iso = dir.path().join("candidate.iso");
        fs::File::create(&iso).unwrap().set_len(image.iso_size).unwrap();
        let error = manager.install(id, &iso, &account, false, &mut |_| panic!("must not start")).err().unwrap();
        assert!(error.contains(&recipe.online_notice().unwrap()) && error.contains("Confirm"), "{error}");
        assert!(manager.get(id).unwrap().disk.is_none());
        fs::remove_file(iso).unwrap();
    }
}

#[test]
fn guided_setup_asks_for_each_consent_before_anything_is_reported_or_created() {
    use boxcraft_engine::install::{Refusal, Request};
    let dir = tempfile::tempdir().unwrap();
    let mut manager = Manager::open(Some(dir.path().join("lab.json"))).unwrap();
    let id = manager.create(sample("Lab")).unwrap();
    let account = boxcraft_engine::guided::Account { user: "tester", hostname: "lab", password: "memory-only test!" };
    let request = |iso| Request {
        iso,
        account: boxcraft_engine::guided::Account { ..account },
        online: false,
        edition: None,
        product_key: None,
        accept_license: false,
        unverified_media: false,
        no_virtio_drivers: false,
    };
    let iso = dir.path().join("candidate.iso");
    // A recipe this computer cannot run is refused before any consent is asked or notice shown,
    // with the image of the same system it takes.
    for recipe in boxcraft_engine::guided::RECIPES {
        let Some(why) = recipe.host_refusal() else { continue };
        fs::File::create(&iso).unwrap().set_len(recipe.media().unwrap().iso_size).unwrap();
        let refused = manager.guided_install(id, &request(&iso), &mut |_| panic!("must not start")).err().unwrap();
        assert_eq!(refused, Refusal::Other(why));
    }
    let runs_here = |recipe: &&&boxcraft_engine::guided::Recipe| recipe.host_refusal().is_none();
    for recipe in boxcraft_engine::guided::RECIPES.iter().filter(|recipe| recipe.online.is_some()).filter(runs_here) {
        let image = boxcraft_engine::catalog::IMAGES.iter().find(|image| image.id == recipe.image).unwrap();
        fs::File::create(&iso).unwrap().set_len(image.iso_size).unwrap();
        let refused = manager.guided_install(id, &request(&iso), &mut |_| panic!("must not start")).err().unwrap();
        assert_eq!(refused, Refusal::Online { notice: recipe.online_notice().unwrap() });
        // Answers only Windows media takes are refused for a recipe, whatever else was agreed.
        for windows in [
            Request { online: true, accept_license: true, ..request(&iso) },
            Request { online: true, product_key: Some("not a key"), ..request(&iso) },
            Request { online: true, no_virtio_drivers: true, ..request(&iso) },
        ] {
            let refused = manager.guided_install(id, &windows, &mut |_| panic!("must not start")).err().unwrap();
            assert_eq!(refused, Refusal::WindowsOnly);
        }
    }
    assert!(manager.get(id).unwrap().disk.is_none());
}

/// Opt-in tool for hosts without a screen: types the text of the file BOXCRAFT_TYPE_FILE into the running guest
/// BOXCRAFT_TYPE_ID of the library BOXCRAFT_TYPE_LIBRARY, through the console and the key mapping the desktop's paste uses.
#[cfg(qemu_host)]
#[test]
#[ignore = "types into a running guest named by BOXCRAFT_TYPE_LIBRARY, BOXCRAFT_TYPE_ID and BOXCRAFT_TYPE_FILE"]
fn type_text_into_a_running_guest() {
    let var = |name: &str| std::env::var(name).unwrap_or_else(|_| panic!("set {name}"));
    let manager = Manager::open(Some(var("BOXCRAFT_TYPE_LIBRARY").into())).unwrap();
    let session = manager.reconnect(var("BOXCRAFT_TYPE_ID").parse().unwrap()).unwrap();
    let console = session.console().expect("a console");
    let text = fs::read_to_string(var("BOXCRAFT_TYPE_FILE")).unwrap();
    for (key, down) in boxcraft_engine::typed_keys(&text).unwrap() {
        console.send(boxcraft_engine::Control::Key(key, down)).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(30));
    }
    // The console sends keys from its own thread. Give it time before the session closes.
    std::thread::sleep(std::time::Duration::from_secs(1));
}

#[test]
fn a_setting_a_disk_start_refuses_here_is_refused_when_saved_and_one_saved_before_keeps_other_edits() {
    use boxcraft_engine::Serial;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("library.json");
    let mut manager = Manager::open(Some(path.clone())).unwrap();
    let id = manager.create(sample("Lab")).unwrap();
    // QEMU has the memory balloon and packet delay for a disk guest on Linux only so far,
    // while sound and the serial port also work on a Mac.
    let refuses = manager.runs_on_qemu(id) && !cfg!(target_os = "linux");
    let balloon_cfg = |name: &str| Definition { balloon: true, ..sample(name) };
    let names = |refused: String, what: &str| assert!(refused.starts_with(what), "{refused}");

    let created = manager.create(balloon_cfg("Other"));
    assert_eq!(created.is_err(), refuses);
    let edited = manager.update(id, balloon_cfg("Lab"));
    assert_eq!(edited.is_err(), refuses);
    let mut raw: serde_json::Value = serde_json::from_str(&manager.raw_config(id).unwrap()).unwrap();
    raw["config"]["network_delay_ms"] = 20.into();
    let raw = manager.check_raw_config(id, &raw.to_string());
    assert_eq!(raw.is_err(), refuses);
    if refuses {
        names(created.unwrap_err().to_string(), "The memory balloon for a QEMU disk guest");
        names(edited.unwrap_err().to_string(), "The memory balloon for a QEMU disk guest");
        let raw = raw.unwrap_err();
        assert_eq!(raw.setting.as_deref(), Some("config.network_delay_ms"));
        names(raw.message, "A network delay for a QEMU disk guest");
        assert!(!manager.get(id).unwrap().config.balloon);
    }

    // A library saved with the balloon on, elsewhere or before this check, still opens, lists and takes other
    // edits. Adding another setting a start refuses here is still refused.
    let mut saved: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let at = manager.machines().iter().position(|machine| machine.id == id).unwrap();
    saved["library"]["machines"][at]["config"]["balloon"] = true.into();
    fs::write(&path, saved.to_string()).unwrap();
    manager.reload().unwrap();
    assert!(manager.get(id).unwrap().config.balloon);
    manager.update(id, balloon_cfg("Renamed")).unwrap();
    assert_eq!(manager.get(id).unwrap().config.name, "Renamed");
    let delayed = manager.update(id, Definition { network_delay_ms: 20, ..balloon_cfg("Renamed") });
    assert_eq!(delayed.is_err(), refuses);
    // A Mac gives a QEMU disk guest sound and a serial port as Linux does, so both are saved there.
    let sound = manager.update(id, Definition { sound: true, ..balloon_cfg("Renamed") });
    assert_eq!(sound.is_err(), refuses && !cfg!(target_os = "macos"), "{sound:?}");
    let serial = manager.update(id, Definition { serial: Serial::Log, ..balloon_cfg("Renamed") });
    assert_eq!(serial.is_err(), refuses && !cfg!(target_os = "macos"), "{serial:?}");
}

#[test]
fn virtual_cpus_past_the_host_count_are_refused_on_create_and_edit_and_kept_when_already_saved() {
    let Some(host) =
        boxcraft_engine::Host::probe().parallelism.and_then(|n| u16::try_from(n).ok()).filter(|&n| n < 1024)
    else {
        return;
    };
    let (dir, over) = (tempfile::tempdir().unwrap(), host + 1);
    let path = dir.path().join("library.json");
    let mut manager = Manager::open(Some(path.clone())).unwrap();
    let names = |refused: String| {
        assert!(refused.contains(&format!("has {host} CPU")) && refused.contains(&format!("not {over}")), "{refused}");
    };
    names(manager.create(Definition { cpus: over, ..sample("Big") }).unwrap_err().to_string());
    assert!(manager.machines().is_empty());
    let id = manager.create(Definition { cpus: host, ..sample("Lab") }).unwrap();
    names(manager.update(id, Definition { cpus: over, ..sample("Lab") }).unwrap_err().to_string());
    let raw = manager.raw_config(id).unwrap();
    let edited = raw.replacen(&format!("\"cpus\": {host}"), &format!("\"cpus\": {over}"), 1);
    let refusal = manager.check_raw_config(id, &edited).unwrap_err();
    assert_eq!(refusal.setting.as_deref(), Some("config.cpus"));
    names(refusal.message);
    assert_eq!(manager.get(id).unwrap().config.cpus, host);

    // A library from a computer with more CPUs still opens, lists and takes other edits.
    let mut saved: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    saved["library"]["machines"][0]["config"]["cpus"] = over.into();
    fs::write(&path, saved.to_string()).unwrap();
    manager.reload().unwrap();
    assert_eq!(manager.get(id).unwrap().config.cpus, over);
    manager.update(id, Definition { cpus: over, ..sample("Renamed") }).unwrap();
    assert_eq!(manager.get(id).unwrap().config.name, "Renamed");
    manager.update(id, Definition { cpus: host, ..sample("Renamed") }).unwrap();
}

#[test]
fn memory_past_what_the_host_has_is_refused_on_create_and_edit_and_kept_when_already_saved() {
    let total = boxcraft_engine::host_memory().total_mib.and_then(|mib| u32::try_from(mib).ok());
    let Some(total) = total.filter(|&mib| mib < 16_777_216) else {
        return;
    };
    let (dir, over) = (tempfile::tempdir().unwrap(), total + 1);
    let path = dir.path().join("library.json");
    let mut manager = Manager::open(Some(path.clone())).unwrap();
    let names = |refused: String| {
        assert!(refused.contains(&format!("has {total} MiB")) && refused.contains(&format!("not {over}")), "{refused}");
    };
    names(manager.create(Definition { memory_mib: over, ..sample("Big") }).unwrap_err().to_string());
    assert!(manager.machines().is_empty());
    let id = manager.create(Definition { memory_mib: total, ..sample("Lab") }).unwrap();
    names(manager.update(id, Definition { memory_mib: over, ..sample("Lab") }).unwrap_err().to_string());
    let mut edited: serde_json::Value = serde_json::from_str(&manager.raw_config(id).unwrap()).unwrap();
    edited["config"]["memory_mib"] = over.into();
    let refusal = manager.check_raw_config(id, &edited.to_string()).unwrap_err();
    assert_eq!(refusal.setting.as_deref(), Some("config.memory_mib"));
    names(refusal.message);
    assert_eq!(manager.get(id).unwrap().config.memory_mib, total);

    // A library from a computer with more memory still opens, lists and takes other edits.
    let mut saved: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    saved["library"]["machines"][0]["config"]["memory_mib"] = over.into();
    fs::write(&path, saved.to_string()).unwrap();
    manager.reload().unwrap();
    assert_eq!(manager.get(id).unwrap().config.memory_mib, over);
    manager.update(id, Definition { memory_mib: over, ..sample("Renamed") }).unwrap();
    assert_eq!(manager.get(id).unwrap().config.name, "Renamed");
    manager.update(id, Definition { memory_mib: total, ..sample("Renamed") }).unwrap();
}

#[test]
fn arm64_with_bios_is_refused_when_made_or_edited_yet_a_saved_one_still_opens() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("library.json");
    let mut manager = Manager::open(Some(path.clone())).unwrap();
    let with = |name: &str, architecture, firmware| Definition { architecture, firmware, ..sample(name) };
    let refused = manager.create(with("Arm", Architecture::Aarch64, Firmware::Bios)).unwrap_err().to_string();
    assert!(refused.contains("Arm64") && refused.contains("UEFI"), "{refused}");
    assert!(manager.machines().is_empty());
    // Native is whatever this computer is, so it is refused exactly where it means Arm64.
    let native = manager.create(with("Native", Architecture::Native, Firmware::Bios));
    assert_eq!(native.is_err(), Architecture::Native.resolved() == Architecture::Aarch64);
    manager.create(with("PC", Architecture::X86_64, Firmware::Bios)).unwrap();
    // 32-bit x86 has no UEFI disk profile, so it is refused the same way and its machine never lacks a disk.
    let refused = manager.create(with("Old PC", Architecture::X86, Firmware::Uefi)).unwrap_err().to_string();
    assert!(refused.contains("32-bit") && refused.contains("BIOS"), "{refused}");
    let old = manager.create(with("Old PC", Architecture::X86, Firmware::Auto)).unwrap();
    assert!(manager.update(old, with("Old PC", Architecture::X86, Firmware::Uefi)).is_err());
    let id = manager.create(with("Arm", Architecture::Aarch64, Firmware::Auto)).unwrap();
    assert!(manager.update(id, with("Arm", Architecture::Aarch64, Firmware::Bios)).is_err());
    let json = serde_json::to_string(manager.get(id).unwrap()).unwrap().replace("\"auto\"", "\"bios\"");
    let refusal = manager.check_raw_config(id, &json).unwrap_err();
    assert_eq!(refusal.setting.as_deref(), Some("config.firmware"), "{refusal:?}");
    assert_eq!(manager.get(id).unwrap().config.firmware, Firmware::Auto);

    // A library saved before this rule still opens. Its machine can be renamed, and moved off BIOS.
    let saved = fs::read_to_string(&path).unwrap();
    let old = saved.replace("\"auto\"", "\"bios\"");
    assert_ne!(old, saved);
    fs::write(&path, old).unwrap();
    let mut manager = Manager::open(Some(path)).unwrap();
    assert_eq!(manager.get(id).unwrap().config.firmware, Firmware::Bios);
    manager.update(id, with("Renamed", Architecture::Aarch64, Firmware::Bios)).unwrap();
    manager.update(id, with("Renamed", Architecture::Aarch64, Firmware::Uefi)).unwrap();
    assert!(manager.update(id, with("Renamed", Architecture::Aarch64, Firmware::Bios)).is_err());
}
