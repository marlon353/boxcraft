# Physical-host hardware validation

Unit tests, property tests, and hosted CI verify code logic and synthetic fixtures,
but they cannot prove that a real hypervisor boots a guest, confines its process,
isolates its network, persists snapshots across disks, or delivers remote frames and
input on physical hardware.

`scripts/validate-host.py` provides a reproducible, opt-in runner that probes the
local machine's real capabilities and executes every applicable disposable smoke lane
against isolated temporary libraries without touching user preferences
(`BOXCRAFT_CONFIG_DIR=""`), existing libraries, or host network/device configuration.

## Design rules

- **Disposable libraries only.** Every lane writes to a fresh temporary directory and
  tears down every guest process it starts.
- **Honest host probes.** The runner runs `boxcraft-cli host`, `boxcraft-cli check`,
  `boxcraft-cli gpu-readiness`, and (on Linux) `boxcraft-cli 3d-readiness` rather than
  inferring hypervisor or GPU support from the operating system alone.
- **Explicit skip vs pass vs fail.** Lanes targeting another OS are recorded as
  `skipped` with a reason and never counted as passing. On Linux, missing `/dev/kvm`
  fails KVM-requiring lanes unless `--allow-no-kvm` is passed explicitly.
- **Actual guest execution.** Boot/isolation, networking, snapshot, disposable,
  remote-console, REST, and VirtualBox snapshot lanes boot real minimal fixtures under
  KVM/QEMU and check observable guest outcomes rather than API return codes alone.

## Usage

Build the CLI and server binaries, then run the suite on a disposable physical host:

```sh
cargo build --locked -p boxcraft-cli -p boxcraft-server
python3 scripts/validate-host.py target/debug/boxcraft-cli target/debug/boxcraft-server
```

Useful flags:

- `--list` — list all validation lanes, categories, and target platforms.
- `--lane NAME` — run one or more specific lanes (repeatable).
- `--allow-no-kvm` — mark KVM-dependent lanes as `skipped` on runners without `/dev/kvm`.
- `--json-out PATH` — write the full structured JSON report (probes + per-lane timing and status).
- `--markdown-out PATH` — write a Markdown summary table for release or hardware check logs.
- `--timeout SECONDS` — per-lane timeout (default `300`).

Run the runner's own synthetic unit tests without any hypervisor:

```sh
python3 -m unittest discover -s scripts -p 'test_validate_host.py' -v
```

## Target physical-host matrix

| Host lane | Hypervisor / backend | Automated disposable lanes | Additional physical checks |
| --- | --- | --- | --- |
| Linux x86-64 (Intel / AMD / NVIDIA) | KVM + QEMU (seccomp + Landlock) | All 13 lanes in `scripts/validate-host.py` (8 real-guest lanes + 5 migration/remote lanes) | Real Linux guest Virgl/Venus 3D rendering on Intel/AMD/NVIDIA render nodes; guest clipboard/file/agent transfer; desktop offscreen & interactive focus check |
| macOS Arm64 (Apple silicon) | Virtualization.framework + QEMU (HVF/TCG) | Applicable cross-platform lanes (`network-isolation`, `multidisk-snapshots`, `disposable-overlays`, `vbox-snapshots`, `appliance-import`, `ova-export`, `disk-export`, `vmware-import`, `node-provider`) | Native Arm64 Linux & macOS guest boot via `Virtualization.framework`; `smoke-vbox-uefi-snapshots.py` with Arm64 EDK II; browser-to-Mac remote console |
| Windows x64 (and ARM64) | WHPX + Hyper-V | Host/check/GPU-readiness probes (`scripts/validate-host.py` skips Unix-only smoke scripts cleanly) | Hyper-V Gen 1/Gen 2 guest boot & KVP guest info; WHPX QEMU BIOS/UEFI disk boot; Hyper-V GPU partitioning (`gpu-readiness`) |

## Recorded validation runs

See [guest compatibility](GUESTS.md) for full OS installer and live-ISO boot tables.
Hardware validation runner baselines recorded directly on physical machines are logged below.

### Linux x86-64 KVM baseline (2026-12-25, commit `2a6ecc22`)

- **Host:** Linux `x86_64` (kernel `7.3.10`, 20 host CPUs, 63,965 MiB total RAM)
- **Backend:** `KVM` (API 12, `max_vcpus: 1024`, `available`); `boxcraft-cli check` passed
- **QEMU:** `11.1.1` (system, `seccomp_sandbox: true`, `landlock_sandbox: true`, `qemu_vnc: true`)
- **3D / GPU probes:** `3d-readiness` reported QEMU `vga_gl`/`pci_gl`/`egl_headless`/`blob`/`hostmem`/`venus` support with accessible render nodes `/dev/dri/renderD128` (`i915`, Intel Iris Xe) and `/dev/dri/renderD129` (`nvidia`, RTX A1000 Laptop GPU); `gpu-readiness` reported IOMMU enabled and `vfio_pci` available. Live Linux guest 3D rendering and VFIO passthrough execution were not run in this automated pass.

| Lane | Category | Boots guest | Status | Duration (s) | Detail |
| --- | --- | --- | --- | ---: | --- |
| `provider-session` | boot-and-isolation | yes | **passed** | 0.53 | Independent provider session persistence, seccomp (`Seccomp: 2`, `NoNewPrivs: 1`), confirmed power-off |
| `landlock-confinement` | boot-and-isolation | yes | **passed** | 0.43 | BIOS KVM + seccomp + Landlock VM/sibling/share filesystem barriers verified |
| `network-isolation` | networking | yes | **passed** | 13.27 | NAT vs Host-only IPv4/IPv6/DNS sentinel barriers and Internal library isolation verified |
| `multidisk-snapshots` | storage-and-snapshots | yes | **passed** | 0.83 | Atomic multi-disk + hardware-metadata checkpoints verified via real x86 BIOS INT 13h guest |
| `disposable-overlays` | storage-and-snapshots | yes | **passed** | 9.54 | Throwaway overlays isolated system and data disks across normal power-off and abrupt process kill |
| `remote-console` | remote | yes | **passed** | 4.42 | Authenticated HTTP remote console, `if_none_match` deduplication (908,988 B -> 205 B), `F2` framebuffer update, click/scroll/`release_keys`, and grant refusals |
| `rest-api` | remote | yes | **passed** | 12.92 | Loopback REST start, activity, pause, resume, and confirmed power-off on a KVM guest |
| `vbox-snapshots` | migration | yes | **passed** | 1.62 | Branched cold VDI snapshot import, historical RAM restore, QEMU boot markers, and firmware-change/online/traversal refusals |
| `appliance-import` | migration | no | **passed** | 0.21 | Guarded raw and stream-optimized VMDK OVF/OVA import |
| `ova-export` | migration | no | **passed** | 0.84 | OVA export/re-import round-trip and overwrite refusal |
| `disk-export` | migration | no | **passed** | 0.53 | Standalone VDI, VHD, and VMDK sector-verified export |
| `vmware-import` | migration | no | **passed** | 0.23 | Single-file sparse VMX/VMDK import and unsupported-layout refusals |
| `node-provider` | remote | no | **passed** | 1.72 | `pvesh` adapter checks against stub SSH |

**Result:** 13 passed, 0 failed, 0 skipped (8 real-guest lanes passed). macOS Arm64 and Windows x64/ARM64 hardware runner baselines remain pending.
