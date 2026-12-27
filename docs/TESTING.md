# Mutation testing

Mutation testing checks whether the tests catch a small change to the code. The
initial scope is the appliance writer (`crates/io/src/appliance/export.rs`),
where ordinary tests cover the descriptor and archive that BoxCraft exports.
This is an opt-in local check, separate from the regular test suite and CI.

Install [cargo-mutants 27.1.0](https://mutants.rs/) as a separate command:

```sh
cargo install cargo-mutants --version 27.1.0 --locked
```

From the workspace root, as a normal user, check that the configured scope
selects at least one mutant, then run it. Use `--package boxcraft-io`: without a
package selection, the workspace defaults to building the desktop application,
not the package this check covers.

```sh
cargo mutants --package boxcraft-io --list
cargo mutants --package boxcraft-io --jobs 1
```

The baseline runs the package tests on unchanged source. If it fails, look at
the baseline log first; a broken baseline tells you nothing about the mutants.
The results and test logs are under `mutants.out`, which is not tracked in Git.

A missed mutation is a prompt to read the code and the existing tests, not a bug
report by itself. If a plausible change breaks behavior users rely on, write a
behavior test that fails with that change and passes without it. If the mutation
does not change observable behavior, record why instead of adding an assertion
about the implementation. Do not weaken a test to improve the score.

## Interrupted offline snapshot restore on Linux

The offline snapshot journal has a Linux process-death test for development and CI.
It uses `strace` with signal injection (5.16 or newer) to kill only a child test
process working on synthetic files in a temporary directory. Run it with:

```sh
BOXCRAFT_STRACE_REQUIRED=1 cargo test --locked -p boxcraft-io --lib killed_restore_and_recovery_never_publish_mixed_snapshot_files -- --nocapture
```

Install `strace` and run where it can trace its own child processes. Without the
flag, a normal test run skips this test when `strace` is not installed. This
checks retrying after process death around journal sync, rename and cleanup calls.
It does not simulate loss of power or test a real guest image.

## Physical-host hardware validation

CI verifies synthetic fixtures and cross-platform builds, not live hypervisor
execution on physical hardware. See [hardware validation](HARDWARE-VALIDATION.md)
for the reproducible disposable-library runner (`scripts/validate-host.py`) that
probes the local host and runs the applicable real-guest smoke lanes.
