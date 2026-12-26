# Guest compatibility

What was actually booted, on which host, and how far it got. Each section is one host on one date and one commit. A result covers only the media and the steps named in its row: an installer that reached its first screen says nothing about a finished installation. See [host setup](HOSTS.md) for what each host needs.

| Result | Meaning |
| --- | --- |
| Works | Reached a usable prompt or desktop with BoxCraft's defaults. |
| Works with settings | Reached one after a step BoxCraft does not offer by itself, named in the notes. |
| Partial | Booted, but something in the row could not be used or checked. |
| Does not boot | Never reached a usable screen. |
| Not tested | Needs media the owner supplies, or is not possible on this host. |

In the columns, **yes** means seen working, **no** means seen failing and **–** means not checked.

## Windows host, QEMU

Tested on 2026-12-20 on Windows 11 Pro with an Intel Xeon E3-1245 v5, QEMU 11.2.0 from the 2026-12-18 installer for Windows and the Windows Hypervisor Platform (`-accel whpx`), as [live ISOs](HOSTS.md#windows): read-only media, no disk and no network. Each guest ran through the same code the desktop's embedded console uses, driven by a test harness that sent keys and pointer events and saved the frames, which were then read. FreeDOS and Alpine also ran from `boxcraft-cli live` and were checked with `capture`, `send-key`, `power`, `status` and `activity`. 64-bit guests got 2 CPUs on Q35 with a USB tablet. 32-bit guests got 1 CPU on the legacy PC, whose only pointer was a PS/2 mouse then. The legacy PC has since gained a USB tablet and the console a held pointer, see [the pointer on the 32-bit profile](#the-pointer-on-the-32-bit-profile). The Pointer column of the 32-bit rows has not been rechecked on Windows. Downloads came from each project's own site and matched the published SHA-256 unless the notes say otherwise.

| Guest | Media | Firmware | Result | Display | Keys | Pointer | Shutdown | Notes |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| FreeDOS 1.4 | `FD14LIVE.iso` | BIOS, 32-bit | Works | yes | yes | – | – | Boot menu, then the live shell. `ver` typed after a reconnect to the CLI session. Powered off from the CLI. |
| Alpine Linux 3.25.1 | `alpine-standard-3.25.1-x86_64.iso` | BIOS | Works | yes | yes | – | yes, `poweroff` | Root login. `/proc/cpuinfo` names the host CPU and `nproc` says 2. Text console. |
| Alpine Linux 3.25.1 | same | UEFI | Works | yes | yes | – | yes, `poweroff` | `/sys/firmware/efi` exists. Also run from the CLI, where killing the CLI ended QEMU. |
| Debian 13.8 | `debian-13.8.0-amd64-netinst.iso` | BIOS | Works | yes | yes | – | – | Graphical installer's language list. Arrow keys moved the selection. |
| Debian 13.8 | same | UEFI | Works | yes | yes | yes | – | UEFI installer menu, then the graphical installer. A click selected a language row. |
| ReactOS 0.4.16 | `ReactOS-0.4.16-i386.iso` from `ReactOS-0.4.16-i386.zip` | BIOS, 32-bit | Works | yes | yes | no | – | LiveCD language page, and Enter went on to Run or Install. The PS/2 mouse moved by the console's pointer motion but not to the console's pointer position. |
| Haiku R1/beta6 | `haiku-r1beta6-x86_64-anyboot.iso` | BIOS | Works | yes | – | yes | – | **Welcome to Haiku!** after about 90 seconds. A click on **Try Haiku** opened the desktop. |
| KolibriOS 0.7.7.0-9282 | `kolibrios-0.7.7.0-9282-g2a21165b-en_US.iso` | BIOS, 32-bit | Works | yes | yes | – | – | Boot settings screen, then Enter reached the desktop. No checksum is published for these builds. A click without pointer motion does not move a PS/2 mouse, and motion was not tried. |
| Windows 11 Setup | `Windows11_Client_x64_en-us_26300_9457.iso` | UEFI, 4 GiB | Partial | yes | yes | yes | – | Enter at "Press any key to boot from CD or DVD", then **Select language settings** after about two minutes. A click on **Next** opened the keyboard page. Not taken further: the machine has no TPM or Secure Boot, which Setup checks later. |
| Tiny Core Linux 16.2 (x86) | `TinyCore-16.2.iso` | BIOS, 32-bit | Works | yes | yes | – | – | Desktop about 45 seconds after Enter at the boot menu, from `boxcraft-cli live` in the [Hyper-V pass](#windows-host-hyper-v), where this ISO does not boot. |
| Visopsys 0.9 | `visopsys-0.9.iso` from `visopsys-0.9-iso.zip` | BIOS, 32-bit | Works | yes | yes | – | – | Welcome screen in under 30 seconds, and Enter went on to the read-only notice. Same pass. No checksum is published. Hyper-V stops in its loader. |
| Redox OS 0.9.0 demo | `redox_demo_x86_64_2024-09-07_1225_livedisk.iso` | UEFI, 2 GiB | Works | yes | yes | – | – | Enter chose the display mode, then Enter at the login screen opened the desktop. Same pass. Under Hyper-V it takes no keys. |

Not tested on this host in this pass: installing to a disk, which QEMU on Windows offers from the CLI only (see below), networking, sound and Arm guests.

**Disk machines.** From the CLI on 2026-12-21, Alpine 3.25.1 (`alpine-standard-3.25.1-x86_64.iso`, 2 CPUs, 1 GiB, NAT, BIOS) was installed to a 4 GiB [QEMU disk](HOSTS.md#qemu-disk-machines-on-windows) with `setup-disk` in under a minute, booted from it with its marker file, and ran as a clone beside the original after an offline snapshot restore. On a UEFI disk with a supplied variables template the same ISO reached its login prompt.

## Windows host, Hyper-V

Tested on 2026-12-20 on Windows 11 Pro with an Intel Xeon E3-1245 v5 through [Hyper-V](HOSTS.md#windows): a temporary Generation 1 VM for BIOS and Generation 2 for UEFI, 2 CPUs, 1 or 2 GiB (4 GiB for Redox and Windows 11, 512 MiB or less for the old systems), an empty 8 GiB managed VHDX and the installer or live ISO. Each guest ran through the helper's `console` mode, which the desktop's embedded console uses: a test harness sent keys and pointer events over the same pipe and saved the frames, which were then read. The desktop window itself was not looked at. A first pass at commit `2d117cd` covered the free systems and Windows XP. All but Windows XP were run again, and Windows 2000 and 98 for the first time, at `4e5cfc5` with the adapter change of the same pull request as this section, and the rows describe that second run unless they name the first. Downloads came from each project's own site. FreeBSD, NetBSD, OpenBSD, DragonFly BSD, Haiku, Redox and Tiny Core matched their published checksums. The KolibriOS archive did not match the SHA-256 listed beside it on the build server. For the others no checksum of the file used was found, or it was not checked.

**Disk** means the guest listed or used the VHDX. **NAT address** means it got an address from the Default Switch, and *emulated* there means the machine was on the 32-bit profile, which gets the emulated DEC 21140 adapter in place of Hyper-V's synthetic one. A 64-bit system runs on that profile too: on Hyper-V it only selects BIOS and that adapter. **Shutdown** is the guest's own command. No run hung the helper or left a VM behind: every session ended with the guest's power-off or the console's **Power off**.

| Guest | Media | Generation | Result | Display | Keys | Pointer | Disk | NAT address | Shutdown | Notes |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| FreeDOS 1.4 | `FD14LIVE.iso` | 1 | Works | yes | yes | no | – | – | yes, `fdapm poweroff` | Live shell, `ver` answered. CuteMouse finds the PS/2 mouse, which the console does not drive. |
| ReactOS 0.4.16 | `ReactOS-0.4.16-i386.iso` | 1 | Works | yes | yes | no | yes | yes, emulated | no | Live desktop at 800 × 600 with Alt+N and Enter. `ipconfig` showed the address and `ping` reached the internet. With the synthetic adapter `ipconfig` lists no adapter. DiskPart listed the disk in the first pass. Shutting down stops at "It is now safe to turn off your computer", so use **Power off**. |
| Haiku R1/beta5 (x86-64) | `haiku-r1beta5-x86_64-anyboot.iso` | 1 | Partial | yes | yes | no | – | – | – | Enter on **Try Haiku** opened the desktop at 1024 × 768. Without a pointer nothing further was opened, so disk and network were not checked. |
| KolibriOS 0.7.7.0+8930 | `kolibri.iso` from `latest-iso.7z` | 1 | Partial | yes | – | no | – | yes, emulated | – | Desktop at 1024 × 768 with no key needed. The desktop is pointer driven. Its "You are now connected to the network" notice appeared in the first pass. |
| TempleOS 5.03 | `TempleOS.ISO` | 1 | Works | yes | yes | no | – | – | – | Command line at 640 × 480 after answering its two questions, and `DrvRep;` ran. Generation 1 has what it needs: a 64-bit processor with the CD on IDE. It has no network. |
| Minix 3.3.0 | `minix_R3.3.0-588a35b.iso` | 1 | Works | yes | yes | – | yes | – | yes, `poweroff` | Root login. `/dev/c0d0` exists. In the first pass `netconf` marked the emulated adapter (DEC Tulip 21140A) as detected. No address was configured. |
| 9front 11952 (amd64) | `9front-11952.amd64.iso` | 1 | Works | yes | yes | no | yes | yes, emulated | yes, `fshalt` | Text console: `ip/ipconfig` got an address and `ip/ping` reached the internet. With `vesa` the rio desktop came up at 1024 × 768, where the PS/2 mouse gets nothing. |
| Debian 3.1r8 "sarge" (2005, kernel 2.4.27) | `debian-31r8-i386-netinst.iso` | 1 | Works | yes | yes | – | yes | yes, emulated | no | Installer to the hostname question, which comes after DHCP, then its shell: `eth0` had the address and `/proc/partitions` listed the disk. Not installed. `halt` in the installer shell does not power off. |
| OpenBSD 8.0 | `cd80.iso` | 1 | Works | yes | yes | – | yes | yes | no | Installer shell. `sd0` and `hvn0` attach, `ifconfig hvn0 inet autoconf` got an address and `ping` reached the internet. The installer kernel halts and waits for a key after `halt -p`. The machine details name the guest as OpenBSD. |
| NetBSD 11.1 | `NetBSD-11.1-amd64.iso` | 1 | Works | yes | yes | – | yes | yes | yes, `shutdown -p now` | Installer and its shell. `dhcpcd` on `hvn0` got an address and `ping` reached the internet. |
| FreeBSD 15.2 | `FreeBSD-15.2-RELEASE-amd64-bootonly.iso` | 2 | Works | yes | yes | – | yes | yes | yes, `poweroff` | Installer shell at 1024 × 768. `da0` and `hn0` attach, `dhclient` got an address and `ping` reached the internet. The machine details show FreeBSD and the address. |
| DragonFly BSD 6.4.2 | `dfly-x86_64-6.4.2_REL.iso` | 1 | Partial | yes | yes | – | no | no | yes, `shutdown -p now` | Root shell from the live disc. The IDE disk attaches as `ad0` and every read times out. It has no driver for the synthetic adapter. The emulated one appears as `de0`, and `dhclient` got no address in 15 seconds. |
| Debian GNU/Hurd, ports netinst | `netinst.iso` | 1 | Partial | yes | yes | – | yes | no | – | Text installer and its shell. `/dev/hd0` reads. The installer reports "No network interfaces detected" with the emulated adapter too. |
| Redox OS 0.9.0 demo | `redox_demo_x86_64_2024-09-07_1225_livedisk.iso` | 2 | Partial | yes | no | no | – | – | – | The boot loader takes Enter and the login screen shows at 1024 × 768. Redox then takes no keys: Generation 2 has only Hyper-V's own keyboard and mouse. Under Generation 1, in the first pass, the firmware found nothing to boot on this disc. [Works in QEMU](#windows-host-qemu). |
| Tiny Core Linux 16.2 (x86) | `TinyCore-16.2.iso` | 1 | Does not boot | yes | – | – | – | – | – | The boot menu takes Enter. The 32-bit kernel then prints fault after fault with the Hyper-V drivers loaded and never reaches the desktop or a prompt. [Works in QEMU](#windows-host-qemu). |
| Visopsys 0.9 | `visopsys-0.9.iso` | 1 | Does not boot | yes | – | – | – | – | – | Stops at "Loading Visopsys" with an empty progress bar. [Works in QEMU](#windows-host-qemu). |
| Windows 11 Setup | `Windows11_Client_x64_en-us_26300_9457.iso` | 2 | Partial | yes | yes | yes | yes | – | yes, `wpeutil shutdown` | A key at "Press any key to boot from CD or DVD", then a click on **Next** opened the keyboard page. Shift+F10 opened a prompt where DiskPart listed the disk. Network off. Setup stops later at its TPM check. |
| Windows XP Professional SP3 (user-supplied media) | – | 1 | Works | yes | yes | no | yes | – | – | First pass only. Installed to the disk with the keyboard alone and booted from it to the desktop. Network off. A pointer needs Hyper-V's integration services for XP, which were not installed. |
| Windows 2000 Professional (user-supplied media) | – | 1 | Partial | yes | yes | – | yes | – | – | Text-mode Setup: Enter, F8 at the licence, and the partition list showed the 8190 MB disk. Not installed. Network off. |
| Windows 98 Second Edition (user-supplied media) | – | 1 | Partial | yes | yes | – | yes | – | – | 256 MiB. Choose **Boot from CD-ROM** within ten seconds. Setup partitioned the disk and asked to restart. Not taken further. Network off. |

Not tested on this host:

| Guest | Why |
| --- | --- |
| OS/2 Warp 4 (user-supplied media) | Its CD does not boot by itself and BoxCraft attaches no floppy image on Windows. |
| OpenIndiana, Slackware, AROS, MS-DOS | Not tried in this pass. |
| Installing any of the free systems | Only live systems and installers' first screens were run, as the notes say. |

### Hardware gaps on Hyper-V

Ordered by how many of the systems above each one touches.

1. **No pointer without a Hyper-V mouse driver.** The console drives only Hyper-V's synthetic mouse. ReactOS, Haiku, KolibriOS, 9front's rio, TempleOS, Redox, FreeDOS and Windows XP never open it, and Windows 2000 and 98 have no driver for it either. The PS/2 mouse of a Generation 1 VM was tried through `Msvm_Ps2Mouse` in ReactOS, Haiku and KolibriOS: Hyper-V passes on at most 255 counts per axis about once a second however the moves are sent, and two changes of a button inside the same second cancel out, so a move across the screen takes several seconds and a click more than one. That is not worth shipping. In [QEMU on the same host](#windows-host-qemu) a 64-bit guest gets a USB tablet and clicks land, and the 32-bit profile has since gained a tablet and a held pointer for PS/2-only guests, see [the pointer on the 32-bit profile](#the-pointer-on-the-32-bit-profile). Neither was tried on Windows in this pass.
2. **The network adapter.** Hyper-V's synthetic adapter is seen by Linux, FreeBSD, NetBSD, OpenBSD and current Windows. Nothing older has a driver, so a machine on the 32-bit profile now gets the emulated DEC 21140 adapter: ReactOS, 9front, Debian 3.1 and KolibriOS got an address through it and Minix detects it. DragonFly BSD and GNU/Hurd got none either way. It was not tried under the old Windows systems, which ran with the network off.
3. **Guests that do not start or cannot be typed into.** Tiny Core 16.2 (32-bit), Visopsys and Redox. All three run in QEMU on the same host, which is the answer for them as live systems. QEMU on Windows has disks and NAT from the CLI only, for BIOS machines, and these three were not tried on one.
4. **Shutdown that only halts.** ReactOS, the OpenBSD installer and the Debian 3.1 installer stop without powering off. The session stays open until **Power off**.
5. **The IDE disk in DragonFly BSD** times out on every read.
6. **No floppy drive.** OS/2 Warp 4 cannot start, and Windows 98 Setup's request for a boot disk cannot be met.

## macOS on Apple silicon

Tested on 2026-12-20 at commit 2d117cd on macOS 27.4, Apple silicon, with Apple Virtualization.framework. Every guest had 2 CPUs, 2 GiB of memory (4 GiB for openSUSE and Rocky), a 30 GiB managed disk made by `boxcraft-cli disk` and NAT. The guests ran in the helper's `disk-console` mode, which is the one the desktop's embedded console uses: frames were saved as PNG and read, and keys, pointer events and power commands were sent over the same channel by a test driver. The desktop window itself was not looked at. Downloads came from each project's own site and matched the published SHA-256 or SHA-512 unless the notes say otherwise.

| Guest | Media | Result | Display | Keys | Pointer | Disk | NAT address | Shutdown | Notes |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| Alpine Linux 3.25.1 | `alpine-virt-3.25.1-aarch64.iso` | Works | yes | yes | – | yes | yes | yes, `poweroff` | Kernel 7.3.9. The kernel lists the pointer device. Text console, so no pointer test. |
| Debian 13.8 | `debian-13.8.0-arm64-netinst.iso` | Works | yes | yes | yes | yes | – | yes, `poweroff` | Graphical installer. A click selected a language row. The installer loads its network driver at a later step than was reached. |
| Rocky Linux 10.3 | `Rocky-10.3-20261112.0-aarch64-boot.iso` | Works | yes | yes | yes | yes | yes | yes, **Shut down** | Anaconda installer with 4 GiB. |
| openSUSE Tumbleweed 20261216 | `openSUSE-Tumbleweed-NET-aarch64-Snapshot20261216-Media.iso` | Works | yes | yes | yes | yes | yes | – | YaST installer with 4 GiB. The installer ignores the **Shut down** request, so the guest was powered off. |
| Void Linux 20250202 (musl) | `void-live-aarch64-musl-20250202-base.iso` | Works | yes | yes | – | yes | yes | yes, **Shut down** | Live system, root login. |
| GNU Guix System 1.5.0 | `guix-system-install-1.5.0.aarch64-linux.iso` | Works | yes | yes | – | yes | yes | – | Installer and its root shell. Only a signature is published and it was not checked. The installer ignores the **Shut down** request. |
| OpenBSD 8.0 | `cd80.iso` | Works | yes | yes | no | yes | yes | yes, `halt -p` | Installer and its shell. The installer kernel has no driver for the pointer device. A full kernel was not tried. |
| OpenWrt 25.12.7 | `openwrt-25.12.7-armsr-armv8-generic-ext4-combined-efi.img.gz` | Works with settings | yes | yes | – | yes | yes | yes, `poweroff` | A ready-made disk image. BoxCraft cannot import one on macOS, so it was written over the managed disk by hand. OpenWrt serves DHCP on its only port by default: stop that before leaving it on NAT. |
| Ubuntu 26.04.1 minimal cloud image | `ubuntu-26.04-minimal-cloudimg-arm64.img` | Partial | yes | yes | – | yes | – | yes, **Shut down** | A ready-made disk image, converted to raw on another computer and written over the managed disk by hand. It booted from the disk to a login prompt. The image has no password and the cloud-init seed disc was not picked up, so nobody logged in. |
| FreeBSD 15.2 | `FreeBSD-15.2-RELEASE-arm64-aarch64-bootonly.iso` | Does not boot | no | – | – | – | – | – | The loader menu shows and takes keys. The picture stops when the kernel starts, and the virtual CPUs stay busy. Same with 1 CPU and 4 GiB. |
| NetBSD 11.1 | `NetBSD-11.1-evbarm-aarch64.iso` | Does not boot | no | – | – | – | – | – | The boot menu shows, then `GOP: PixelBltOnly pixel format not supported`. The picture stops and the virtual CPUs stay busy. |
| Redox OS 2026-11-18 | `redox_server_aarch64_2026-11-18_589_harddrive.img.zst` | Does not boot | no | – | – | – | – | – | Written over the managed disk by hand. The bootloader loads the kernel, then the picture stops. |
| Haiku hrev59642 | `haiku-master-hrev59642-arm64-mmc.zip` | Does not boot | no | – | – | – | – | – | Written over the managed disk by hand. The screen stays black. |
| 9front 11952 | `9front-11952.arm64.qcow2.gz` | Does not boot | no | – | – | – | – | – | Converted to raw on another computer and written over the managed disk by hand. No checksum was found to check. The machine stops within a second and the helper reports no error. |
| Debian 9.13 (2017, kernel 4.9) | `debian-9.13.0-arm64-netinst.iso` | Does not boot | no | – | – | – | – | – | GRUB shows. Starting the kernel ends the machine with "Internal Virtualization error. The virtual machine stopped unexpectedly." |

Not tested on this host:

| Guest | Why |
| --- | --- |
| Fedora 45, NixOS 26.11, Chimera Linux, Ubuntu installer discs | The test Mac had about 2 GiB free and these discs are 1.4 to 4.6 GiB. Rocky Linux stands in for the Anaconda installer. |
| OmniOS aarch64 preview (illumos) | The image starts from its own U-Boot firmware file. Virtualization.framework only starts its built-in UEFI. |
| postmarketOS | No generic UEFI Arm64 image was found on the project's site. |
| macOS guests | Not part of this pass. BoxCraft has since added them, from Apple's restore image: see [macOS guests](HOSTS.md#macos-guests-on-a-mac-with-apple-silicon). |
| Windows 11 on Arm | Not run here for the table. The test Mac's owner saw a black screen under Virtualization.framework. It installs through QEMU instead, see [Arm64 guests through QEMU on macOS](#arm64-guests-through-qemu-on-macos). |
| OS/2 Warp, classic Mac OS, old Windows | Proprietary media the owner supplies, and none of them is an Arm64 UEFI system. |
| ReactOS, FreeDOS, Haiku x86 and other x86 systems | Not Arm64 systems. See [x86 guests under software emulation](#x86-guests-under-software-emulation-on-macos). |

### What stops the guests that fail

- **No picture after the bootloader.** FreeBSD, NetBSD and Redox draw their boot menu through the firmware and lose the screen when the kernel takes over. Haiku never draws. The firmware's display can only be drawn through firmware calls and has no framebuffer a kernel can keep writing to, as NetBSD's message says. The only display device Virtualization.framework gives a generic guest is VirtIO graphics, so a guest needs its own VirtIO graphics driver, working this early, to show anything. Linux and OpenBSD have one.
- **No serial port to fall back on.** The framework offers a VirtIO console port and no UART. A test build of the helper logged that port to a file: FreeBSD wrote nothing to it. BoxCraft therefore has no way to show why such a guest stopped.
- **Old kernels.** Debian 9 ends the machine with a framework error as soon as its kernel starts. The framework's sentence goes to the helper's error output. Read from the code and not seen: once a frame has been drawn, the desktop reports only that the console ended.
- **Ready-made disk images.** Several systems ship only as a disk image. On a Mac with QEMU, `import-disk` now takes a VDI, VHD or sparse VMDK onto a QEMU disk, but a raw `.img` or a QCOW2 file is not accepted, and an Apple raw disk takes no import, so for those there is still no supported way to start one.

## Android PC media on an Apple silicon Mac

Checked on 2026-12-23 (macOS 27.4, QEMU software emulation): BoxCraft downloaded the [Bliss OS 14.10.3 FOSS ISO](CATALOG.md), verified the pinned SHA-256, recognised the x86-64 volume label, and proposed 2 CPUs, 4 GiB RAM, BIOS and standard VGA. A disposable live session with those settings displayed the ISO boot menu; keyboard input selected **VM and other options → No HW Acceleration**, after which the guest reached the graphical boot animation. It did not reach a usable Android home screen during the several-minute observation. On a separate manual installer start with an 8 GiB QCOW2 test disk, the image’s installer opened its partitioner and showed `/dev/sda` with 16,777,216 sectors (8 GiB); no partitions were written and the test disk was removed. The installer recommends at least 12 GiB of available guest space. This is **Partial**, not a completed Android installation or a verified desktop. Touch input, graphics acceleration, audio, networking, installed-system restart, and Arm64 Android guests are untested.

## Sound for older disk guests

If an older guest such as Windows XP has a driver for an Intel AC97 controller but not for Intel HD Audio, try **Settings → Sound → Sound model → AC97** with guest sound enabled. This is for x86 and x86-64 QEMU disk boots only. The guest must have its own driver. This is a setting to try, not a tested Windows XP audio result. It does not add a Sound Blaster or other ISA card for DOS software.

## Linux x86-64: unusual and old systems

In this section *Works with settings* means a setting other than the profile's default was needed, and it is named in the Settings column. Mainstream Linux and FreeDOS LiveCD runs are in [host setup](HOSTS.md#linux).

**Profiles.** *32-bit* is the legacy PC: i440FX chipset, IDE disk and CD, PS/2 keyboard and mouse, a USB tablet on a UHCI controller, Standard VGA, a 32-bit processor. The tablet was added after these runs. *64-bit* is Q35: SATA disk and CD, a USB tablet for the pointer, the VirtIO display. Both have an Intel e1000 network card when the machine is set to NAT, unless **Settings → Network → Network card** names the AMD PCnet. A 64-bit machine with **Settings → Storage → Disk controller** on IDE is the legacy PC with a 64-bit processor and its USB tablet. Both settings were added after these runs, see [the gaps](#hardware-gaps-on-linux).

Tested 2026-12-20 with BoxCraft 0.1.0 (commit `c7ffc69`, or `dc611fa` for the runs without a floppy), QEMU 11.1.1 with KVM, SeaBIOS 1.17.0 and QEMU's bundled edk2 firmware. Guests were created and driven from the CLI and watched through `capture`. "Disk" and "network" mean the guest listed the virtual disk or got an address from NAT. "Shut down" is the ACPI request from `power ID shutdown`. A dash means not checked.

| System and version | Settings | Result | Display | Disk | Network | Shut down | Notes |
| --- | --- | --- | --- | --- | --- | --- | --- |
| ReactOS 0.4.15 | 32-bit, BIOS, 1024 MiB | Works | 800 × 600 | Installed to it and booted from it | Address from NAT | Powers off | Live CD and boot CD. The installed system opens a New Hardware wizard for the guest agent channel, which it has no driver for. A machine labelled ReactOS is now made without the channel, see [the gaps](#hardware-gaps-on-linux). |
| Haiku R1/beta5, x86-64 | 64-bit, UEFI, 2048 MiB, 2 processors | Works | 1280 × 800 | - | - | Powers off | Booted to the desktop from the installer disc. Pointer exact. Not installed. BIOS not tried. |
| Haiku R1/beta5, 32-bit | 32-bit, BIOS, 1024 MiB | Works | 1280 × 800 | - | - | Powers off | Reached the installer's first window. Not installed. |
| KolibriOS 0.7.7.0+8930 | 32-bit, BIOS, 256 MiB | Works | 1024 × 768 | - | - | Ignored | Desktop from the live disc, with and without a disk attached. |
| AROS nightly 2026-12-14, pc-i386 | 32-bit, BIOS, 512 MiB | Works | 1024 × 768 | Listed, unformatted | - | Ignored | Wanderer desktop from the live disc. Not installed. |
| Redox OS 0.9.0 demo | 64-bit, UEFI, 2048 MiB | Works | 1280 × 800 | - | - | Ignored | Desktop, pointer exact, terminal opened. |
| 9front 11952, amd64 | 64-bit, BIOS, 1024 MiB | Works | 1024 × 768 | Listed | Address from NAT | Ignored | rio desktop from the disc. Pointer exact. Not installed. |
| OpenBSD 7.8, i386 | 32-bit, BIOS, 512 MiB | Works | Text | Listed | Address from NAT | Ignored | Installer shell from `cd78.iso`. Not installed. |
| DragonFly BSD 6.4.1 | 64-bit, BIOS, 1024 MiB | Works | Text | Listed | Address from NAT | Powers off | Root shell from the live disc. Not installed. |
| OmniOS r151060 (illumos) | 64-bit, BIOS, 2048 MiB | Partial | Text | Offered by the installer | - | Ignored | Text installer reached disk selection. Not installed. |
| Debian GNU/Hurd, ports netinst of 2026-03 | 32-bit, BIOS, 1024 MiB | Partial | Text | - | - | - | Boot menu and the installer's language screen only. |
| Minix 3.3.0 | 32-bit, BIOS, 512 MiB | Partial | Text | - | - | - | The live ISO reaches a login prompt. Started as an installer with a disk attached, it hangs at "Loading ramdisk". On the 64-bit profile the default menu entry panics for want of an IDE controller, and the AHCI entry was not tried. Not tried again with the disk controller set to IDE. |
| TempleOS 5.03 | 64-bit, BIOS, 1024 MiB, disk controller IDE, Standard VGA | Works with settings | 640 × 480 | Installed to it and booted from it | - | - | Retested on 2026-12-21 with `TempleOS.ISO` from templeos.org, which publishes no checksum. It needs a 64-bit processor and a CD on the legacy IDE ports. With the default SATA controller it stops in its debugger asking for the CD's I/O port, and the 32-bit profile hides 64-bit mode. With **Disk controller** on IDE it found the disk on the primary and the CD on the secondary IDE channel, installed itself, restarted from the disk and started from it again after a power off. It has no network. Typed through the desktop console. |
| Debian 3.1r8 "sarge", kernel 2.4.27 | 32-bit, BIOS, 256 MiB | Works | Text | Installed to it and booted from it | Address from NAT | Ignored | Installed from the netinst disc and started from the disk into its first-boot setup. |
| Tiny Core 17 | 32-bit, BIOS, 512 MiB | Works | 1024 × 768 | - | - | Ignored | Desktop from the disc. |
| SliTaz rolling | 32-bit, BIOS, 512 MiB | Works | 1920 × 1200 | - | - | - | Desktop from the disc, live session. |
| Puppy BookwormPup64 10.0.12 | 64-bit, BIOS, 2048 MiB, 2 processors | Works | 1280 × 800 | Listed | Card listed | Powers off | Desktop from the disc. Pointer exact. |
| FreeDOS 1.4 Floppy Edition | 32-bit, BIOS, 32 MiB, [floppy drive](STORAGE.md#use-floppy-images) | Partial | Text | Partitioned and formatted | - | - | Booted from the boot floppy and read the package disks, changed while it ran. The run ended with the installer reporting a missing file, most likely a disk changed too early by the test. |
| MS-DOS 6.22 (user-supplied media) | 32-bit, BIOS, 32 MiB, floppy drive | Works with settings | Text | Installed to it and booted from it | - | - | Installed from three floppies, each changed on the running guest. Network off. |
| Windows 3.1 on MS-DOS 6.22 (user-supplied media) | Same machine | Works with settings | 640 × 480, 16 colors | Installed to it | - | - | Installed from six floppies. In the desktop console the guest's pointer does not follow the host's, see below. |
| OS/2 Warp 4 (user-supplied media) | 32-bit, BIOS, 64 MiB, floppy drive, host and baseline processor | Does not boot | Text | - | - | - | The Installation Diskette and Diskette 1 load with the CD attached. At the prompt for Diskette 2 nothing happens after Enter, with a write-protected or a writable floppy. Not explained. |

Sound was not tried on any of them. Only Haiku x86-64 and Redox were started under UEFI.

### Not tested on Linux

| System | Why | Settings to try first |
| --- | --- | --- |
| Windows 95, 98 SE | Needs media | 32-bit, BIOS, 64 to 256 MiB, baseline processor, a disk of 8 GiB or less, the boot floppy for editions whose CD does not boot |
| Windows NT 4, 2000, XP | Needs media | 32-bit, BIOS, 128 to 1024 MiB, baseline processor for NT 4 with a 4 GiB disk |
| BeOS 5, NeXTSTEP or OPENSTEP for Intel, Novell NetWare, Solaris x86 before 10 | Needs media | 32-bit, BIOS, 64 to 256 MiB, baseline processor, boot and driver floppies where the CD does not boot |
| NetBSD 10.1 | The download failed twice | 32-bit or 64-bit, BIOS |
| MenuetOS, Visopsys, SerenityOS | No directly downloadable image was found on the project's own site | MenuetOS ships a floppy image: 64-bit, BIOS, floppy drive |

None of the old Windows systems, OS/2, DOS or NetWare ship a driver for the e1000 card, so expect no network there with the default card even when setup completes. The AMD PCnet card is the one to try: it was proven with FreeDOS only, see [the gaps](#hardware-gaps-on-linux).

### Hardware gaps on Linux

Ordered by how many of the systems above each one touches.

1. **The pointer on the 32-bit profile.** At the time of these runs that profile had a PS/2 mouse only, and the console sent the host pointer's position, which a PS/2 mouse can only take as movement. Under Windows 3.1 the guest's pointer ended far from the host's and left the screen on a jump. This is addressed, see [the pointer on the 32-bit profile](#the-pointer-on-the-32-bit-profile) below. Haiku 32-bit, AROS, SliTaz, Windows 3.1, OS/2 and old Windows have not been tried since.
2. **Two network cards.** The e1000 got an address in ReactOS, OpenBSD, DragonFly BSD, 9front and Debian 3.1. Systems older than about 2001 have no driver for it. **Settings → Network → Network card** or `--network-card pcnet` now gives a machine an AMD PCnet card instead. Proven on 2026-12-21 with the FreeDOS 1.4 LiveCD on the 32-bit profile with NAT: on the e1000 its `FDNET` finds no card and falls back to an NE2000 that is not there, and on the PCnet it loads the PCNTPK packet driver with the machine's MAC and mTCP's DHCP client gets 10.0.2.15. The LiveCD is read-only, so the DHCP client needed `MTCPCFG` pointed at a copy of `MTCP.CFG` on the RAM drive. The card was not tried with old Windows, OS/2 or NetWare. A Realtek RTL8139 or NE2000 choice was not added, because no guest here was shown to need one.
3. **Legacy disk controller on a 64-bit machine.** Closed by **Settings → Storage → Disk controller** or `--disk-controller ide`, which puts a 64-bit machine on the legacy PC: TempleOS now installs and runs, see its row. Such a machine has room for 1 data disk instead of 3, and a system installed on one controller may not start on the other. Minix 3.3.0 wants IDE as well and was not tried again.
4. **The guest agent channel.** ReactOS asks for a driver for it at first start, and old Windows would too. A machine whose guest label names DOS, OS/2, ReactOS or a Windows before 10 is now made without the channel, and **Settings → Devices → Guest agent** or `--guest-agent` decides it for any machine. Checked on 2026-12-21 that a machine labelled ReactOS starts without the channel's devices and one with the setting on starts with them, and that the ReactOS 0.4.16 Live CD reaches its desktop either way. The Live CD shows no wizard with the channel, so the wizard itself was not seen again: that needs an installed ReactOS, which was not repeated. Taking the channel away from a machine that had it moves the machine's later PCI devices up by one slot, which an installed system notices as hardware it already has drivers for.
5. **Shut down.** The request was ignored by KolibriOS, AROS, Redox, 9front, Tiny Core, Debian 3.1 and every installer environment. That is the guest's choice, and the console's Power off still works.
6. **Floppy speed.** The drive runs at the speed of a real one: about a minute for each full disk.

### The pointer on the 32-bit profile

Retested on 2026-12-20 on Linux with QEMU 11.1.1 and KVM, as live ISOs on the 32-bit profile, in the real desktop on a private X display with pointer input injected through XTest. The profile now has a USB tablet on a UHCI controller beside the PS/2 mouse, and the console [holds the pointer](CONSOLE.md#operating-the-embedded-console) for a guest that takes movement only. ReactOS matched the SHA-256 GitHub publishes for the release, FreeDOS the catalog's pin and Tiny Core its published MD5. KolibriOS came from its own build server, which publishes no checksum.

| Guest | Media | Pointer | How it was measured |
| --- | --- | --- | --- |
| ReactOS 0.4.16 | `ReactOS-0.4.16-i386.iso` | Exact, through the tablet | One click on **Next** advanced the LiveCD page and one on **Start** opened the menu. The guest's pointer was drawn within a pixel of the clicked spot, at (506, 447) and (31, 588) of 800 × 600. |
| KolibriOS 0.7.7.0+8930 | `kolibri.iso` from `latest-iso.7z` | Exact, through the tablet | A click on **Menu** opened it and a double click on the SHELL icon opened the shell, with the guest's pointer on the clicked spot. The click that also took the keyboard into the guest moved the pointer there but did not press the button. |
| FreeDOS 1.4 with CuteMouse | `FD14LIVE.iso` | Held by the console, chosen by itself | The guest uses the PS/2 mouse only. The first click hid the host pointer and the status line named Ctrl+Alt. Moving the mouse steered FreeDOS Edit's pointer to **File**, and a click opened that menu. The host pointer was back where it had been after Ctrl+Alt. |
| Tiny Core 17.1 | `TinyCore-current.iso` | Wrong until **View → Hold pointer in guest** is ticked | Its kernel drives the tablet but its X server reads every pointer as a mouse, so positions arrive as movement: a click at (512, 284) put the guest's pointer at (827, 0). With the pointer held, the mouse steered the guest's pointer onto the Terminal icon and a click opened a terminal. |

Windows 3.1 was not retried. It has no USB driver, so it is in FreeDOS's position. A guest that speeds the pointer up, as Tiny Core's X server does, moves its pointer further than the hand: that is the guest's setting.

## Arm64 guests through QEMU on macOS

Tested on 2026-12-20 on macOS 27.4, Apple silicon (M5 Max), with Homebrew's QEMU 11.1.4 on Apple's hypervisor ([how](HOSTS.md#arm64-live-isos-through-qemu-on-a-mac)), with the changes of the same pull request as this section. Live ISOs only, 2 CPUs, 1 or 2 GiB, UEFI, VirtIO graphics, no disk and no network. Frames came from `boxcraft-cli capture` and keys from `send-key`, except where the notes name the desktop's console in an [offscreen walk](SCREENSHOTS.md#look-at-the-desktop-without-a-screen). Every download matched its published SHA-256 or SHA-512. Every guest was ended with **Power off**. Haiku and Redox for Arm64 ship only as disk images, and QEMU disks on a Mac were not done at the time, so they were not tried again.

| Guest | Media | Result | Display | Keys | Pointer | Disk | NAT address | Shutdown | Notes |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| FreeBSD 15.2 | `FreeBSD-15.2-RELEASE-arm64-aarch64-bootonly.iso` | Works | yes | yes | – | – | – | – | Installer welcome in about 25 s with VirtIO graphics, and with the plain framebuffer in a manual QEMU run. Enter chose Install and reached the keymap list. Did not boot under Virtualization.framework. |
| NetBSD 11.1 | `NetBSD-11.1-evbarm-aarch64.iso` | Works | yes | yes | – | – | – | – | Boot menu in under 30 s, then the installer's language menu. Enter reached the install menu. VirtIO graphics. Under Virtualization.framework it stopped at "GOP: PixelBltOnly pixel format not supported". |
| Alpine Linux 3.25.1 | `alpine-virt-3.25.1-aarch64.iso` | Works | yes | yes | – | – | – | – | Started from the desktop with **Start from ISO**. Login prompt in under 25 s. `root` and `uname -m` typed in the console answered `aarch64`. Power off ended the session. |

**Windows 11 on Arm.** From the CLI on 2026-12-21 with QEMU 11.2.0, `Windows11_Client_arm64_en-us_26300_9457.iso` (build 26300.9457, Pro, no product key) was installed by [guided setup](GUIDED-SETUP.md#windows-on-arm-on-a-mac) to an 80 GiB QEMU disk with 4 CPUs, 8 GiB, UEFI, an NVMe disk, USB disc drives, the plain framebuffer and a TPM 2.0 from swtpm, with Setup's Secure Boot check skipped by the answer file. It took 23 minutes with no input. From the disk with the ISO detached it showed the lock screen, the typed password signed in and the desktop appeared at 800 × 600. Display, keys and pointer clicks worked through `capture`, `send-key`, `type-text` and `click`, and `power shutdown` powered it off. Windows reported the TPM as present, version 2.0 and ready. That install had no network: Windows has no driver for the VirtIO adapter, nor for `e1000e`, `igb` or `usb-net`, each tried in the installed guest. A second install the same day, with [the VirtIO driver disc that guided setup now downloads and attaches](GUIDED-SETUP.md#the-network-driver), took 26 minutes and had a network at its first start from disk with nothing typed in Windows: 10.0.2.15 from NAT, replies from the gateway and an HTTPS page fetched. No Secure Boot. Under Virtualization.framework the same media showed a black screen, as the test Mac's owner saw before this run; that was not repeated.

**Disk machines.** From the CLI on 2026-12-21, Alpine 3.25.1 Arm64 (`alpine-standard-3.25.1-aarch64.iso`, 2 CPUs, 1 GiB, NAT) was installed to a 4 GiB [QEMU disk](HOSTS.md#qemu-disk-machines-on-a-mac) with `setup-disk` in under a minute. It booted from the disk with its marker file and `nproc` said 2, and a clone ran beside the original with its own variables file. A UEFI disk had no snapshots then; offline snapshots of UEFI disks, with their variables, were added later, see [snapshots](STORAGE.md#take-and-restore-a-snapshot).

## x86 guests under software emulation on macOS

Tested on 2026-12-20 on top of commit 48b11a2 with the emulation changes of the same pull request as this section, on macOS 27.4, Apple silicon (M5 Max), with Homebrew's QEMU 11.1.4 under TCG. An Apple silicon Mac has no x86 hardware virtualization, so these guests run with every x86 instruction emulated. Each guest was a live ISO with BIOS firmware unless the notes say otherwise, with no disk and no network, which was all BoxCraft offered for an emulated machine at the time. Disk machines followed, see the end of this section. Frames were read with `boxcraft-cli capture` and keys sent with `send-key`, and the pointer and typed text went through the desktop's own console in an [offscreen walk](SCREENSHOTS.md#look-at-the-desktop-without-a-screen). No QEMU window opened. Times run from **Start from ISO** or `live`, or from the key that left the boot menu, to the screen named. Alpine and Haiku matched their published SHA-256. The ReactOS, KolibriOS and Tiny Core downloads were not checked against a checksum, and FreeDOS was a copy already on hand. The Shutdown column is about the guest's own shutdown: every guest here was ended with **Power off**.

| Guest | Media | Result | Display | Keys | Pointer | Disk | NAT address | Shutdown | Notes |
| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |
| FreeDOS 1.4 | `FD14LIVE.iso` | Works | yes | yes | – | – | – | – | Live environment shell about a minute after Enter. `ver` typed in the desktop's console answered. Pause, reset and power off worked. 1 CPU, 2 GiB. |
| ReactOS 0.4.16 (x86) | `ReactOS-0.4.16-i386.iso` | Partial | yes | yes | no | – | – | – | The live CD's language page in about 40 s. Tab and Enter moved the focus and opened the quit question. A click in the console moved the guest pointer away but did not press Next: a 32-bit machine had only a PS/2 mouse. With the tablet added since, clicks land, see the note below. 1 CPU, 1 GiB. |
| Haiku R1/beta6 (x86-64) | `haiku-r1beta6-x86_64-anyboot.iso` | Works | yes | – | yes | – | – | – | The Welcome window in about 25 s. A click on Try Haiku in the desktop's console opened the desktop. 2 CPUs, 2 GiB, BIOS. |
| KolibriOS (nightly, September 2025) | `kolibri.iso` from `latest-iso.7z` | Works | yes | – | – | – | – | – | Desktop in about 15 s with no key needed. 1 CPU, 512 MiB. |
| Alpine Linux 3.25.1 (x86-64) | `alpine-standard-3.25.1-x86_64.iso` | Works | yes | – | – | – | – | – | Login prompt in about 18 s under BIOS and about 20 s under UEFI. Text console, so no pointer test. 2 CPUs, 1 GiB. |
| Tiny Core Linux 17 (x86, 32-bit) | `TinyCore-current.iso` | Partial | yes | yes | no | – | – | – | Boot menu, then the desktop in under 25 s after Enter. A click in the console did not move the guest pointer: a 32-bit machine has only a PS/2 mouse. 1 CPU, 512 MiB. |

- **The pointer in 32-bit guests.** In these runs a 32-bit x86 machine was QEMU's `pc` model with a PS/2 mouse only. The console sent absolute positions, which a relative PS/2 mouse cannot follow, so clicks landed in the wrong place. 64-bit machines get a USB tablet and their clicks land where they are drawn. The `pc` model now has a tablet too and the console holds the pointer for a guest on the PS/2 mouse, as [measured on Linux](#the-pointer-on-the-32-bit-profile). On this Mac, with the same QEMU under emulation and the desktop's console in an offscreen walk, ReactOS 0.4.16 then took a click on **Next**, one on **Run ReactOS Live CD** and one on **Start**, each where it was drawn. Tiny Core was not tried again here, and a hand has not tried the held pointer in a Mac window.
- **Disk machines.** From the CLI on 2026-12-21, Alpine 3.24 x86-64 (`alpine-virt-3.24.1-x86_64.iso`, 2 CPUs, 1 GiB, NAT) was installed to a 4 GiB [QEMU disk](HOSTS.md#qemu-disk-machines-on-a-mac) under BIOS with `setup-disk`, which took about three minutes with its packages fetched through NAT. It booted from the disk in about 45 s with its marker file, an offline snapshot restore brought the earlier file back, and a clone ran beside the original. The same ISO reached its login prompt on a UEFI disk, with `efivarfs` mounted.
- **Speed.** These boot times are far shorter than the minutes TCG usually needs: the guests are small, and a recent Apple silicon CPU emulates one x86 core quickly. A full graphical desktop or an installer will be slower.
