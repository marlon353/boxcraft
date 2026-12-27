# Bundled software

> This page is engineering documentation, not legal advice. It records what BoxCraft packages carry from other projects, under which terms, and what each release has to do so that those terms are met. Have it reviewed by counsel before the first public release that bundles QEMU, and read the [open questions](#open-questions-for-the-owner).

BoxCraft can ship an unmodified [QEMU](https://www.qemu.org/) with its packages, so a guest boots without installing anything else. QEMU is a separate program. BoxCraft starts it as a child process and talks to it over QEMU's documented control socket (QMP) and a VNC display socket. BoxCraft is never linked with QEMU, its firmware or its libraries, and shares no address space with them. The GPL calls putting separate programs side by side on one medium [mere aggregation](https://www.gnu.org/licenses/old-licenses/gpl-2.0.html#section2), which does not extend QEMU's licence to BoxCraft. Keep it that way: never link QEMU code or a QEMU library into a BoxCraft crate, and never copy QEMU source into this repository.

A package without a bundle carries no QEMU, and BoxCraft uses the one installed on the computer, as before. Where BoxCraft looks first is in [host setup](HOSTS.md#programs-boxcraft-runs).

## What a bundle contains

One pinned QEMU release for every platform: **QEMU 11.1.4**, from `https://download.qemu.org/qemu-11.1.4.tar.xz`, SHA-256 `2ec793f6eb71425797906837e05f7539df2ba580810d5bcfcbb06f2dc9b07458`, signed by the QEMU release manager's key `CEAC C9E1 5534 EBAB B82D 3FA0 3353 C9CE F108 B584` (Michael Roth). The build applies no patches.

| Component | Version | Upstream | Licence, as the source tree states it | Files in the bundle |
| --- | --- | --- | --- | --- |
| QEMU system emulators and qemu-img | 11.1.4 | [qemu.org](https://www.qemu.org/) | GPL-2.0-only as a whole (`LICENSE`); files without a notice are GPL-2.0-or-later; parts are LGPL-2.1-or-later, BSD or MIT, TCG mostly BSD or MIT | `bin/qemu-system-x86_64`, `-i386`, `-aarch64`, `qemu-img`, and on Linux the modules in `lib/qemu` |
| QEMU option ROMs | 11.1.4 | `pc-bios/optionrom` | GPL-2.0-or-later (file headers) | `kvmvapic.bin`, `linuxboot_dma.bin`, `multiboot_dma.bin`, `pvh.bin` |
| QEMU keymaps | 11.1.4 | `pc-bios/keymaps` | GPL-2.0-or-later (no notice, so QEMU's default) | `keymaps/` (the VNC server loads `en-us`) |
| SeaBIOS | 1.17.0 (`rel-1.17.0-0-gb52ca86e094d`, as built into the blob) | [seabios.org](https://www.seabios.org/) | LGPL-3.0-only ("the GNU LGPLv3 license" in each file; `COPYING.LESSER`) | `bios.bin`, `bios-256k.bin` |
| SeaVGABIOS | same SeaBIOS tree | `roms/seabios/vgasrc` | LGPL-3.0-only | `vgabios.bin`, `vgabios-stdvga.bin`, `vgabios-virtio.bin` |
| iPXE | as shipped in QEMU 11.1.4 | [ipxe.org](https://ipxe.org/) | GPL-2.0-or-later, some files also under the UBDL (`roms/ipxe/COPYING*`) | `efi-` and `pxe-` ROMs for e1000, e1000e, rtl8139 and virtio |
| EDK II (OVMF and ArmVirt) | `edk2-stable202408` per `roms/edk2-version` | [tianocore.org](https://www.tianocore.org/) | BSD-2-Clause-Patent, with OpenSSL and other included parts under their own licences | `edk2-x86_64-code.fd`, `edk2-i386-vars.fd`, `edk2-aarch64-code.fd`, `edk2-arm-vars.fd`, descriptors `60-edk2-x86_64.json` and `60-edk2-aarch64.json` |

No Secure Boot firmware, no firmware for other architectures and no other QEMU programs are kept. With a bundled QEMU, [Secure Boot](HOSTS.md#secure-boot) therefore still depends on firmware the system installed. To offer it from the bundle alone, the bundle would add `edk2-x86_64-secure-code.fd` and its descriptor `50-edk2-x86_64-secure.json` from the same QEMU build, which share `edk2-i386-vars.fd` and give **Supported, not enforcing**. **Enforcing** would also need a variables file with keys enrolled and a descriptor listing `enrolled-keys`. QEMU ships none, so it would have to be built, for example with virt-firmware's `virt-fw-vars`, and the enrolled certificates listed here with their source.

### Libraries that travel with QEMU

These are listed from the built binaries (`ldd` on Linux, `otool -L` on macOS, `ldd` in MSYS2 on Windows), not by guess. The build writes the list into the bundle's `LIBRARIES` and `COMPONENTS` files with exact package versions, and fails on a library whose licence nobody has recorded in `packaging/qemu/libraries.sh`.

Linux x86-64, built on Ubuntu 22.04 (the glibc 2.35 baseline of BoxCraft's Linux packages), as measured on 2026-12-20:

| Library | Ubuntu package and version | Licence |
| --- | --- | --- |
| libglib-2.0, libgmodule-2.0 | glib2.0 2.72.4-0ubuntu2.11 | LGPL-2.1-or-later |
| libpcre.so.3 (for glib) | pcre3 2:8.39-13ubuntu0.22.04.1 | BSD-3-Clause |
| libpixman-1 | pixman 0.40.0-1ubuntu0.22.04.1 | MIT |
| libslirp | libslirp 4.6.1-1ubuntu0.2 | BSD-3-Clause |
| libz | zlib 1:1.2.11.dfsg-2ubuntu9.2 | Zlib |
| libnettle, libhogweed | nettle 3.7.3-1build2 | LGPL-3.0-or-later OR GPL-2.0-or-later |
| libgmp (for hogweed) | gmp 2:6.2.1+dfsg-3ubuntu1 | LGPL-3.0-or-later OR GPL-2.0-or-later |
| libfdt | device-tree-compiler 1.6.1-1 | BSD-2-Clause OR GPL-2.0-or-later |

glibc stays with the system. libpulse (sound) and libusb (USB passthrough) are not bundled: only QEMU's `audio-pa` and `hw-usb-host` modules load them, from the system, when those features are used. The Linux bundle is 19 MiB as a .tar.xz and 235 MiB unpacked, most of it the two Arm64 EDK II flash images, which are 64 MiB each and mostly empty; its source archive is 148 MiB.

macOS and Windows link the same kinds of libraries from Homebrew and MSYS2; their exact lists come from the CI build of the bundle and are recorded in each bundle's `COMPONENTS` file.

## How a bundle is built

`packaging/qemu/build.sh` builds a bundle for the computer it runs on. It downloads the tarball and its signature, checks the pinned SHA-256 and that the signature is a valid one by the pinned key (kept in `packaging/qemu/release-key.asc`), and configures QEMU with only what BoxCraft uses: the x86-64, i386 and Arm64 system emulators, TCG, the host's accelerator (KVM, HVF or WHPX), VNC, slirp user networking, the VDI, VMDK, VHDX and VHD disk formats besides QCOW2 and raw, nettle for LUKS, the SPICE protocol headers for the clipboard channel, and on Linux 9p shares, the TPM device, PulseAudio and USB host modules. `--without-default-features` turns everything else off, and GTK, SDL, Cocoa, the D-Bus display and curses are disabled explicitly. The build records `qemu-system-x86_64 -display help` and fails if any window front end appears: QEMU in a bundle cannot open a window. On this Linux build it lists only `none`.

| Platform | Choice | Why |
| --- | --- | --- |
| Linux | Built from source on Ubuntu 22.04, libraries copied in with `$ORIGIN` run paths | The release packages are built there, so the bundle runs wherever they run. |
| macOS | Built from source with Homebrew's libraries, copied in with `@loader_path` names | The Homebrew bottle and other binary builds include the Cocoa display. |
| Windows | Built from source in MSYS2 UCRT64, its DLLs beside the programs | The known Windows binaries (Stefan Weil's installers) include the GTK and SDL displays. |
| Flatpak, from source | QEMU, libslirp, libfdt and the SPICE protocol headers as manifest modules, with the same configure options; glib, pixman, nettle and zlib come from the freedesktop runtime | Flatpak builds offline from pinned sources. |
| Flatpak, release bundle | The Linux tarball's bundle as it is | It repackages the same tarball as the AppImage, deb and rpm. |

The Linux, macOS and Windows package scripts take a bundle through `BOXCRAFT_QEMU_BUNDLE`. It lands in `lib/boxcraft/qemu` on Linux, `Contents/Resources/qemu` on macOS and a `qemu` folder beside `boxcraft.exe` on Windows. On macOS the system emulators alone are signed with `com.apple.security.hypervisor` and `com.apple.security.cs.allow-jit` (`packaging/macos/qemu.entitlements`); BoxCraft's own programs keep their entitlements unchanged.

swtpm, virtiofsd and xorriso are separate projects and are not bundled. The VirtIO drivers for Windows guests are bundled in part, see [the next section](#the-virtio-drivers-for-windows). Packages without them keep the TPM option and guided setup unavailable until the system provides them. In the Flatpak they stay unavailable, and so does Secure Boot, because the bundle keeps no Secure Boot firmware. Beyond the display, GPU and network permissions the Flatpak asks for `--device=kvm` and, for guest sound, `--socket=pulseaudio`. [What works in the Flatpak](HOSTS.md#flatpak) lists what was tried in the sandbox.

## The VirtIO drivers for Windows

Every package carries the Windows 10 and 11 drivers for x64 and Arm64 from the Fedora Project's [virtio-win](https://github.com/virtio-win/virtio-win-pkg-scripts) disc 0.1.302, which [the catalog pins](CATALOG.md#the-virtio-driver-disc-for-windows), so guided Windows setup has its drivers and guest agent without a download, on an x86-64 machine as on an Arm64 one. They are in `lib/boxcraft/virtio-win` on Linux, `Contents/Resources/virtio-win` on macOS and a `virtio-win` folder beside `boxcraft.exe` on Windows.

| What | From the disc | Size |
| --- | --- | --- |
| Drivers: every folder's `w10/amd64`, `w10/ARM64`, `w11/amd64` and `w11/ARM64`, without the `.pdb` debug symbols | unchanged files, in the disc's own folders | 18 MB |
| `virtio-win-guest-tools.exe`, `virtio-win-gt-x64.msi`, `guest-agent/qemu-ga-x86_64.msi` | unchanged | 46 MB |
| `virtio-win_license.txt` | unchanged | |

The whole disc is 837 MiB because it carries the same drivers built for each Windows release from XP to Server 2025, for x86, x64 and Arm64, each with its debug symbols. A guest that needs anything else gets the whole disc as before: `boxcraft-cli download virtio-win DIRECTORY`.

- **Licence.** `virtio-win_license.txt`, which travels with the files, is the BSD 3-Clause licence of Red Hat, Google, Virtuozzo and IBM. The Fedora Project's build is not the WHQL-signed build Red Hat sells, which has its own terms. The guest tools installer also carries the QEMU guest agent, under the GPL-2.0-or-later, whose source is QEMU's.
- **How it is built.** `packaging/virtio-win/extract.sh` (and the same steps in `packaging/windows/package.ps1`) takes the disc from `BOXCRAFT_VIRTIO_WIN_ISO` or downloads it, checks its SHA-256 against the pin, unpacks it (with bsdtar, xorriso or 7-Zip, whichever is installed) and copies out exactly the files `packaging/virtio-win/MANIFEST` lists, each checked against the SHA-256 recorded there. The disc keeps most drivers as hard links to another Windows version's copy, so it is unpacked whole into a temporary folder first. `BOXCRAFT_NO_VIRTIO_WIN=1` leaves the drivers out of a package.
- **How it is used.** BoxCraft builds the same manifest into its programs. Guided setup checks every bundled file against it, then makes a small driver disc of exactly those files with xorriso in a private temporary folder and attaches it in place of the downloaded disc. A package without the folder, or a development build, downloads the whole disc as before. A changed or missing file stops the install before a disk exists.

## Corresponding source

The GPL and LGPL require the complete corresponding source of what is distributed in object form. BoxCraft provides it the simplest way the licences allow: every bundle build also writes a source archive, `boxcraft-qemu-11.1.4-r<revision>-<os>-<arch>-source.tar`, holding

- the exact upstream QEMU tarball and its signature, which include the SeaBIOS, iPXE and EDK II sources the firmware was built from;
- BoxCraft's build scripts (`packaging/qemu`), the exact configure line (`CONFIGURE`) and build facts (`BUILD-INFO`);
- the source of every library copied into the bundle: the Ubuntu source packages (`.dsc`, upstream tarball and Debian changes) on Linux, the Homebrew source tarballs on macOS and the MSYS2 source packages on Windows;
- no patches, because none are applied.

GPL-2.0 section 3 counts offering the source "from the same place" as the binary as distributing it. Each release therefore publishes the source archive on the same GitHub release page as the packages that contain the bundle. The bundle also carries a written offer (`share/doc/boxcraft-qemu/SOURCE-OFFER`) for three years, which covers copies that travel on without that page, such as the Flatpak's OCI image.

### What a release must upload

For the source offer to be true, a release that ships any package with a QEMU bundle must, before it is published:

1. Build each platform's bundle with `packaging/qemu/build.sh` and keep its `SHA256SUMS`.
2. Upload, on the same release page as the packages, the `-source.tar` of every bundle that a package contains, unchanged.
3. Check that each package's `share/doc/boxcraft-qemu/SOURCE-OFFER` names an archive that is on that page.
4. Keep those archives available for at least three years after the last release that contains the bundle, even if the release page is later edited.

The package scripts enforce the first two mechanically: given a bundle without its source archive beside it they stop, and with one they copy the archive into `dist/release`, which the shared release workflow uploads with the packages. The release workflow (`.github/workflows/release.yml`) carries the same steps as required notes. The shared release workflow does not build bundles yet, so until it does, releases carry no QEMU.

## Where the notices appear

- **In the app.** About BoxCraft → **Third-party software** in the desktop, and `boxcraft-cli licenses` (`--show FILE` prints one licence text), list each bundled component with its version and licence, show the source offer and every licence text, and say which QEMU is in use. Without a bundle they say plainly that no QEMU is bundled. The host information in the desktop and `boxcraft-cli host` names the QEMU in use, its version and whether it is the bundled or the system copy.
- **In every package.** `NOTICE` beside BoxCraft's licences, and in the bundle `share/doc/boxcraft-qemu`: `COMPONENTS`, `LIBRARIES`, `SOURCE-OFFER`, `CONFIGURE`, `BUILD-INFO` and `licenses/`, which holds QEMU's `COPYING`, `COPYING.LIB` and `LICENSE`, `pc-bios/README`, `edk2-licenses.txt`, the SeaBIOS, iPXE and EDK II licence files from the source tree, and each library's own copyright file.
- **Trademark.** QEMU is a trademark of Fabrice Bellard (QEMU's `LICENSE`). BoxCraft names it to say what it runs and implies no endorsement.

![The Third-party software page on Linux in a build from source: no QEMU is bundled, and the page names the installed QEMU it runs](third-party.png)

## Rust crates

BoxCraft's own code is MIT OR Apache-2.0 (`LICENSE-MIT`, `LICENSE-APACHE`), and so is every BoxCraft crate. Neither BoxCraft nor the shared Craft release workflow generates a third-party notice file for the Rust crates compiled into BoxCraft today; [ATTRIBUTION.md](../ATTRIBUTION.md) asks for a review of transitive licences before binary distribution. One sibling app uses [cargo-about](https://github.com/EmbarkStudios/cargo-about) for this. That is a separate, open item, not part of the QEMU bundle.

## What was checked

On 2026-12-20, on a Linux x86-64 host with KVM:

- The Linux bundle was built twice with `packaging/qemu/build.sh` in an `ubuntu:22.04` container. `qemu-system-x86_64`, `qemu-system-i386`, `qemu-img`, the modules, the copied libraries and the firmware were bit-identical between the two builds; `qemu-system-aarch64` was not, so the build is not yet fully reproducible.
- `qemu-system-x86_64 -display help` lists only `none`.
- In a tarball layout (`lib/boxcraft/boxcraft-cli` with `lib/boxcraft/qemu` beside it) and with the system's QEMU, qemu-img and swtpm hidden from `PATH`, the unmodified CLI on a scratch library reported the bundled QEMU in `host`, created QCOW2 disks with the bundled qemu-img, booted Debian 13.8's installer under BIOS and under UEFI (the UEFI disk recorded the bundled `edk2-x86_64-code.fd`), took a snapshot of the running BIOS guest and restored it, and booted the QCOW2 disk alone into SeaBIOS 1.17.0. The screens were captured and looked at.
- `package.sh --formats tar` with `BOXCRAFT_QEMU_BUNDLE` put the bundle in `lib/boxcraft/qemu` and copied the source archive into the output folder. The Flatpak bundle manifest repackaged that tarball. Inside the sandbox, with the manifest's permissions and nothing else (`--share=ipc`, `--share=network`, `--socket=wayland`, `--socket=fallback-x11`, `--device=dri`, `--device=kvm`), the CLI found the bundled QEMU at `/app/lib/boxcraft/qemu` and booted the Debian 13.8 installer under UEFI. The test granted two folders at run time, one holding the ISO and one the scratch library; the desktop gets an ISO through the file chooser portal and keeps its library in the app's own folder. A guest started by the CLI stops when that `flatpak run` ends, because the sandbox ends with it. That run used the 26.08 runtime, because a BoxCraft built on that host needs a newer glibc than 25.08.
- The desktop's host panel, About page and **Third-party software** page were drawn offscreen with and without a bundle.

The macOS and Windows bundles are built by the `QEMU bundle` workflow (`.github/workflows/qemu-bundle.yml`); its run on pull request #118, which added it, built the Linux, macOS and Windows bundles on 2026-12-21. Neither has booted a guest from a package yet, and no package with a bundle has been signed or notarized. The from-source Flatpak manifest's libslirp, dtc, SPICE protocol and QEMU modules were built with the 25.08 SDK; that QEMU lists only the `none` display and carries the same notices. Its BoxCraft module was left out of that test, so no guest has booted from the from-source Flatpak.

## Open questions for the owner

These need a decision or counsel. Nothing here decides them.

1. **BoxCraft's own licence.** The repository's licence files say MIT OR Apache-2.0, and the GitHub repository is public. Aggregation does not change BoxCraft's licence either way, and a permissive or a closed BoxCraft can both ship QEMU beside it on these terms. Confirm the intended licence of public releases.
2. **Mac App Store.** The App Store's terms add usage rules that the GPL forbids adding (GPL-2.0 section 6), and App Store apps must be sandboxed, which QEMU with HVF has not been tested under. Distributing a bundled QEMU through the Mac App Store is therefore not recommended without counsel; Developer ID distribution with notarization has no such conflict.
3. **Who answers the written offer, and where.** `SOURCE-OFFER` points requests at the address in the package metadata or the security page. Name a durable contact that will exist for three years.
4. **EDK II version.** QEMU 11.1.4's `pc-bios/README` says the EDK II images were built at `edk2-stable202302` with OpenSSL 1.1.1s, while the tarball's `roms/edk2-version` and source tree are `edk2-stable202408` with OpenSSL 3.0.9. The firmware is compressed, so its version could not be read from the blobs. If the blobs are the older build, the tarball does not hold their exact corresponding source; ask upstream, or build EDK II from `roms/edk2` instead of shipping the prebuilt images. The bundle ships both the OpenSSL licence texts that apply (`edk2-licenses.txt` has the OpenSSL/SSLeay licence of 1.1.1, the tree has Apache-2.0 for 3.x).
5. **iPXE's UBDL.** Some iPXE files are under the UBDL as well as the GPL. It is an additional permission and the GPL terms are met regardless, but confirm.
6. **LGPL relinking on macOS and Windows.** The LGPL libraries (glib, nettle, gmp) are shipped as separate shared libraries that a user can replace, and their source is in the archive. Code signing and notarization stop a replaced library from loading in a signed app without re-signing; confirm that this is acceptable for LGPL-2.1 and LGPL-3.0 (the "installation information" requirement of LGPL-3.0 applies to consumer products and is the point to check).
7. **Code in macOS Contents/Resources.** The bundle sits where the request placed it, in `Contents/Resources/qemu`. Apple's guidance is to keep signed code in `Contents/MacOS`, `Helpers` or `Frameworks`; notarization of this layout is untested.
