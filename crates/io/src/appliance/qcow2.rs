//! Standalone QEMU QCOW2 v2/v3 reader backed by `craft-qcow2`.
use super::Error;
use super::raw::{MAX_DISK, TOO_LARGE};
use std::fs::File;
use std::io::{self, Read, Seek};

fn map_error(err: craft_qcow2::Error) -> Error {
    match err {
        craft_qcow2::Error::TooLarge { .. } => TOO_LARGE,
        craft_qcow2::Error::Backed => {
            Error::Appliance("QCOW2 disks with a backing file cannot be imported; flatten the disk first")
        }
        craft_qcow2::Error::Encrypted => Error::Appliance("Encrypted QCOW2 disks cannot be imported"),
        craft_qcow2::Error::InternalSnapshots => Error::Appliance(
            "QCOW2 disks with internal snapshots cannot be imported directly; flatten or remove snapshots first",
        ),
        craft_qcow2::Error::Dirty => {
            Error::Appliance("QCOW2 disk is marked dirty or in use; power off and check the image first")
        }
        craft_qcow2::Error::Corrupt => Error::Appliance("QCOW2 disk is marked corrupt and cannot be imported"),
        craft_qcow2::Error::ExternalDataFile => {
            Error::Appliance("QCOW2 disks with an external data file cannot be imported; flatten the disk first")
        }
        craft_qcow2::Error::UnsupportedCompression => {
            Error::Appliance("QCOW2 compression type is not supported; decompress or flatten the disk first")
        }
        craft_qcow2::Error::ExtendedL2 => {
            Error::Appliance("QCOW2 disks with extended L2 entries cannot be imported; convert the disk first")
        }
        craft_qcow2::Error::BudgetExceeded => Error::Appliance("QCOW2 metadata exceeds the validation budget"),
        craft_qcow2::Error::Io(io_err) => Error::File(io_err),
        _ => Error::Appliance("Malformed or unsupported QCOW2 disk"),
    }
}

pub(crate) struct Decoder<R: Read + Seek = File>(craft_qcow2::Decoder<R>);

impl<R: Read + Seek> Decoder<R> {
    pub(crate) fn open(file: R, length: u64) -> Result<Self, Error> {
        let options = craft_qcow2::OpenOptions::with_max_virtual_size(MAX_DISK);
        craft_qcow2::Decoder::open_with_options(file, length, options).map(Self).map_err(map_error)
    }

    pub(crate) fn virtual_size(&self) -> u64 {
        self.0.virtual_size()
    }
}

impl<R: Read + Seek> Read for Decoder<R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        self.0.read(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use std::process::Command;

    const MAGIC: &[u8; 4] = b"QFI\xfb";
    const MIN_V3_HEADER: usize = 104;
    const OFLAG_COPIED: u64 = 1 << 63;
    const OFLAG_COMPRESSED: u64 = 1 << 62;
    const OFLAG_ZERO: u64 = 1;
    const INCOMPAT_DIRTY: u64 = 1 << 0;
    const INCOMPAT_CORRUPT: u64 = 1 << 1;
    const INCOMPAT_DATA_FILE: u64 = 1 << 2;
    const INCOMPAT_COMPRESSION_TYPE: u64 = 1 << 3;
    const INCOMPAT_EXTENDED_L2: u64 = 1 << 4;

    fn be_u64(bytes: &[u8], offset: usize) -> u64 {
        u64::from_be_bytes(bytes[offset..offset + 8].try_into().unwrap())
    }

    #[derive(Clone)]
    enum ClusterKind {
        Unallocated,
        ZeroFlag,
        Raw(Vec<u8>),
        Compressed(Vec<u8>),
    }

    fn build_qcow2(version: u32, cluster_bits: u32, virtual_size: u64, clusters: &[ClusterKind]) -> Vec<u8> {
        let cs = 1usize << cluster_bits;
        let l2_entries = cs / 8;
        let total_clusters = virtual_size.div_ceil(cs as u64) as usize;
        let l1_size = total_clusters.div_ceil(l2_entries);
        let l1_clusters = (l1_size * 8).div_ceil(cs);
        let l1_offset = cs as u64;
        let l2_base_cluster = 1 + l1_clusters;
        let data_base_cluster = l2_base_cluster + l1_size;

        let mut img = vec![0u8; data_base_cluster * cs];
        img[0..4].copy_from_slice(MAGIC);
        img[4..8].copy_from_slice(&version.to_be_bytes());
        img[20..24].copy_from_slice(&cluster_bits.to_be_bytes());
        img[24..32].copy_from_slice(&virtual_size.to_be_bytes());
        img[36..40].copy_from_slice(&(l1_size as u32).to_be_bytes());
        img[40..48].copy_from_slice(&l1_offset.to_be_bytes());
        if version == 3 {
            img[96..100].copy_from_slice(&4u32.to_be_bytes());
            img[100..104].copy_from_slice(&(MIN_V3_HEADER as u32).to_be_bytes());
        }

        for l1_i in 0..l1_size {
            let l2_off = ((l2_base_cluster + l1_i) * cs) as u64;
            let entry = l2_off | OFLAG_COPIED;
            let pos = (l1_offset as usize) + l1_i * 8;
            img[pos..pos + 8].copy_from_slice(&entry.to_be_bytes());
        }

        let x = 62 - (cluster_bits - 8);
        for (idx, kind) in clusters.iter().enumerate() {
            let l1_i = idx / l2_entries;
            let l2_i = idx % l2_entries;
            let l2_pos = (l2_base_cluster + l1_i) * cs + l2_i * 8;
            match kind {
                ClusterKind::Unallocated => {}
                ClusterKind::ZeroFlag => {
                    img[l2_pos..l2_pos + 8].copy_from_slice(&OFLAG_ZERO.to_be_bytes());
                }
                ClusterKind::Raw(data) => {
                    assert_eq!(data.len(), cs);
                    let rem = img.len() % cs;
                    if rem != 0 {
                        img.resize(img.len() + (cs - rem), 0);
                    }
                    let off = img.len() as u64;
                    img.extend_from_slice(data);
                    let entry = off | OFLAG_COPIED;
                    img[l2_pos..l2_pos + 8].copy_from_slice(&entry.to_be_bytes());
                }
                ClusterKind::Compressed(data) => {
                    assert_eq!(data.len(), cs);
                    let deflated = craft_gzip::deflate_raw(data, craft_gzip::Level::Default).unwrap();
                    let off = img.len() as u64;
                    img.extend_from_slice(&deflated);
                    let end = off + deflated.len() as u64;
                    let first_sector = off / 512;
                    let last_sector = (end - 1) / 512;
                    let nb_csectors = last_sector - first_sector;
                    let entry = OFLAG_COMPRESSED | (nb_csectors << x) | off;
                    img[l2_pos..l2_pos + 8].copy_from_slice(&entry.to_be_bytes());
                }
            }
        }
        img
    }

    #[test]
    fn decodes_synthetic_v2_and_v3_sparse_zero_raw_and_compressed_clusters() {
        let cs = 4096usize;
        let c0 = vec![0xAA; cs];
        let mut c3 = vec![0u8; cs];
        for (i, b) in c3.iter_mut().enumerate() {
            *b = (i as u8).wrapping_mul(37);
        }
        let virtual_size = (3 * cs + 1536) as u64;
        let v3 = build_qcow2(
            3,
            12,
            virtual_size,
            &[
                ClusterKind::Raw(c0.clone()),
                ClusterKind::Unallocated,
                ClusterKind::ZeroFlag,
                ClusterKind::Compressed(c3.clone()),
            ],
        );
        let mut dec = Decoder::open(Cursor::new(&v3), v3.len() as u64).unwrap();
        assert_eq!(dec.virtual_size(), virtual_size);
        let mut out = Vec::new();
        let mut buf = [0u8; 317];
        loop {
            let n = dec.read(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            out.extend_from_slice(&buf[..n]);
        }
        let mut expected = Vec::new();
        expected.extend_from_slice(&c0);
        expected.extend_from_slice(&vec![0u8; cs]);
        expected.extend_from_slice(&vec![0u8; cs]);
        expected.extend_from_slice(&c3[..1536]);
        assert_eq!(out, expected);

        let v2 =
            build_qcow2(2, 12, (2 * cs) as u64, &[ClusterKind::Compressed(c3.clone()), ClusterKind::Raw(c0.clone())]);
        let mut dec2 = Decoder::open(Cursor::new(&v2), v2.len() as u64).unwrap();
        let mut out2 = Vec::new();
        dec2.read_to_end(&mut out2).unwrap();
        let mut exp2 = c3;
        exp2.extend_from_slice(&c0);
        assert_eq!(out2, exp2);
    }

    #[test]
    fn rejects_backed_encrypted_snapshot_dirty_corrupt_external_and_malformed_headers() {
        let base = build_qcow2(3, 12, 4096, &[ClusterKind::Unallocated]);
        assert!(Decoder::open(Cursor::new(&base), base.len() as u64).is_ok());

        let check_err = |mutate: &dyn Fn(&mut Vec<u8>), needle: &str| {
            let mut bad = base.clone();
            mutate(&mut bad);
            let err = Decoder::open(Cursor::new(&bad), bad.len() as u64).err().unwrap().to_string();
            assert!(err.contains(needle), "expected {needle:?}, got {err:?}");
        };

        check_err(&|b| b[8..16].copy_from_slice(&104u64.to_be_bytes()), "backing file");
        check_err(&|b| b[32..36].copy_from_slice(&2u32.to_be_bytes()), "Encrypted");
        check_err(&|b| b[60..64].copy_from_slice(&1u32.to_be_bytes()), "internal snapshots");
        check_err(&|b| b[72..80].copy_from_slice(&INCOMPAT_DIRTY.to_be_bytes()), "dirty");
        check_err(&|b| b[72..80].copy_from_slice(&INCOMPAT_CORRUPT.to_be_bytes()), "corrupt");
        check_err(&|b| b[72..80].copy_from_slice(&INCOMPAT_DATA_FILE.to_be_bytes()), "external data file");
        check_err(&|b| b[72..80].copy_from_slice(&INCOMPAT_EXTENDED_L2.to_be_bytes()), "extended L2");
        check_err(&|b| b[72..80].copy_from_slice(&(1u64 << 20).to_be_bytes()), "Malformed");
        check_err(
            &|b| {
                b[72..80].copy_from_slice(&INCOMPAT_COMPRESSION_TYPE.to_be_bytes());
                b[100..104].copy_from_slice(&105u32.to_be_bytes());
                b[104] = 1;
            },
            "compression type",
        );
        let mut deflate_flag = base.clone();
        deflate_flag[72..80].copy_from_slice(&INCOMPAT_COMPRESSION_TYPE.to_be_bytes());
        deflate_flag[100..104].copy_from_slice(&105u32.to_be_bytes());
        deflate_flag[104] = 0;
        assert!(Decoder::open(Cursor::new(&deflate_flag), deflate_flag.len() as u64).is_ok());

        check_err(&|b| b[0] = b'X', "Malformed");
        check_err(&|b| b[4..8].copy_from_slice(&4u32.to_be_bytes()), "Malformed");
        check_err(&|b| b[24..32].copy_from_slice(&1000u64.to_be_bytes()), "Malformed");
        check_err(
            &|b| {
                let off = 4096;
                let entry = be_u64(b, off) | 2;
                b[off..off + 8].copy_from_slice(&entry.to_be_bytes());
            },
            "Malformed",
        );
        check_err(
            &|b| {
                let l2_off = 2 * 4096;
                let bad_entry = 4096u64 * 100;
                b[l2_off..l2_off + 8].copy_from_slice(&bad_entry.to_be_bytes());
            },
            "Malformed",
        );
        let mut v2_zero = build_qcow2(2, 12, 4096, &[ClusterKind::ZeroFlag]);
        assert!(Decoder::open(Cursor::new(&v2_zero), v2_zero.len() as u64).is_err());
        v2_zero.truncate(32);
        assert!(Decoder::open(Cursor::new(&v2_zero), v2_zero.len() as u64).is_err());
    }

    #[test]
    fn decodes_real_qemu_img_v3_v2_and_compressed_images_byte_for_byte() {
        let Some(qemu_img) = boxcraft_model::tools::find(boxcraft_model::tools::Tool::QemuImg) else {
            eprintln!("qemu-img not installed; skipping real QCOW2 round-trip check");
            return;
        };
        let qemu_img = qemu_img.path;
        let dir = tempfile::tempdir().unwrap();
        let raw_path = dir.path().join("source.raw");
        let mut raw = vec![0u8; 512 * 1024];
        for (i, b) in raw[0..65536].iter_mut().enumerate() {
            *b = (i.wrapping_mul(17) ^ 0x5A) as u8;
        }
        raw[131072..196608].fill(0xC3);
        for (i, b) in raw[458752..524288].iter_mut().enumerate() {
            *b = (i as u8).wrapping_add(11);
        }
        std::fs::write(&raw_path, &raw).unwrap();

        for (name, extra_args) in [
            ("v3.qcow2", &[][..]),
            ("v3-compressed.qcow2", &["-c"][..]),
            ("v2.qcow2", &["-o", "compat=0.10"][..]),
            ("v2-compressed.qcow2", &["-c", "-o", "compat=0.10"][..]),
        ] {
            let out_path = dir.path().join(name);
            let mut cmd = Command::new(&qemu_img);
            cmd.args(["convert", "-f", "raw", "-O", "qcow2"]);
            cmd.args(extra_args);
            cmd.arg(&raw_path).arg(&out_path);
            let status = cmd.status().unwrap();
            assert!(status.success(), "qemu-img convert failed for {name}");

            let file = File::open(&out_path).unwrap();
            let len = file.metadata().unwrap().len();
            let mut dec = Decoder::open(file, len).unwrap();
            assert_eq!(dec.virtual_size(), raw.len() as u64, "{name}");
            let mut decoded = Vec::new();
            dec.read_to_end(&mut decoded).unwrap();
            assert_eq!(decoded, raw, "decoded bytes differed for {name}");
        }

        let backed = dir.path().join("backed.qcow2");
        assert!(
            Command::new(&qemu_img)
                .args(["create", "-f", "qcow2", "-b"])
                .arg(dir.path().join("v3.qcow2"))
                .args(["-F", "qcow2"])
                .arg(&backed)
                .status()
                .unwrap()
                .success()
        );
        let f = File::open(&backed).unwrap();
        let len = f.metadata().unwrap().len();
        assert!(Decoder::open(f, len).err().unwrap().to_string().contains("backing file"));

        let snapped = dir.path().join("snapped.qcow2");
        std::fs::copy(dir.path().join("v3.qcow2"), &snapped).unwrap();
        assert!(Command::new(&qemu_img).args(["snapshot", "-c", "s1"]).arg(&snapped).status().unwrap().success());
        let f = File::open(&snapped).unwrap();
        let len = f.metadata().unwrap().len();
        assert!(Decoder::open(f, len).err().unwrap().to_string().contains("internal snapshots"));
    }

    proptest::proptest! {
        #![proptest_config(craft_testkit::prop::config(64))]

        #[test]
        fn proptest_random_qcow2_cluster_layouts_decode_exactly(
            cluster_bits in 9u32..=12,
            kinds in proptest::collection::vec(0u8..=3, 1..=16),
            seed in proptest::prelude::any::<u8>(),
            use_v3 in proptest::prelude::any::<bool>(),
        ) {
            let cs = 1usize << cluster_bits;
            let version = if use_v3 { 3 } else { 2 };
            let mut expected = Vec::with_capacity(kinds.len() * cs);
            let mut specs = Vec::with_capacity(kinds.len());
            for (idx, k) in kinds.into_iter().enumerate() {
                let effective = if version == 2 && k == 1 { 0 } else { k };
                match effective {
                    0 => {
                        specs.push(ClusterKind::Unallocated);
                        expected.extend(std::iter::repeat_n(0u8, cs));
                    }
                    1 => {
                        specs.push(ClusterKind::ZeroFlag);
                        expected.extend(std::iter::repeat_n(0u8, cs));
                    }
                    2 => {
                        let data: Vec<u8> = (0..cs).map(|i| seed.wrapping_add((idx as u8).wrapping_mul(13)).wrapping_add(i as u8)).collect();
                        expected.extend_from_slice(&data);
                        specs.push(ClusterKind::Raw(data));
                    }
                    _ => {
                        let data: Vec<u8> = (0..cs).map(|i| seed ^ ((i / 16) as u8) ^ (idx as u8)).collect();
                        expected.extend_from_slice(&data);
                        specs.push(ClusterKind::Compressed(data));
                    }
                }
            }
            let img = build_qcow2(version, cluster_bits, expected.len() as u64, &specs);
            let mut dec = Decoder::open(Cursor::new(&img), img.len() as u64).unwrap();
            let mut actual = Vec::new();
            dec.read_to_end(&mut actual).unwrap();
            proptest::prop_assert_eq!(actual, expected);
        }

        #[test]
        fn proptest_arbitrary_bytes_never_panic_qcow2_decoder(
            bytes in proptest::collection::vec(proptest::prelude::any::<u8>(), 0..=4096),
        ) {
            let _ = Decoder::open(Cursor::new(&bytes), bytes.len() as u64);
        }
    }

    #[test]
    fn oversized_qcow2_names_the_128_gib_limit_while_corrupt_headers_stay_malformed() {
        let mut oversized = build_qcow2(3, 16, 65536, &[]);
        oversized[24..32].copy_from_slice(&(MAX_DISK + 1024 * 1024 * 1024).to_be_bytes());
        let err = Decoder::open(Cursor::new(&oversized), oversized.len() as u64).err().unwrap().to_string();
        assert!(err.contains("128 GiB"), "{err}");

        let mut bad_version = build_qcow2(3, 16, 65536, &[]);
        bad_version[4..8].copy_from_slice(&1u32.to_be_bytes());
        let err = Decoder::open(Cursor::new(&bad_version), bad_version.len() as u64).err().unwrap().to_string();
        assert!(err.contains("Malformed"), "{err}");
    }
}
