//! 3D displays for QEMU guests on a Linux host: VirtIO graphics whose OpenGL, and with Venus Vulkan, run on a
//! host GPU through virglrenderer. QEMU draws offscreen on a render node (egl-headless) and the picture reaches
//! BoxCraft's console over the same private VNC socket as a 2D guest's. Every probe here only reads: QEMU is
//! asked for its help text, and /dev/dri and sysfs are listed.
use boxcraft_model::{Architecture, Definition, DisplayAdapter};
use serde::Serialize;
use std::path::Path;

/// Hardware validation note shown with every 3D readiness report.
pub const NOT_CHECKED_ON_HARDWARE: &str = "Host-side VirtIO 3D (OpenGL and Venus Vulkan) was checked on Linux Intel i915 hardware with QEMU 11.1; proprietary NVIDIA egl-headless failed EGL initialization, and AMD GPUs plus full guest-side 3D rendering remain unverified.";

/// A GPU render node and the card behind it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct RenderNode {
    /// Such as /dev/dri/renderD128.
    pub path: String,
    pub pci: Option<String>,
    pub driver: Option<String>,
    pub name: Option<String>,
    /// The card the host's own screen started on.
    pub boot_display: bool,
    /// Whether BoxCraft could open the node for reading and writing, as QEMU will.
    pub accessible: bool,
    /// True when the DRM kernel driver is a known software or non-3D driver.
    #[serde(default)]
    pub software_driver: bool,
    /// Result of probing QEMU's zero-guest `egl-headless` initialization on this node, when probed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub egl_ready: Option<bool>,
    /// Redacted single-line EGL error when `egl_ready` is `Some(false)`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub egl_error: Option<String>,
}

/// What QEMU's help text lists for 3D. A device or display that is a loadable module is listed only when the
/// module is installed and loads.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct QemuGl {
    /// The VirtIO 3D adapter with a VGA mode, for x86 guests: virtio-vga-gl.
    pub vga_gl: bool,
    /// The plain PCI one, for Arm64 guests: virtio-gpu-gl-pci.
    pub pci_gl: bool,
    pub egl_headless: bool,
    /// Properties of the 3D adapter: shared host memory (blob, hostmem) and Vulkan (venus).
    pub blob: bool,
    pub hostmem: bool,
    pub venus: bool,
}

/// Whether a 3D display can start on this host, and why not.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Readiness3d {
    /// False on hosts where BoxCraft has no 3D path at all. `opengl` then says why.
    pub supported: bool,
    /// None when an OpenGL 3D display can start, otherwise why it cannot.
    pub opengl: Option<String>,
    /// None when a Vulkan 3D display can start, otherwise why it cannot.
    pub vulkan: Option<String>,
    /// What to install, when a package would help.
    pub install: Option<String>,
    /// The command in `install`, to copy, when BoxCraft knows it for this distribution.
    pub install_command: Option<String>,
    pub qemu: Option<String>,
    /// The QEMU is the one that ships with BoxCraft.
    pub bundled: bool,
    pub capabilities: QemuGl,
    /// The host kernel release, such as 6.13.2.
    pub kernel: Option<String>,
    /// Guest OpenGL above 4.3 needs blob resources, which need host kernel 6.13.
    pub blob: bool,
    pub render_nodes: Vec<RenderNode>,
    /// The node a machine without its own choice draws with.
    pub default_node: Option<String>,
    /// Software rendering environment override blocking hardware 3D, when detected.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub software_renderer_override: Option<String>,
    pub note: &'static str,
}

/// The arguments that give one guest a 3D display, and what to call it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GlArgs {
    pub device: String,
    pub display: String,
    /// A shareable memory backend for the guest's memory, which blob resources need, and its ID.
    pub memory: Option<String>,
    pub renderer: String,
}

/// The memory backend ID the machine option names.
pub(crate) const MEMORY_ID: &str = "boxcraft-ram";

/// The guest's host-visible window for blob resources. It is address space, not memory taken from the host.
const HOSTMEM: &str = "4G";

/// The device names QEMU lists in `-device help`: `name "virtio-vga-gl", bus PCI, ...`.
pub(crate) fn parse_devices(help: &str) -> (bool, bool) {
    let listed = |device: &str| help.lines().any(|l| l.trim_start().starts_with(&format!("name \"{device}\"")));
    (listed("virtio-vga-gl"), listed("virtio-gpu-gl-pci"))
}

/// `-display help` lists one backend per line under a heading.
pub(crate) fn parse_displays(help: &str) -> bool {
    help.lines().any(|l| l.trim() == "egl-headless")
}

/// `-device virtio-vga-gl,help` lists one property per line, such as `  venus=<bool> - on/off (default: false)`.
pub(crate) fn parse_properties(help: &str) -> (bool, bool, bool) {
    let has = |name: &str| help.lines().any(|l| l.trim_start().starts_with(&format!("{name}=")));
    (has("blob"), has("hostmem"), has("venus"))
}

/// Major and minor of a kernel release such as 6.13.2-arch1-1.
fn kernel_at_least(release: &str, major: u32, minor: u32) -> bool {
    let mut parts = release.split(['.', '-']).map(|p| p.parse::<u32>().ok());
    match (parts.next().flatten(), parts.next().flatten()) {
        (Some(a), Some(b)) => (a, b) >= (major, minor),
        _ => false,
    }
}

/// Known Linux DRM kernel drivers that provide software or 2D-only rendering rather than a hardware 3D GPU.
const SOFTWARE_DRM_DRIVERS: &[&str] = &[
    "ast",
    "bochs",
    "cirrus",
    "efidrm",
    "evdi",
    "hyperv_drm",
    "mgag200",
    "ofdrm",
    "qxl",
    "simpledrm",
    "udl",
    "vesadrm",
    "vgem",
    "vkms",
];

/// Returns true when a DRM driver name is a known software or non-3D driver.
pub(crate) fn is_software_driver(driver: Option<&str>) -> bool {
    driver.is_some_and(|name| SOFTWARE_DRM_DRIVERS.iter().any(|sw| name.eq_ignore_ascii_case(sw)))
}

/// Checks whether host environment variables force a software OpenGL or Vulkan renderer.
pub(crate) fn software_renderer_env_from(mut get: impl FnMut(&str) -> Option<String>) -> Option<String> {
    if let Some(val) = get("LIBGL_ALWAYS_SOFTWARE") {
        let v = val.trim();
        if v == "1" || v.eq_ignore_ascii_case("true") || v.eq_ignore_ascii_case("yes") || v.eq_ignore_ascii_case("on") {
            return Some(format!("LIBGL_ALWAYS_SOFTWARE={v}"));
        }
    }
    for var in ["GALLIUM_DRIVER", "MESA_LOADER_DRIVER_OVERRIDE"] {
        if let Some(val) = get(var) {
            let v = val.trim();
            if ["llvmpipe", "softpipe", "swr", "swrast", "kms_swrast"].iter().any(|s| v.eq_ignore_ascii_case(s)) {
                return Some(format!("{var}={v}"));
            }
        }
    }
    for var in ["VK_DRIVER_FILES", "VK_ICD_FILENAMES"] {
        if let Some(val) = get(var) {
            let lower = val.to_ascii_lowercase();
            if lower.contains("lvp_icd") || lower.contains("lavapipe") {
                return Some(format!("{var} selects lavapipe"));
            }
        }
    }
    None
}

fn software_renderer_env() -> Option<String> {
    software_renderer_env_from(|key| std::env::var(key).ok())
}

/// Extracts a bounded, single-line EGL error reason from QEMU stderr.
#[cfg(any(test, all(target_os = "linux", target_arch = "x86_64")))]
pub(crate) fn parse_egl_probe_error(stderr: &str) -> String {
    let pick = stderr
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .find(|line| {
            let lower = line.to_ascii_lowercase();
            lower.contains("egl") || lower.contains("render node") || lower.contains("dri") || lower.contains("gbm")
        })
        .or_else(|| stderr.lines().map(str::trim).find(|line| !line.is_empty()))
        .unwrap_or("EGL initialization failed");
    let stripped =
        pick.split_once(": ").map_or(pick, |(prefix, rest)| if prefix.contains("qemu") { rest.trim() } else { pick });
    let clean: String = stripped.chars().filter(|c| !c.is_control()).take(180).collect();
    if clean.is_empty() { "EGL initialization failed".to_owned() } else { clean }
}

/// Zero-guest probe: checks whether QEMU's `egl-headless` can initialize EGL on one render node.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn probe_egl_node(qemu: &Path, node_path: &str) -> Result<(), String> {
    probe_egl_node_with_timeout(qemu, node_path, std::time::Duration::from_secs(3))
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
fn probe_egl_node_with_timeout(qemu: &Path, node_path: &str, timeout: std::time::Duration) -> Result<(), String> {
    use std::io::{BufRead, BufReader, Read};
    use std::process::{Command, Stdio};
    use std::sync::mpsc;

    let mut child = Command::new(qemu)
        .args([
            "-no-user-config",
            "-nodefaults",
            "-machine",
            "none",
            "-display",
            &format!("egl-headless,rendernode={node_path}"),
            "-qmp",
            "stdio",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| format!("failed to launch QEMU probe: {err}"))?;

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let (tx, rx) = mpsc::channel();
    let reader = std::thread::spawn(move || {
        let mut line = String::new();
        if let Some(out) = stdout {
            let mut buf = BufReader::new(out);
            let _ = buf.read_line(&mut line);
        }
        let _ = tx.send(line);
    });
    let err_reader = std::thread::spawn(move || {
        let mut text = String::new();
        if let Some(err) = stderr {
            let _ = err.take(8192).read_to_string(&mut text);
        }
        text
    });

    let result = match rx.recv_timeout(timeout) {
        Ok(line) if line.trim_start().starts_with("{\"QMP\":") => {
            // Stop the zero-guest probe directly after QMP greeting; avoids slow driver teardown aborts.
            let _ = child.kill();
            let _ = child.wait();
            Ok(())
        }
        Ok(_) => {
            let _ = child.kill();
            let _ = child.wait();
            let stderr_text = err_reader.join().unwrap_or_default();
            Err(parse_egl_probe_error(&stderr_text))
        }
        Err(_) => {
            let _ = child.kill();
            let _ = child.wait();
            Err("QEMU egl-headless probe timed out".to_owned())
        }
    };
    let _ = reader.join();
    result
}

/// The render nodes under `root`/dev/dri, lowest number first, with the card each belongs to.
pub(crate) fn render_nodes(root: &Path) -> Vec<RenderNode> {
    use crate::devices::{link, pci_ids, pci_name, read};
    let names = pci_ids(root);
    let mut found: Vec<(u32, String)> = std::fs::read_dir(root.join("dev/dri"))
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            Some((name.strip_prefix("renderD")?.parse().ok()?, name))
        })
        .collect();
    found.sort();
    found
        .into_iter()
        .map(|(_, node)| {
            let pci = link(&root.join("sys/class/drm").join(&node), "device");
            let card = pci.as_ref().map(|a| root.join("sys/bus/pci/devices").join(a));
            let field = |key: &str| card.as_ref().map(|c| read(c, key)).unwrap_or_default();
            let device = root.join("dev/dri").join(&node);
            let driver = card.as_ref().and_then(|c| link(c, "driver"));
            let software_driver = is_software_driver(driver.as_deref());
            RenderNode {
                path: format!("/dev/dri/{node}"),
                name: pci_name(&names, &field("vendor"), &field("device")),
                driver,
                boot_display: field("boot_vga") == "1",
                // Opening a render node only makes a drawing context, which closing ends. It honours access
                // lists that the owner, group and mode alone would not show.
                accessible: std::fs::OpenOptions::new().read(true).write(true).open(&device).is_ok(),
                software_driver,
                egl_ready: None,
                egl_error: None,
                pci,
            }
        })
        .collect()
}

fn node_usable(node: &RenderNode) -> bool {
    node.accessible && !node.software_driver && node.egl_ready != Some(false)
}

/// The node a machine without a choice uses: the host's boot GPU when usable, else the first usable hardware node.
fn default_node(nodes: &[RenderNode]) -> Option<String> {
    let usable = || nodes.iter().filter(|n| node_usable(n));
    usable().find(|n| n.boot_display).or_else(|| usable().next()).map(|n| n.path.clone())
}

/// What to install for QEMU's 3D modules by distribution family: the command, and the sentence that says it.
/// Names not checked against that distribution's package list are said to be unchecked.
pub(crate) fn install_hint(family: &str) -> (Option<&'static str>, String) {
    let command = match family {
        "arch" => {
            Some("sudo pacman -S qemu-hw-display-virtio-vga-gl qemu-hw-display-virtio-gpu-gl qemu-ui-egl-headless")
        }
        "fedora" => Some(
            "sudo dnf install qemu-device-display-virtio-gpu-gl qemu-device-display-virtio-vga-gl qemu-ui-egl-headless",
        ),
        "debian" => Some("sudo apt install qemu-system-modules-opengl"),
        _ => None,
    };
    let caveat = match family {
        "fedora" => " Only qemu-device-display-virtio-gpu-gl has been checked against Fedora's package list.",
        "debian" => " Whether that package holds every module BoxCraft uses has not been checked.",
        _ => "",
    };
    let text = match command {
        Some(command) => format!("Install QEMU's 3D modules: {command}.{caveat}"),
        None => "Install your distribution's QEMU modules for virtio-vga-gl and the egl-headless display, with virglrenderer.".to_owned(),
    };
    (command, text)
}

/// Decide from what was read. Pure, so tests can give any host.
pub(crate) struct Facts {
    pub linux: bool,
    pub os: &'static str,
    pub sandboxed: bool,
    pub qemu: Option<(String, bool)>,
    /// None when QEMU could not be asked.
    pub capabilities: Option<QemuGl>,
    pub family: &'static str,
    pub kernel: Option<String>,
    pub nodes: Vec<RenderNode>,
    pub software_env: Option<String>,
}

pub(crate) fn evaluate(facts: Facts) -> Readiness3d {
    let mut report = Readiness3d {
        supported: facts.linux,
        qemu: facts.qemu.as_ref().map(|(path, _)| path.clone()),
        bundled: facts.qemu.as_ref().is_some_and(|(_, bundled)| *bundled),
        note: NOT_CHECKED_ON_HARDWARE,
        kernel: facts.kernel.clone(),
        default_node: default_node(&facts.nodes),
        software_renderer_override: facts.software_env.clone(),
        render_nodes: facts.nodes,
        ..Default::default()
    };
    if !facts.linux {
        let why = match facts.os {
            "macos" => {
                "3D displays need a Linux host. QEMU on macOS has no offscreen OpenGL display for BoxCraft's console, and Homebrew's QEMU has no 3D VirtIO adapter."
            }
            "windows" => "3D displays need a Linux host. QEMU for Windows has no OpenGL display.",
            _ => "3D displays need a Linux x86-64 host.",
        };
        report.opengl = Some(why.into());
        report.vulkan = Some(why.into());
        return report;
    }
    let caps = facts.capabilities.clone().unwrap_or_default();
    report.capabilities = caps.clone();
    let blob_kernel = facts.kernel.as_deref().is_some_and(|k| kernel_at_least(k, 6, 13));
    report.blob = caps.blob && caps.hostmem && blob_kernel;
    let opengl = match (&facts.qemu, &facts.capabilities) {
        (None, _) => Some("QEMU was not found. Install qemu-system-x86_64.".to_owned()),
        (Some((path, _)), None) => Some(format!("{path} did not answer when asked for its devices.")),
        (Some((path, bundled)), Some(caps)) if !(caps.vga_gl && caps.egl_headless) => {
            let missing: Vec<_> =
                [(caps.vga_gl, "the virtio-vga-gl adapter"), (caps.egl_headless, "the egl-headless display")]
                    .iter()
                    .filter(|(present, _)| !present)
                    .map(|(_, what)| *what)
                    .collect();
            if *bundled {
                report.install = None;
                Some(format!(
                    "The QEMU that ships with BoxCraft ({path}) is built without 3D support: it lacks {}. {}",
                    missing.join(" and "),
                    if facts.sandboxed {
                        "The Flatpak cannot use the system's QEMU, so 3D is unavailable in it."
                    } else {
                        "A BoxCraft package whose QEMU has 3D is not available yet."
                    }
                ))
            } else {
                let (command, text) = install_hint(facts.family);
                report.install = Some(text);
                report.install_command = command.map(str::to_owned);
                Some(format!("QEMU at {path} lacks {}.", missing.join(" and ")))
            }
        }
        _ if facts.software_env.is_some() => Some(format!(
            "Software rendering is forced by {}. Unset it to use a hardware GPU; BoxCraft refuses software rendering for 3D acceleration.",
            facts.software_env.as_deref().unwrap_or_default()
        )),
        _ if report.render_nodes.is_empty() => Some(
            "This computer has no GPU render node in /dev/dri. 3D needs a GPU with a Linux graphics driver.".to_owned(),
        ),
        _ if report.default_node.is_none() => {
            if report.render_nodes.iter().all(|n| n.software_driver) {
                Some(format!(
                    "Only software or non-3D render nodes were found ({}). Hardware 3D acceleration requires a physical GPU driver.",
                    report.render_nodes.iter().map(|n| n.path.as_str()).collect::<Vec<_>>().join(", ")
                ))
            } else if let Some(failed) =
                report.render_nodes.iter().find(|n| n.accessible && !n.software_driver && n.egl_ready == Some(false))
            {
                let detail = failed.egl_error.as_deref().unwrap_or("EGL initialization failed");
                Some(format!(
                    "QEMU egl-headless could not initialize any accessible hardware render node ({}: {detail}).",
                    failed.path
                ))
            } else {
                Some(format!(
                    "BoxCraft cannot open any hardware render node ({}). Join the group that owns them, usually render: sudo usermod -aG render \"$USER\", then log out and in.",
                    report.render_nodes.iter().map(|n| n.path.as_str()).collect::<Vec<_>>().join(", ")
                ))
            }
        }
        _ => None,
    };
    report.vulkan = match &opengl {
        Some(why) => Some(why.clone()),
        None if !caps.venus => Some(
            "This QEMU has no Vulkan (Venus) support for its 3D adapter. It needs QEMU 9.2 or later built with virglrenderer 1.0 or later.".to_owned(),
        ),
        None if !(caps.blob && caps.hostmem) => {
            Some("This QEMU's 3D adapter has no shared host memory (blob and hostmem), which Vulkan needs.".to_owned())
        }
        None if !blob_kernel => Some(format!(
            "Vulkan needs host kernel 6.13 or later to share GPU memory with the guest. This one is {}.",
            facts.kernel.as_deref().unwrap_or("unknown")
        )),
        None => None,
    };
    report.supported = true;
    report.opengl = opengl;
    report
}

/// The QEMU arguments for a 3D machine, or why it cannot start. None for a 2D display.
pub(crate) fn args(config: &Definition, ready: &Readiness3d) -> Result<Option<GlArgs>, String> {
    let vulkan = match config.display {
        DisplayAdapter::Virgl => false,
        DisplayAdapter::Venus => true,
        _ => return Ok(None),
    };
    let refusal = |why: &str| {
        let mut text = format!("{} cannot start here: {why}", config.display.label());
        if let Some(install) = &ready.install {
            text.push(' ');
            text.push_str(install);
        }
        text.push_str(" Choose VirtIO in Settings → Display, or edit --display virtio, to start it without 3D.");
        text
    };
    if let Some(why) = if vulkan { &ready.vulkan } else { &ready.opengl } {
        return Err(refusal(why));
    }
    let node = match &config.render_node {
        Some(chosen) => {
            let node = ready.render_nodes.iter().find(|n| n.path == *chosen).ok_or_else(|| {
                refusal(&format!(
                    "the chosen render node {chosen} is not on this computer. Choose another, or Automatic."
                ))
            })?;
            if !node.accessible {
                return Err(refusal(&format!(
                    "BoxCraft cannot open {chosen}. Join the group that owns it, usually render: sudo usermod -aG render \"$USER\", then log out and in."
                )));
            }
            if node.software_driver {
                let drv = node.driver.as_deref().unwrap_or("software");
                return Err(refusal(&format!(
                    "the chosen render node {chosen} uses software or non-3D driver {drv} and cannot provide hardware 3D acceleration."
                )));
            }
            if node.egl_ready == Some(false) {
                let detail = node.egl_error.as_deref().unwrap_or("EGL initialization failed");
                return Err(refusal(&format!(
                    "QEMU egl-headless could not initialize {chosen} ({detail}). Choose another render node, or Automatic."
                )));
            }
            node
        }
        None => ready
            .default_node
            .as_ref()
            .and_then(|path| ready.render_nodes.iter().find(|n| n.path == *path))
            .ok_or_else(|| refusal("no render node can be opened."))?,
    };
    let arm = config.architecture.resolved() == Architecture::Aarch64;
    if arm && !ready.capabilities.pci_gl {
        return Err(refusal("this QEMU has no virtio-gpu-gl-pci adapter for an Arm64 guest."));
    }
    // Vulkan always shares host memory with the guest. OpenGL does when the host allows it, which lifts the
    // guest's OpenGL from 4.3 to 4.6. Without blob resources, QEMU's `max_hostmem` only bounds 2D allocations
    // and does not bound virglrenderer 3D resources, so refuse an explicit budget rather than overclaiming it.
    let blob = vulkan || ready.blob;
    if config.vram_mib.is_some() && !blob {
        return Err(refusal(
            "a custom video memory budget for VirtIO 3D (OpenGL) requires QEMU blob resource support, which this QEMU or kernel does not provide. Set Video memory to Automatic.",
        ));
    }
    let mut device = String::from(if arm { "virtio-gpu-gl-pci" } else { "virtio-vga-gl" });
    if let Some(mib) = config.vram_mib {
        device.push_str(&format!(",max_hostmem={mib}M"));
    }
    if blob {
        let hostmem = config.vram_mib.map_or_else(|| HOSTMEM.to_owned(), |mib| format!("{mib}M"));
        device.push_str(&format!(",blob=true,hostmem={hostmem}"));
    }
    if vulkan {
        device.push_str(",venus=true");
    }
    // Shared buffers come from the guest's memory, so it is a shareable memfd, as Mesa's Venus guide shows.
    let memory = blob.then(|| format!("memory-backend-memfd,id={MEMORY_ID},size={}M,share=on", config.memory_mib));
    let card = match (&node.name, &node.driver) {
        (Some(name), Some(driver)) => format!(", {name} ({driver})"),
        (Some(name), None) => format!(", {name}"),
        (None, Some(driver)) => format!(", {driver}"),
        (None, None) => String::new(),
    };
    let budget = config.vram_mib.map_or_else(String::new, |mib| format!(", {mib} MiB hostmem budget"));
    let api = match (vulkan, blob) {
        (true, _) => "OpenGL 4.6 and Vulkan",
        (false, true) => "OpenGL up to 4.6",
        (false, false) => "OpenGL up to 4.3",
    };
    Ok(Some(GlArgs {
        device,
        // The node path is checked by the model to be /dev/dri/renderD and digits, so it holds no comma.
        display: format!("egl-headless,rendernode={}", node.path),
        memory,
        renderer: format!("{api} on {}{card}{budget}", node.path),
    }))
}

/// The cached report, filled at the first ask. A report that refuses is read again before it is trusted.
static CACHE: std::sync::Mutex<Option<Readiness3d>> = std::sync::Mutex::new(None);

/// Whether a 3D display can start on this host. `fresh` reads everything again instead of the cached answer.
pub fn readiness_3d(fresh: bool) -> Readiness3d {
    let mut cache = CACHE.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    match &*cache {
        Some(report) if !fresh => report.clone(),
        _ => {
            let report = probe();
            *cache = Some(report.clone());
            report
        }
    }
}

/// What a 3D machine would draw with on this host, or why it would not start.
pub fn renderer(config: &Definition) -> Option<Result<String, String>> {
    config.display.is_3d().then(|| Ok(args(config, &readiness_3d(false))?.map(|a| a.renderer).unwrap_or_default()))
}

/// The arguments for a launch, read again when the cached answer refuses, so a module installed since is seen.
#[cfg(qemu_host)]
pub(crate) fn launch_args(config: &Definition) -> Result<Option<GlArgs>, String> {
    if !config.display.is_3d() {
        return Ok(None);
    }
    args(config, &readiness_3d(false)).or_else(|_| args(config, &readiness_3d(true)))
}

fn probe() -> Readiness3d {
    let linux = cfg!(all(target_os = "linux", target_arch = "x86_64"));
    let root = Path::new("/");
    let mut facts = Facts {
        linux,
        os: std::env::consts::OS,
        sandboxed: boxcraft_model::tools::sandboxed(),
        qemu: None,
        capabilities: None,
        family: crate::devices::distribution(root).0,
        kernel: None,
        nodes: Vec::new(),
        software_env: None,
    };
    if linux {
        use boxcraft_model::tools::{self, Origin, Tool};
        facts.kernel = Some(crate::devices::read(&root.join("proc/sys/kernel"), "osrelease")).filter(|k| !k.is_empty());
        facts.software_env = software_renderer_env();
        facts.nodes = render_nodes(root);
        if let Some(found) = tools::find(Tool::QemuX86_64) {
            let ask = |args: &[&str]| {
                let out = std::process::Command::new(&found.path)
                    .args(args)
                    .stdin(std::process::Stdio::null())
                    .output()
                    .ok()?;
                Some(String::from_utf8_lossy(&[out.stdout, out.stderr].concat()).into_owned())
            };
            facts.capabilities = ask(&["-device", "help"]).map(|devices| {
                let (vga_gl, pci_gl) = parse_devices(&devices);
                let egl_headless = ask(&["-display", "help"]).is_some_and(|d| parse_displays(&d));
                let (blob, hostmem, venus) = if vga_gl {
                    ask(&["-device", "virtio-vga-gl,help"]).map_or((false, false, false), |p| parse_properties(&p))
                } else {
                    (false, false, false)
                };
                QemuGl { vga_gl, pci_gl, egl_headless, blob, hostmem, venus }
            });
            #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
            if facts.software_env.is_none() && facts.capabilities.as_ref().is_some_and(|c| c.egl_headless) {
                for node in &mut facts.nodes {
                    if node.accessible && !node.software_driver {
                        match probe_egl_node(&found.path, &node.path) {
                            Ok(()) => node.egl_ready = Some(true),
                            Err(err) => {
                                node.egl_ready = Some(false);
                                node.egl_error = Some(err);
                            }
                        }
                    }
                }
            }
            facts.qemu = Some((found.path.display().to_string(), found.origin == Origin::Bundled));
        }
    }
    evaluate(facts)
}

#[cfg(test)]
mod tests {
    use super::*;

    const DEVICES: &str = "Display devices:\nname \"VGA\", bus PCI\nname \"virtio-gpu-gl-pci\", bus PCI, alias \"virtio-gpu-gl\"\nname \"virtio-vga\", bus PCI\nname \"virtio-vga-gl\", bus PCI\n";
    const DISPLAYS: &str = "Available display backend types:\nnone\negl-headless\ndbus\n";
    const PROPERTIES: &str = "virtio-vga-gl options:\n  blob=<bool>            - on/off (default: false)\n  hostmem=<size>         - (default: 0)\n  venus=<bool>           - on/off (default: false)\n";

    fn node(path: &str, accessible: bool, boot_display: bool) -> RenderNode {
        RenderNode {
            path: path.into(),
            pci: Some("0000:00:02.0".into()),
            driver: Some("i915".into()),
            name: Some("Intel Graphics".into()),
            boot_display,
            accessible,
            software_driver: false,
            egl_ready: Some(true),
            egl_error: None,
        }
    }

    fn facts(devices: &str, displays: &str, properties: &str, kernel: &str) -> Facts {
        let (vga_gl, pci_gl) = parse_devices(devices);
        let (blob, hostmem, venus) = parse_properties(properties);
        Facts {
            linux: true,
            os: "linux",
            sandboxed: false,
            qemu: Some(("/usr/bin/qemu-system-x86_64".into(), false)),
            capabilities: Some(QemuGl { vga_gl, pci_gl, egl_headless: parse_displays(displays), blob, hostmem, venus }),
            family: "fedora",
            kernel: Some(kernel.into()),
            nodes: vec![node("/dev/dri/renderD128", true, false), node("/dev/dri/renderD129", true, true)],
            software_env: None,
        }
    }

    fn gl(display: DisplayAdapter) -> Definition {
        Definition { display, memory_mib: 4096, architecture: Architecture::X86_64, ..Default::default() }
    }

    #[test]
    fn help_text_is_read_for_the_3d_adapter_the_offscreen_display_and_their_options() {
        assert_eq!(parse_devices(DEVICES), (true, true));
        // virtio-vga is listed, virtio-vga-gl is not: a prefix is not a match.
        assert_eq!(parse_devices("name \"virtio-vga\", bus PCI\nname \"virtio-vga-glx\"\n"), (false, false));
        assert!(parse_displays(DISPLAYS) && !parse_displays("Available display backend types:\nnone\n"));
        assert_eq!(parse_properties(PROPERTIES), (true, true, true));
        assert_eq!(parse_properties("virtio-vga-gl options:\n  max_outputs=<uint32>\n"), (false, false, false));
    }

    #[test]
    fn a_capable_host_gets_the_gl_adapter_an_offscreen_display_and_shared_memory_only_where_it_works() {
        let ready = evaluate(facts(DEVICES, DISPLAYS, PROPERTIES, "6.13.2-arch1-1"));
        assert_eq!((ready.opengl.as_deref(), ready.vulkan.as_deref()), (None, None));
        // The boot GPU's node is the default, though another comes first.
        assert_eq!(ready.default_node.as_deref(), Some("/dev/dri/renderD129"));
        let vulkan = args(&gl(DisplayAdapter::Venus), &ready).unwrap().unwrap();
        assert!(vulkan.device.starts_with("virtio-vga-gl,") && vulkan.device.contains("venus=true"));
        assert!(vulkan.device.contains("blob=true") && vulkan.device.contains("hostmem="));
        assert_eq!(vulkan.display, "egl-headless,rendernode=/dev/dri/renderD129");
        let memory = vulkan.memory.unwrap();
        assert!(
            memory.starts_with("memory-backend-memfd,") && memory.contains("size=4096M") && memory.contains(MEMORY_ID)
        );
        assert!(vulkan.renderer.contains("Vulkan") && vulkan.renderer.contains("renderD129"));

        // An older kernel: OpenGL without shared memory, and Vulkan refused with the kernel named.
        let old = evaluate(facts(DEVICES, DISPLAYS, PROPERTIES, "6.8.0-45-generic"));
        let opengl = args(&gl(DisplayAdapter::Virgl), &old).unwrap().unwrap();
        assert!(!opengl.device.contains("blob") && !opengl.device.contains("venus") && opengl.memory.is_none());
        assert!(opengl.renderer.contains("4.3"));
        let refused = args(&gl(DisplayAdapter::Venus), &old).unwrap_err();
        assert!(refused.contains("6.13") && refused.contains("6.8.0"), "{refused}");

        // A chosen node wins, and an Arm64 guest gets the adapter without VGA.
        let chosen = Definition {
            render_node: Some("/dev/dri/renderD128".into()),
            architecture: Architecture::Aarch64,
            ..gl(DisplayAdapter::Virgl)
        };
        let arm = args(&chosen, &ready).unwrap().unwrap();
        assert!(arm.device.starts_with("virtio-gpu-gl-pci") && arm.display.ends_with("renderD128"));
        // A 2D display has no 3D arguments.
        assert_eq!(args(&gl(DisplayAdapter::Virtio), &ready), Ok(None));
    }

    #[test]
    fn missing_pieces_refuse_with_the_reason_and_what_to_install() {
        // No GL adapter or offscreen display: a system QEMU names the packages, a bundled one says it lacks 3D.
        let without = evaluate(facts("name \"virtio-vga\", bus PCI\n", "none\n", "", "6.14"));
        let refused = args(&gl(DisplayAdapter::Virgl), &without).unwrap_err();
        assert!(refused.contains("virtio-vga-gl") && refused.contains("egl-headless"), "{refused}");
        assert!(refused.contains("dnf install") && refused.contains("Choose VirtIO"), "{refused}");
        let bundled = evaluate(Facts {
            qemu: Some(("/opt/boxcraft/qemu/bin/qemu-system-x86_64".into(), true)),
            sandboxed: true,
            ..facts(DEVICES, "none\n", PROPERTIES, "6.14")
        });
        let refused = args(&gl(DisplayAdapter::Virgl), &bundled).unwrap_err();
        assert!(refused.contains("ships with BoxCraft") && refused.contains("Flatpak") && !refused.contains("dnf"));

        // QEMU without Venus: OpenGL starts, Vulkan does not.
        let no_venus = evaluate(facts(DEVICES, DISPLAYS, "  blob=<bool>\n  hostmem=<size>\n", "6.14"));
        assert!(args(&gl(DisplayAdapter::Virgl), &no_venus).is_ok());
        assert!(args(&gl(DisplayAdapter::Venus), &no_venus).unwrap_err().contains("Venus"));

        // No render node, one that cannot be opened, or a chosen one that is not there.
        let none = evaluate(Facts { nodes: Vec::new(), ..facts(DEVICES, DISPLAYS, PROPERTIES, "6.14") });
        assert!(args(&gl(DisplayAdapter::Virgl), &none).unwrap_err().contains("no GPU render node"));
        let closed = evaluate(Facts {
            nodes: vec![node("/dev/dri/renderD128", false, true)],
            ..facts(DEVICES, DISPLAYS, PROPERTIES, "6.14")
        });
        assert!(args(&gl(DisplayAdapter::Virgl), &closed).unwrap_err().contains("usermod -aG render"));
        let ready = evaluate(facts(DEVICES, DISPLAYS, PROPERTIES, "6.14"));
        let gone = Definition { render_node: Some("/dev/dri/renderD140".into()), ..gl(DisplayAdapter::Virgl) };
        assert!(args(&gone, &ready).unwrap_err().contains("renderD140"));
    }

    #[test]
    fn other_hosts_refuse_3d_with_their_own_reason() {
        for (os, says) in [("macos", "Homebrew"), ("windows", "QEMU for Windows")] {
            let report = evaluate(Facts { linux: false, os, ..facts(DEVICES, DISPLAYS, PROPERTIES, "6.14") });
            assert!(!report.supported);
            for display in [DisplayAdapter::Virgl, DisplayAdapter::Venus] {
                let refused = args(&gl(display), &report).unwrap_err();
                assert!(refused.contains("Linux host") && refused.contains(says), "{refused}");
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn render_nodes_name_their_card_and_whether_they_open() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        let pci = root.join("sys/bus/pci/devices");
        for (node, address, vendor, device, driver, boot) in [
            ("renderD129", "0000:03:00.0", "0x1002", "0x73bf", "amdgpu", "0"),
            ("renderD128", "0000:00:02.0", "0x8086", "0x9bc5", "i915", "1"),
        ] {
            let card = pci.join(address);
            std::fs::create_dir_all(&card).unwrap();
            std::fs::write(card.join("vendor"), vendor).unwrap();
            std::fs::write(card.join("device"), device).unwrap();
            std::fs::write(card.join("boot_vga"), boot).unwrap();
            std::fs::create_dir_all(root.join("sys/bus/pci/drivers").join(driver)).unwrap();
            symlink(root.join("sys/bus/pci/drivers").join(driver), card.join("driver")).unwrap();
            let class = root.join("sys/class/drm").join(node);
            std::fs::create_dir_all(&class).unwrap();
            symlink(&card, class.join("device")).unwrap();
            std::fs::create_dir_all(root.join("dev/dri")).unwrap();
            std::fs::write(root.join("dev/dri").join(node), "").unwrap();
        }
        std::fs::write(root.join("dev/dri/card0"), "").unwrap();
        std::fs::create_dir_all(root.join("usr/share/hwdata")).unwrap();
        std::fs::write(
            root.join("usr/share/hwdata/pci.ids"),
            "1002  AMD\n\t73bf  Navi 21\n8086  Intel\n\t9bc5  UHD 630\n",
        )
        .unwrap();
        let nodes = render_nodes(root);
        let paths: Vec<_> = nodes.iter().map(|n| n.path.as_str()).collect();
        assert_eq!(paths, ["/dev/dri/renderD128", "/dev/dri/renderD129"], "lowest first, card nodes left out");
        assert_eq!((nodes[0].driver.as_deref(), nodes[0].name.as_deref()), (Some("i915"), Some("Intel UHD 630")));
        assert!(nodes[0].boot_display && !nodes[1].boot_display && nodes.iter().all(|n| n.accessible));
        assert_eq!(default_node(&nodes).as_deref(), Some("/dev/dri/renderD128"));
        // A node that cannot be opened is never the default.
        std::fs::set_permissions(root.join("dev/dri/renderD128"), std::fs::Permissions::from_mode(0o400)).unwrap();
        let nodes = render_nodes(root);
        if !nodes[0].accessible {
            assert_eq!(default_node(&nodes).as_deref(), Some("/dev/dri/renderD129"));
        }
    }

    #[test]
    fn rejects_software_drivers_software_env_and_failed_egl_render_nodes() {
        assert!(is_software_driver(Some("vgem")));
        assert!(is_software_driver(Some("vkms")));
        assert!(is_software_driver(Some("simpledrm")));
        assert!(!is_software_driver(Some("i915")));
        assert!(!is_software_driver(Some("amdgpu")));
        assert!(!is_software_driver(Some("nvidia")));
        assert!(!is_software_driver(None));

        // Software renderer environment overrides refuse hardware 3D.
        assert_eq!(
            software_renderer_env_from(|k| (k == "LIBGL_ALWAYS_SOFTWARE").then(|| "1".into())),
            Some("LIBGL_ALWAYS_SOFTWARE=1".into())
        );
        assert_eq!(software_renderer_env_from(|k| (k == "LIBGL_ALWAYS_SOFTWARE").then(|| "0".into())), None);
        assert_eq!(
            software_renderer_env_from(|k| (k == "GALLIUM_DRIVER").then(|| "llvmpipe".into())),
            Some("GALLIUM_DRIVER=llvmpipe".into())
        );
        assert_eq!(software_renderer_env_from(|k| (k == "GALLIUM_DRIVER").then(|| "iris".into())), None);
        assert_eq!(
            software_renderer_env_from(|k| (k == "MESA_LOADER_DRIVER_OVERRIDE").then(|| "swrast".into())),
            Some("MESA_LOADER_DRIVER_OVERRIDE=swrast".into())
        );
        assert!(
            software_renderer_env_from(
                |k| (k == "VK_ICD_FILENAMES").then(|| "/usr/share/vulkan/icd.d/lvp_icd.json".into())
            )
            .is_some()
        );

        let forced_sw = evaluate(Facts {
            software_env: Some("LIBGL_ALWAYS_SOFTWARE=1".into()),
            ..facts(DEVICES, DISPLAYS, PROPERTIES, "6.14")
        });
        assert!(forced_sw.opengl.as_deref().unwrap().contains("LIBGL_ALWAYS_SOFTWARE=1"));
        assert!(forced_sw.vulkan.as_deref().unwrap().contains("LIBGL_ALWAYS_SOFTWARE=1"));
        assert!(args(&gl(DisplayAdapter::Virgl), &forced_sw).unwrap_err().contains("Software rendering"));

        // A host with only a software DRM driver refuses 3D.
        let sw_node = RenderNode {
            driver: Some("vkms".into()),
            software_driver: true,
            egl_ready: None,
            ..node("/dev/dri/renderD128", true, true)
        };
        let sw_only = evaluate(Facts { nodes: vec![sw_node.clone()], ..facts(DEVICES, DISPLAYS, PROPERTIES, "6.14") });
        assert_eq!(sw_only.default_node, None);
        assert!(sw_only.opengl.as_deref().unwrap().contains("software or non-3D"));

        // Hybrid GPU host: boot GPU succeeds EGL while secondary GPU fails EGL -> automatic picks boot GPU,
        // and explicitly selecting the failed node refuses cleanly with the parsed EGL error.
        let err = parse_egl_probe_error(
            "qemu-system-x86_64: egl: eglInitialize failed: EGL_NOT_INITIALIZED\nqemu-system-x86_64: egl: render node init failed\n",
        );
        assert_eq!(err, "egl: eglInitialize failed: EGL_NOT_INITIALIZED");
        assert_eq!(parse_egl_probe_error(""), "EGL initialization failed");

        let failed_gpu = RenderNode {
            driver: Some("nvidia".into()),
            name: Some("NVIDIA GPU".into()),
            egl_ready: Some(false),
            egl_error: Some(err.clone()),
            ..node("/dev/dri/renderD129", true, false)
        };
        let sw_extra = RenderNode {
            driver: Some("vkms".into()),
            software_driver: true,
            egl_ready: None,
            ..node("/dev/dri/renderD130", true, false)
        };
        let hybrid = evaluate(Facts {
            nodes: vec![node("/dev/dri/renderD128", true, true), failed_gpu.clone(), sw_extra],
            ..facts(DEVICES, DISPLAYS, PROPERTIES, "6.14")
        });
        assert_eq!(hybrid.default_node.as_deref(), Some("/dev/dri/renderD128"));
        assert_eq!((hybrid.opengl.as_deref(), hybrid.vulkan.as_deref()), (None, None));
        let bad_choice = Definition { render_node: Some("/dev/dri/renderD129".into()), ..gl(DisplayAdapter::Virgl) };
        let refused = args(&bad_choice, &hybrid).unwrap_err();
        assert!(refused.contains("EGL_NOT_INITIALIZED") && refused.contains("/dev/dri/renderD129"), "{refused}");
        let sw_choice = Definition { render_node: Some("/dev/dri/renderD130".into()), ..gl(DisplayAdapter::Virgl) };
        let sw_refused = args(&sw_choice, &hybrid).unwrap_err();
        assert!(sw_refused.contains("vkms") && sw_refused.contains("/dev/dri/renderD130"), "{sw_refused}");

        // When every accessible hardware node fails EGL init, readiness refuses with the EGL error.
        let all_failed = evaluate(Facts { nodes: vec![failed_gpu], ..facts(DEVICES, DISPLAYS, PROPERTIES, "6.14") });
        assert_eq!(all_failed.default_node, None);
        assert!(all_failed.opengl.as_deref().unwrap().contains("EGL_NOT_INITIALIZED"));
    }

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    #[test]
    fn probe_egl_node_handles_qmp_greeting_egl_failure_timeout_and_missing_binary() {
        use std::os::unix::fs::PermissionsExt;
        use std::time::Duration;

        let dir = tempfile::tempdir().unwrap();
        let make = |name: &str, body: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
            path
        };

        // Sibling tests in this binary fork child processes in parallel, which can briefly hold a
        // newly written script's writable fd open until `exec` closes it (Linux ETXTBSY).
        let run = |f: &dyn Fn() -> Result<(), String>| {
            for _ in 0..20 {
                let res = f();
                if !res.as_ref().is_err_and(|e| e.contains("Text file busy")) {
                    return res;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            f()
        };

        let ok_bin = make("fake-qemu-ok", "printf '{\"QMP\":{\"version\":{}}}\\n'; exec sleep 5");
        assert_eq!(run(&|| probe_egl_node(&ok_bin, "/dev/dri/renderD128")), Ok(()));

        let fail_bin = make(
            "fake-qemu-fail",
            "echo 'qemu-system-x86_64: egl: eglInitialize failed: EGL_NOT_INITIALIZED' >&2; exit 1",
        );
        let err = run(&|| probe_egl_node(&fail_bin, "/dev/dri/renderD129")).unwrap_err();
        assert!(err.contains("EGL_NOT_INITIALIZED"), "{err}");

        let slow_bin = make("fake-qemu-slow", "exec sleep 5");
        let err = run(&|| probe_egl_node_with_timeout(&slow_bin, "/dev/dri/renderD128", Duration::from_millis(80)))
            .unwrap_err();
        assert!(err.contains("timed out"), "{err}");

        let missing = dir.path().join("no-such-qemu");
        let err = probe_egl_node(&missing, "/dev/dri/renderD128").unwrap_err();
        assert!(err.contains("failed to launch QEMU probe"), "{err}");
    }

    #[test]
    fn vram_budget_bounds_3d_max_hostmem_and_blob_hostmem() {
        let ready = evaluate(facts(DEVICES, DISPLAYS, PROPERTIES, "6.14"));
        let mut cfg = gl(DisplayAdapter::Venus);
        cfg.vram_mib = Some(512);
        let built = args(&cfg, &ready).unwrap().unwrap();
        assert_eq!(built.device, "virtio-vga-gl,max_hostmem=512M,blob=true,hostmem=512M,venus=true");
        assert!(built.renderer.contains("512 MiB hostmem budget"), "{}", built.renderer);

        // Without blob support, an explicit OpenGL VRAM budget is refused honestly rather than overclaiming enforcement.
        let no_blob = evaluate(facts(DEVICES, DISPLAYS, "", "6.14"));
        let mut virgl = gl(DisplayAdapter::Virgl);
        virgl.vram_mib = Some(256);
        let refused = args(&virgl, &no_blob).unwrap_err();
        assert!(refused.contains("blob resource support"), "{refused}");
        // Leaving VRAM Automatic on a non-blob OpenGL host still starts normally.
        virgl.vram_mib = None;
        let default_virgl = args(&virgl, &no_blob).unwrap().unwrap();
        assert_eq!(default_virgl.device, "virtio-vga-gl");
        assert!(default_virgl.memory.is_none());
    }
}
