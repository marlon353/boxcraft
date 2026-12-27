# Shared library plan

Use [storytold/craft-libs at the workspace revision](https://github.com/storytold/craft-libs/tree/7bff306ceab5b2a1d510a9372bb3ca81fb74c006/crates) before implementing another parser, protocol or widget. The root Cargo manifest pins one revision for every direct Craft dependency and aligns the [egui](https://github.com/storytold/egui) and [winit](https://github.com/storytold/winit) forks. Update them together with the lockfile and rerun the desktop smoke test.

## Active dependencies

| Component | BoxCraft use |
| --- | --- |
| craft-ui | Native shell, fonts, widget contracts, text and search fields, selectable and monospace text, buttons, links, dividers, grids, icons, badges, accessible names and theme follow |
| craft-fonts-build | Build-time embedding of optional `craft-fonts` interface faces (`CRAFT_FONTS_DIR`, `Embed::for_ui()`) into `boxcraft-ui-egui` alongside native on-demand system font fallback |
| craft-theme, craft-behavior | Suite appearance, type roles, variants, icon identifiers and window size defaults |
| craft-dialogs | Queued native ISO chooser with asynchronous answers |
| craft-settings | The per-user [preferences](ARCHITECTURE.md#preferences) in `config.toml`: the folder rules, a load that never fails, saves that keep comments and unknown keys, and the rename of a file that is not TOML. In the engine, so the CLI uses it too. It brings craft-host and craft-i18n, without their UI features, into the headless tree |
| craft-atomic | Durable replacement for the versioned inventory after validation and conflict checks |
| craft-xml | Strict namespace-aware XML parsing and escaping for Windows unattended answer files (`autounattend.xml`) and shared appliance parsers |
| craft-tar | OVA member inspection and POSIX ustar archive writing (`UstarWriter`) |
| craft-cpio | SVR4 `newc` CPIO archive writing and concatenated initrd overlay generation (`append_concatenated_newc`) for guided Linux installers |
| craft-iso9660 | Bounded ECMA-119 primary volume descriptor probing and El Torito boot-catalog inspection (`BIOS` / `UEFI` detection) without mounting or extraction |
| craft-osinfo | Bounded `osinfo-db` XML catalog parsing and directory browsing for OS installer references |
| craft-ovf | Bounded OVF 1.x/2.x descriptor reading, OVA container scanning, local filename validation, and OVF descriptor generation with optional extension sections |
| craft-qcow2 | Standalone QEMU QCOW2 v2/v3 disk image decoding (raw, sparse, zero-flagged, and deflate-compressed clusters) with upfront metadata budgets |
| craft-vdi | Standalone and differencing VirtualBox VDI 1.1 disk image decoding with shared chain layers and depth/metadata limits |
| craft-vhd | Fixed, dynamic, and differencing VHD disk image decoding with shared chain layers and depth/metadata limits |
| craft-vmdk | Stream-optimized and monolithic-sparse VMDK disk image decoding (standalone and differencing snapshot chains) |
| craft-vmx | Bounded VMware `.vmx` configuration parsing and VMDK disk layout validation |
| craft-libvirt-xml | Bounded libvirt QEMU/KVM domain XML parsing and local disk path validation |
| craft-vbox | Bounded VirtualBox `.vbox` settings and cold snapshot-tree parsing |
| craft-vt100 | Bounded line-oriented VT100 serial terminal screen emulator (`Screen`, `plain_lines`, `join_history`) in `boxcraft-engine` |
| craft-qmp | Bounded newline-delimited QEMU Machine Protocol (QMP) framing, message parsing, and input/control command builders in `boxcraft-host` |
| craft-rfb | RFB 3.8 handshake, raw framebuffer updates, resize/pointer-mode extensions, Shift-letter tracking, and QEMU extended clipboard decoding in `boxcraft-host` |
| craft-http-server | Bounded HTTP/1.1 request head/body parsing, single-request response writing, private bearer-token file management, constant-time token comparison, and loopback `Host` checks for `boxcraft-cli rest` and `boxcraft-server web` |
| craft-jsonrpc | Line framing, request validation, error envelopes and batches for the read-only CLI endpoint |
| craft-http-url | Bounded HTTP/HTTPS URL and browser origin validation in `boxcraft-remote` for `boxcraft-web` and `boxcraft-server web` |
| craft-web-host, craft-web-api | Host-page message bridge (`boxcraft:ready`) and read-only `window.boxcraft` status surface in `apps/boxcraft-web` |
| craft-mcp | The [automation roots](MCP.md#host-files-and-the-automation-roots) of the MCP server: a host path a tool names is made absolute, has its links followed and must lie inside a read or write root |
| craft-mcp-server | [Local MCP](MCP.md) negotiation, bounded stdio, typed tool schemas, resources and PNG image results, following the DeckCraft and CADCraft server pattern |
| craft-zip | Read the named ISO from the verified FreeDOS archive with an output size limit. Write the support bundle |
| craft-gzip | Bounded raw deflate, zlib, and multi-member gzip compression/decompression (used transitively by `craft-qcow2` and `craft-rfb`, and directly in codec tests) |
| craft-png | Save a guest framebuffer as a full-resolution RGBA screenshot and decode bounded 8-bit RGBA snapshot previews (`read_8bit_rgba`) |
| craft-pcap | Summarize a finished [traffic capture](CONSOLE.md) in `boxcraft-io`: frame count, first and last frame time, bytes on the wire and the most common protocols, for the desktop's Traffic captures page, `capture-traffic list` and the MCP `capture_summaries` tool. The file is read whole within the 256 MiB capture limit and the reader keeps its own frame and inventory caps. A file damaged before its end gives the reason, not counts; one cut at the size limit is counted without its cut last frame. No frame, address or name leaves the summary |
| craft-xtask | Workspace metadata, layer checks and shared tooling conventions |
| craft-design-lint | `cargo xtask widgets`: the suite's `clippy.toml` list of stock egui widgets, tooltips and raw colours, and the count of literal sizes, colour constants and style changes in the desktop, held at a baseline (0 findings) |
| craft-update | Help → **Check for Updates…**: the release check against GitHub, its dialogs on a craft-ui dialog host, and the self-update helper. On request, and at start only when the preferences turn that on. Its resumable downloader (`Http::download`, without the `ui` feature) also fetches the pinned catalog images and the driver disc in `boxcraft-io` ([CATALOG.md](CATALOG.md)). It needs ureq 3.5, whose `_ring` feature 3.6 dropped, so the lockfile holds ureq there |
| craft-platform | Showing a folder in the system file manager, and the host clipboard of the console |
| craft-nightly | The `nightly-v1` build flavor: launch profile, profile root validation and the isolated nightly paths ([preferences](ARCHITECTURE.md#preferences)) |
| craft-menu, craft-keymap | The macOS system menu bar. The manager's shortcuts are craft-keymap chords: Ctrl on Linux and Windows, Command on a Mac, where the menu items carry them |
| craft-testkit | Dev-dependency only, with its `prop` feature: the proptest configuration of the property tests in `boxcraft-io`, `boxcraft-model` and `boxcraft-remote`, with a fixed seed, `PROPTEST_CASES` and no regression files |

## Integrate when a consumer exists

These entries are candidates at the pin. Confirm each feature, direction, resource limit and target in a small round-trip test before enabling it. Keep heavy codec features optional and outside the headless inventory path.

| Matrix area | Reuse | First check |
| --- | --- | --- |
| LIB, HOST | craft-i18n, craft-window | Resolve translations, restore a window |
| VM, DISK | craft-file-formats, craft-sniff, craft-mime, craft-browse, craft-docpath | Identify supported content, mark unknown media honestly, reject imported references outside the approved source root |
| VM, OPS | craft-codepage, and more of craft-xml, craft-zip and craft-tar | Preserve foreign XML names, decode metadata and enforce cumulative extraction limits |
| API | craft-ipc, craft-control-protocol, craft-control, craft-automation | Authenticate a local client and restrict tools to allowed actions, paths and machines. Keep guest commands separate from UI automation. |
| VIEW | craft-frame, craft-gpu, craft-gpu-wgpu, craft-gpu-yuv | Convert a framebuffer with correct stride and color, update dirty regions and bound GPU memory |
| VIEW, GUEST | craft-image-codecs, craft-jpeg, craft-webp | Encode a screenshot, decode the preview under limits and negotiate clipboard formats |
| VIEW, DEV | craft-audio, craft-audio-dsp, craft-video, craft-media | Capture PCM, resample, encode Opus and VP8, and mux WebM. Exercise timestamp drift, backpressure, interrupted finalization and playback before considering other codecs. |
| REM, OPS | craft-trace, craft-time, craft-csv | Redact support traces, record timestamps and export measurements |
| HOST, OPS | craft-ui-test-kit | Exercise hostile inputs, keyboard workflows, screenshots, accessibility and platform-specific checks |

## Gaps and decisions

- No complete shared KVM, Hyper-V, Apple VM provider or device model was identified. Use safe Rust wrappers and documented native interfaces. The KVM proof uses `kvm-ioctls`. QEMU is a separately installed runtime.
- Standalone disk image readers (`craft-qcow2`, `craft-vdi`, `craft-vhd`, `craft-vmdk`), VM metadata/appliance crates (`craft-ovf`, `craft-vmx`, `craft-libvirt-xml`, `craft-vbox`), ISO/CPIO/osinfo crates (`craft-iso9660`, `craft-cpio`, `craft-osinfo`), and console/HTTP wire protocols (`craft-vt100`, `craft-qmp`, `craft-rfb`, `craft-http-server`) now live in `storytold/craft-libs`. UDF optical filesystems and VHDX disk images are not yet implemented; TAR listing does not check appliance signatures.
- The catalog uses `ureq` with `rustls` for HTTPS and `sha2` for pinned digests. Guest agent transports, virtio, RDP, SPICE, SSH, network emulation and vSphere APIs need dedicated adapters. Use native services or established implementations for authentication, secrets, TLS, disk encryption, TPMs and signing.
- Follow the suite's format ownership pattern when a reusable implementation emerges. Add tests and documentation at the shared layer, pin its merged revision, then delete the app-local duplicate.
