#!/usr/bin/env bash
# The CI gate. .github/workflows/ci.yml runs it on Linux, Windows and macOS through the suite's
# shared gate workflow, beside a lint leg (cargo fmt and cargo clippy). Run it locally the same
# way: scripts/ci.sh
#
# Linux needs qemu-img and OVMF, and for the provider smoke test a usable /dev/kvm with
# qemu-system-x86_64 and SeaBIOS (it skips without KVM).
set -euo pipefail
# No preferences file of the person running this decides what a new machine gets.
export BOXCRAFT_CONFIG_DIR=
cd "$(dirname "$0")/.."

if [[ "$(uname -s)" != Linux ]]; then
  cargo test --locked --workspace
  exit
fi

bin="${CARGO_TARGET_DIR:-target}/debug"
cli="$bin/boxcraft-cli"
step() { printf '\n==> %s\n' "$*"; }

cargo build --locked -p boxcraft-cli -p boxcraft-server

step 'Verify independent provider sessions and managed guest lifetime'
if [[ -n "${GITHUB_ACTIONS:-}" && -c /dev/kvm ]]; then
  sudo udevadm settle --timeout=15
  stat -c 'KVM device: %A %U:%G' /dev/kvm
  # Run as the unprivileged job user with its runner-only KVM group.
  sudo usermod -aG kvm "$(id -un)"
  sg kvm -c "python3 scripts/smoke-provider.py '$cli' '$bin/boxcraft-server' --skip-no-kvm"
  step 'Verify authenticated HTTP remote console grants, deduplicated frames and guest input'
  sg kvm -c "python3 scripts/smoke-remote-console.py '$cli' '$bin/boxcraft-server' --skip-no-kvm"
else
  python3 scripts/smoke-provider.py "$cli" "$bin/boxcraft-server" --skip-no-kvm
  step 'Verify authenticated HTTP remote console grants, deduplicated frames and guest input'
  python3 scripts/smoke-remote-console.py "$cli" "$bin/boxcraft-server" --skip-no-kvm
fi
step 'Send real requests to the local REST API and drive a guest with it'
if [[ -n "${GITHUB_ACTIONS:-}" && -c /dev/kvm ]]; then
  sg kvm -c "python3 scripts/smoke-rest.py '$cli' --skip-no-kvm"
else
  python3 scripts/smoke-rest.py "$cli" --skip-no-kvm
fi
step 'Read and control a fake pvesh node through a stand-in for ssh'
python3 scripts/smoke-node.py "$cli"
step 'Compare imported OVA and OVF disk contents'
python3 scripts/smoke-appliance.py "$cli"
step 'Verify standalone VDI import'
python3 scripts/smoke-vdi-import.py "$cli"
step 'Compare standalone VHD imports and reject unsafe variants'
python3 scripts/smoke-vhd-import.py "$cli"
step 'Verify managed disk removal and Trash safeguards'
removal_test=storage::removing_with_files_deletes_only_owned_data_and_refuses_what_is_not_boxcrafts
removal_tests=$(cargo test --locked -p boxcraft-engine --test it "$removal_test" -- --ignored --exact --list)
if ! grep -Fxq "$removal_test: test" <<< "$removal_tests"; then
  printf 'Expected ignored integration test not found: %s\n' "$removal_test" >&2
  exit 1
fi
cargo test --locked -p boxcraft-engine --test it "$removal_test" -- --ignored --exact

cargo build --locked --workspace
cargo xtask layers
cargo xtask parity
cargo xtask widgets

step 'Verify standalone sparse VMDK import'
python3 scripts/smoke-vmdk-import.py "$cli"
step 'Verify cold native VirtualBox machine import'
python3 scripts/smoke-vbox-import.py "$cli"
step 'Verify cold VMware machine import and its refusals'
python3 scripts/smoke-vmware-import.py "$cli"
step 'Verify atomic multi-disk and hardware-metadata checkpoints'
python3 scripts/smoke-multidisk-snapshots.py "$cli"
step 'Check the overlays of a disposable run against real qemu-img'
cargo test --locked -p boxcraft-io disposable_overlays_leave_the_disk_alone_and_a_foreign_entry_is_refused -- --ignored
step 'Verify that a disposable run keeps the disks unchanged'
if [[ -n "${GITHUB_ACTIONS:-}" && -c /dev/kvm ]]; then
  sg kvm -c "python3 scripts/smoke-disposable.py '$cli' --skip-no-kvm"
else
  python3 scripts/smoke-disposable.py "$cli" --skip-no-kvm
fi
step 'Compare VDI, VHD and VMDK disk exports'
python3 scripts/smoke-disk-export.py "$cli"
step 'Round-trip a cold OVA export and check its sectors'
python3 scripts/smoke-ova-export.py "$cli"
step 'Round-trip a cold loose OVF export and check its sectors'
python3 scripts/smoke-ova-export.py "$cli" --loose-ovf

export BOXCRAFT_QEMU_REQUIRED=1
cargo test --locked --workspace
