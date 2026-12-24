# BoxCraft benchmarks

This workspace measures operations without adding Criterion to the application. The first benchmark imports a generated 16 MiB raw disk into a new managed QCOW2 library. It includes opening the source, converting/copying the image and saving the library, but excludes generating the fixture, creating the scratch library and removing it. It does not boot a guest, need KVM or read any existing library.

On Linux x86-64, install `qemu-img` (for example, from `qemu-utils`) and make sure the temporary filesystem can hold the input and the imported disk. Run these from the repository root:

```sh
cargo bench --locked --manifest-path benchmarks/Cargo.toml --bench disk_import -- --test
cargo bench --locked --manifest-path benchmarks/Cargo.toml --bench disk_import -- --save-baseline before
# After changing the code, use the same machine and temporary filesystem:
cargo bench --locked --manifest-path benchmarks/Cargo.toml --bench disk_import -- --baseline before
```

The test command exercises the import once. Compare measurements on the same host with the same QEMU and filesystem; shared CI times are not a pass/fail gate. Reported throughput uses the input length, not the rounded capacity of the resulting disk.
