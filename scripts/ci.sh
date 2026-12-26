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

# Run one ignored test by exact name, failing loudly if a rename makes the filter match nothing.
run_ignored() {
  local pkg="$1" test_name="$2"
  shift 2
  local listed
  listed=$(cargo test --locked -p "$pkg" "$@" "$test_name" -- --ignored --exact --list)
  if ! grep -Fxq "$test_name: test" <<< "$listed"; then
    printf 'Expected ignored test not found in %s (%s): %s\n' "$pkg" "$*" "$test_name" >&2
    exit 1
  fi
  cargo test --locked -p "$pkg" "$@" "$test_name" -- --ignored --exact
}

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
step 'Verify QEMU guest network-isolation barriers across NAT, Host-only and Internal'
if [[ -n "${GITHUB_ACTIONS:-}" && -c /dev/kvm ]]; then
  sg kvm -c "python3 scripts/smoke-network-isolation.py '$cli' --skip-no-kvm"
else
  python3 scripts/smoke-network-isolation.py "$cli" --skip-no-kvm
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
run_ignored boxcraft-engine storage::removing_with_files_deletes_only_owned_data_and_refuses_what_is_not_boxcrafts --test it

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
run_ignored boxcraft-io storage::tests::disposable_overlays_leave_the_disk_alone_and_a_foreign_entry_is_refused --lib
step 'Run Linux-CI ignored tests covering QEMU disks, snapshots, locks, firmware, clipboard and UI import'
for test_name in \
  storage::tests::a_qcow2_disk_is_created_snapshotted_grown_cloned_exported_and_deletable \
  storage::tests::a_qcow2_snapshot_tree_follows_restores_deletes_renames_pruning_and_hand_made_snapshots \
  storage::tests::a_uefi_snapshot_restores_its_variables_with_its_disk; do
  run_ignored boxcraft-io "$test_name" --lib
done
run_ignored boxcraft-host console::qemu::clipboard_text_crosses_qemu_only_in_the_allowed_direction --lib
for test_name in \
  network::tests::busy_disk_refuses_changes_and_clones_have_no_listeners \
  raw::tests::an_attached_disk_fixes_its_profile_and_previews_without_starting \
  storage::tests::a_kept_disk_is_restored_in_place_with_its_saved_definition \
  storage::tests::data_disks_are_staged_leased_attached_refused_by_snapshot_and_clone_and_deleted; do
  run_ignored boxcraft-engine "$test_name" --lib
done
for test_name in \
  storage::disk_roundtrip_snapshot_and_exclusive_access \
  storage::automatic_snapshots_prune_only_older_automatic_ones \
  storage::a_refused_start_leaves_the_automatic_snapshots_alone \
  storage::resize_grows_a_disk_refuses_snapshots_and_finishes_after_an_interruption \
  storage::detached_qemu_blocks_library_changes_and_snapshots \
  storage::clone_is_an_independent_copy_of_current_disk_sectors \
  storage::efi_clone_has_a_separate_variable_store \
  storage::a_secure_boot_change_replaces_the_variables_file_only_when_confirmed_and_keeps_the_old_one \
  storage::failed_inventory_commit_recovers_only_the_published_machine_and_clone \
  storage::interrupted_clients_release_locks_without_unlinking_lock_files \
  storage::snapshot_does_not_overwrite_a_replaced_image_or_use_an_abandoned_stage; do
  run_ignored boxcraft-engine "$test_name" --test it
done
run_ignored boxcraft-ui-egui existing::tests::import_copies_a_synthetic_machine_in_the_background_and_leaves_its_source_alone --lib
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
