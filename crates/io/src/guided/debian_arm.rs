//! Debian 13.8 arm64 netinst: the preseed of `debian.rs` on the Arm board's VirtIO disk, with UEFI.
use super::{Agent, Recipe, debian};
use boxcraft_model::Architecture;

pub static RECIPE: Recipe = Recipe {
    os: "Debian",
    release: "13.8 arm64 netinst",
    image: "debian-arm",
    sha256: "f4e05f67b5c74e3ff7b24c2a8f889960f9eb31fe0c1ac8513d27d5656958b6b3",
    arch: Architecture::Aarch64,
    cpus: 1,
    memory_mib: 1024,
    // The ARM64 UEFI atomic layout rejected 8 GiB and partitioned 9 GiB.
    disk_gib: 9,
    kernel: "/install.a64/vmlinuz",
    initrd: "/install.a64/initrd.gz",
    // Without `acpi=nospcr` the kernel takes the serial port QEMU's firmware tables name as its console,
    // and the installer draws there instead of on the screen.
    append: "priority=critical console=tty0 acpi=nospcr ---",
    online: None,
    agent: Agent::FirstBoot("deb.debian.org"),
    stage: debian::stage,
};
