#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod linux {
    use boxcraft_engine::{Architecture, Firmware, Manager};
    use criterion::{BatchSize, Criterion, Throughput};
    use std::fs::File;
    use std::io::Write;

    pub fn run() {
        const BLOCK: usize = 1024 * 1024;
        const BLOCKS: usize = 16;
        let fixture = tempfile::tempdir().expect("benchmark fixture directory");
        let source = fixture.path().join("synthetic.raw");
        {
            // Original generated fixture: 16 MiB of nonzero bytes, not a bootable image.
            let mut file = File::create(&source).expect("create synthetic raw disk");
            let block = vec![0x5a; BLOCK];
            for _ in 0..BLOCKS {
                file.write_all(&block).expect("write synthetic raw disk");
            }
        }

        let mut criterion = Criterion::default().configure_from_args();
        let mut group = criterion.benchmark_group("disk_import");
        group.throughput(Throughput::Bytes((BLOCK * BLOCKS) as u64));
        group.bench_function("raw_16_mib_to_managed_qcow2", |bench| {
            // Keep the source and destination on the same temporary filesystem. New library per
            // run so registration cannot grow the inventory or reuse the previous output.
            bench.iter_batched_ref(
                || {
                    let folder = tempfile::tempdir_in(fixture.path()).expect("benchmark output directory");
                    let manager = Manager::open(Some(folder.path().join("library.json"))).expect("new scratch library");
                    (folder, manager)
                },
                |(_, manager)| {
                    manager
                        .import_standalone_disk(&source, None, Architecture::X86_64, Firmware::Bios, None)
                        .expect("import synthetic disk (qemu-img is required)")
                },
                BatchSize::PerIteration,
            );
        });
        group.finish();
        criterion.final_summary();
    }
}

fn main() {
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    linux::run();
    #[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
    {
        eprintln!("This benchmark needs Linux x86-64 and qemu-img.");
        std::process::exit(2);
    }
}
