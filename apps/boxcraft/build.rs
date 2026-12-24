//! Windows resources, and the build-time channel and version baked into the binary.
//!
//! `BOXCRAFT_BUILD_CHANNEL=nightly-v1` selects the Launcher's nightly-v1 flavor: it must come
//! with an exact `BOXCRAFT_VERSION` feed identity (`X.Y.Z-nightly.YYYYMMDD.<run>.<attempt>.g<sha12>`)
//! plus the matching `BOXCRAFT_BUILD_SHA` and `BOXCRAFT_BUILD_DATE`. Unset, empty or `stable`
//! is the stable build; anything else is a build error, so a runtime environment cannot promote it.
//!
//! The icon and VERSIONINFO go into `boxcraft.exe` only. A missing resource compiler is a
//! warning, so a cross-compile from macOS or Linux still links, unless `BOXCRAFT_REQUIRE_WINRES=1`
//! (set by the release workflow) turns it into an error.

#[path = "src/build_channel.rs"]
mod build_channel;

fn die(message: &str) -> ! {
    eprintln!("{message}");
    std::process::exit(1);
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-env-changed=BOXCRAFT_BUILD_CHANNEL");
    println!("cargo:rerun-if-env-changed=BOXCRAFT_VERSION");
    println!("cargo:rerun-if-env-changed=BOXCRAFT_OVERRIDE_VERSION");
    println!("cargo:rerun-if-env-changed=BOXCRAFT_BUILD_LABEL");
    println!("cargo:rerun-if-env-changed=BOXCRAFT_BUILD_SHA");
    println!("cargo:rerun-if-env-changed=BOXCRAFT_BUILD_DATE");
    println!("cargo:rustc-check-cfg=cfg(boxcraft_nightly_v1)");
    let nightly = match std::env::var("BOXCRAFT_BUILD_CHANNEL").as_deref() {
        Ok("nightly-v1") => {
            println!("cargo:rustc-cfg=boxcraft_nightly_v1");
            true
        }
        // An empty value (an unset CI input) means the default stable build.
        Ok("stable" | "") | Err(std::env::VarError::NotPresent) => false,
        // A non-UTF-8 value is as unusable as an unknown one: refuse it instead of guessing.
        Ok(_) | Err(std::env::VarError::NotUnicode(_)) => {
            die("unsupported BOXCRAFT_BUILD_CHANNEL (expected stable or nightly-v1)")
        }
    };
    let built_version = if nightly {
        // The shared workflow exports the prepared version as `BOXCRAFT_VERSION` and, for the
        // binary, an override of the same value; both must agree when both are set.
        let prepared = std::env::var("BOXCRAFT_VERSION").ok();
        let overridden = std::env::var("BOXCRAFT_OVERRIDE_VERSION").ok();
        if let (Some(prepared), Some(overridden)) = (&prepared, &overridden)
            && prepared != overridden
        {
            die("BOXCRAFT_VERSION and BOXCRAFT_OVERRIDE_VERSION disagree");
        }
        let Some(version) = overridden.or(prepared) else {
            die("nightly-v1 requires an explicit BOXCRAFT_VERSION feed identity");
        };
        if !build_channel::is_nightly_version(&version) {
            die("nightly-v1 requires BOXCRAFT_VERSION to be X.Y.Z-nightly.YYYYMMDD.<run>.<attempt>.g<sha12>");
        }
        let sha = std::env::var("BOXCRAFT_BUILD_SHA").unwrap_or_default();
        if sha.len() != 40 || !sha.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) {
            die("nightly-v1 requires BOXCRAFT_BUILD_SHA to be the 40-hex source commit");
        }
        if build_channel::nightly_commit(&version) != Some(&sha[..12]) {
            die("BOXCRAFT_VERSION names a different commit than BOXCRAFT_BUILD_SHA");
        }
        let date = std::env::var("BOXCRAFT_BUILD_DATE").unwrap_or_default();
        let digits: Vec<char> = date.chars().filter(|c| c.is_ascii_digit()).collect();
        if date.len() != 10
            || date.as_bytes()[4] != b'-'
            || date.as_bytes()[7] != b'-'
            || digits.iter().collect::<String>() != date.replace('-', "")
        {
            die("nightly-v1 requires BOXCRAFT_BUILD_DATE as YYYY-MM-DD");
        }
        if build_channel::nightly_date_digits(&version) != Some(&date.replace('-', "")) {
            die("BOXCRAFT_VERSION names a different date than BOXCRAFT_BUILD_DATE");
        }
        // A nightly-only name: `option_env!` reads the compiler's process environment, and stable
        // packaging always exports BOXCRAFT_BUILD_SHA, which must not turn a Stable build nightly.
        println!("cargo:rustc-env=BOXCRAFT_NIGHTLY_COMMIT={sha}");
        println!("cargo:rustc-env=BOXCRAFT_BUILD_DATE={date}");
        version
    } else {
        std::env::var("CARGO_PKG_VERSION").unwrap_or_default()
    };
    // One compile-time identity for `--version`, About and the session record.
    println!("cargo:rustc-env=BOXCRAFT_BUILT_VERSION={built_version}");
    // Keep the label a display-only marker. It must not change the nightly feed identity.
    let label = if nightly {
        String::new()
    } else {
        match std::env::var("BOXCRAFT_BUILD_LABEL") {
            Ok(label) => label,
            Err(std::env::VarError::NotPresent) => String::new(),
            Err(std::env::VarError::NotUnicode(_)) => die("BOXCRAFT_BUILD_LABEL must be valid text"),
        }
    };
    let display = build_channel::display_version(&built_version, &label)
        .unwrap_or_else(|| die("BOXCRAFT_BUILD_LABEL may hold only ASCII letters, digits and inner dots"));
    println!("cargo:rustc-env=BOXCRAFT_DISPLAY_VERSION={display}");

    println!("cargo:rerun-if-changed=../../assets/app-icon/boxcraft.ico");
    println!("cargo:rerun-if-changed=../../assets/app-icon/boxcraft-nightly.ico");
    println!("cargo:rerun-if-env-changed=BOXCRAFT_REQUIRE_WINRES");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let mut res = winresource::WindowsResource::new();
    res.set_icon(build_channel::windows_icon_path(nightly))
        .set("ProductName", if nightly { "BoxCraft Nightly" } else { "BoxCraft" })
        .set(
            "FileDescription",
            if nightly { "BoxCraft Nightly virtual machine manager" } else { "BoxCraft virtual machine manager" },
        )
        .set("CompanyName", "Learning Machines LLC")
        .set("LegalCopyright", "Copyright (c) the BoxCraft authors. MIT OR Apache-2.0.")
        .set("OriginalFilename", "boxcraft.exe")
        .set("InternalName", "boxcraft");
    if nightly {
        // The Launcher verifies the PE ProductVersion against the exact feed identity, not FileVersion.
        res.set("ProductVersion", &built_version);
    }
    if let Err(e) = res.compile() {
        if std::env::var_os("BOXCRAFT_REQUIRE_WINRES").is_some() {
            die(&format!("embedding Windows resources failed: {e}"));
        }
        println!("cargo:warning=boxcraft.exe built without icon/version resources: {e}");
    }
}
