//! Fixed, dynamic and parented differencing VHD reader backed by `craft-vhd`.
use super::{
    Error,
    raw::{MAX_DISK, TOO_LARGE},
};
use boxcraft_model::MachineId;
use std::fs::File;
use std::io::{self, Read, Seek};
use std::sync::Arc;

fn map_error(err: craft_vhd::Error) -> Error {
    match err {
        craft_vhd::Error::TooLarge { .. } => TOO_LARGE,
        craft_vhd::Error::DifferencingUnsupported => {
            Error::Appliance("Differencing VHD disks cannot be imported; flatten the disk first")
        }
        craft_vhd::Error::UuidMismatch => Error::Appliance("VHD UUID does not match the media registry"),
        craft_vhd::Error::ParentUuidMismatch => Error::Appliance("VHD parent UUID does not match"),
        craft_vhd::Error::GeometryMismatch => {
            Error::Appliance("VHD differencing disk geometry does not match its parent")
        }
        craft_vhd::Error::ParentMissing => Error::Appliance("Differencing VHD disk is missing its parent"),
        craft_vhd::Error::ChildNotDifferencing => {
            Error::Appliance("VirtualBox snapshot child disk is not a differencing VHD")
        }
        craft_vhd::Error::BudgetExceeded | craft_vhd::Error::ChainTooDeep { .. } => {
            Error::Appliance("The snapshot chain exceeds the metadata budget")
        }
        craft_vhd::Error::Io(io_err) => Error::File(io_err),
        _ => Error::Appliance("Malformed or unsupported VHD disk"),
    }
}

pub(crate) fn open<'a, R: Read + Seek + Send + 'a>(
    file: R,
    length: u64,
) -> Result<(u64, Box<dyn Read + Send + 'a>), Error> {
    let options = craft_vhd::OpenOptions::with_max_virtual_size(MAX_DISK);
    craft_vhd::open_with_options(file, length, options).map_err(map_error)
}

/// One parsed VHD medium shared across every checkpoint chain that references it.
pub(crate) struct SharedLayer(Arc<craft_vhd::SharedLayer>);

impl SharedLayer {
    pub(crate) fn open_chain(
        file: Arc<File>,
        length: u64,
        id: MachineId,
        parent: Option<Arc<Self>>,
        remaining_budget: &mut usize,
    ) -> Result<Arc<Self>, Error> {
        let options = craft_vhd::OpenOptions::with_max_virtual_size(MAX_DISK);
        let parent_inner = parent.map(|p| Arc::clone(&p.0));
        let layer = craft_vhd::SharedLayer::open_chain_with_options(
            file,
            length,
            *id.as_bytes(),
            parent_inner,
            remaining_budget,
            options,
        )
        .map_err(map_error)?;
        Ok(Arc::new(Self(layer)))
    }
}

pub(crate) struct ChainDecoder(craft_vhd::ChainDecoder);

impl ChainDecoder {
    pub(crate) fn new(head: Arc<SharedLayer>) -> Self {
        Self(craft_vhd::ChainDecoder::new(Arc::clone(&head.0)))
    }

    pub(crate) fn virtual_size(&self) -> u64 {
        self.0.virtual_size()
    }
}

impl Read for ChainDecoder {
    fn read(&mut self, dst: &mut [u8]) -> io::Result<usize> {
        self.0.read(dst)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::collection::vec;
    use proptest::option;
    use proptest::prelude::{Just, Strategy, any, prop_assert_eq, proptest};
    use std::io::Cursor;

    const FOOTER: usize = 512;

    fn checksum(bytes: &[u8], i: usize) -> u32 {
        !bytes[..i].iter().chain(&bytes[i + 4..]).map(|&b| u32::from(b)).sum::<u32>()
    }

    fn image(kind: u32, size: u64) -> Vec<u8> {
        let mut image = vec![93; 1024];
        let mut footer = [0; FOOTER];
        footer[..8].copy_from_slice(b"conectix");
        footer[8..12].copy_from_slice(&2_u32.to_be_bytes());
        footer[12..16].copy_from_slice(&0x0001_0000_u32.to_be_bytes());
        footer[16..24].copy_from_slice(&u64::MAX.to_be_bytes());
        footer[40..48].copy_from_slice(&size.to_be_bytes());
        footer[48..56].copy_from_slice(&size.to_be_bytes());
        footer[60..64].copy_from_slice(&kind.to_be_bytes());
        let checksum = !footer.iter().map(|&b| u32::from(b)).sum::<u32>();
        footer[64..68].copy_from_slice(&checksum.to_be_bytes());
        image.extend(footer);
        image
    }

    fn parse(image: &[u8]) -> Result<(u64, impl Read + '_), Error> {
        open(Cursor::new(image), image.len() as u64)
    }

    #[test]
    fn streams_payload_without_footer() {
        let image = image(2, 1024);
        let (capacity, mut disk) = parse(&image).unwrap();
        let mut contents = Vec::new();
        disk.read_to_end(&mut contents).unwrap();
        assert_eq!(capacity, 1024);
        assert_eq!(contents, vec![93; 1024]);
    }

    #[test]
    fn refuses_bad_dynamic_linked_truncated_and_corrupt_images() {
        assert!(parse(&image(3, 1024)).is_err());
        assert!(parse(&image(4, 1024)).is_err());
        assert!(parse(&image(2, 1536)).is_err());
        assert!(parse(&image(2, 1024)[..1535]).is_err());
        let mut broken = image(2, 1024);
        broken[1535] = 1;
        assert!(parse(&broken).is_err());
    }

    fn dynamic_image() -> Vec<u8> {
        let mut image = vec![0; 10 * 512];
        let mut footer: [u8; FOOTER] = image_fixture_footer();
        footer[16..24].copy_from_slice(&512_u64.to_be_bytes());
        let sum = checksum(&footer, 64);
        footer[64..68].copy_from_slice(&sum.to_be_bytes());
        image[..512].copy_from_slice(&footer);
        let h = &mut image[512..1536];
        h[..8].copy_from_slice(b"cxsparse");
        h[8..16].copy_from_slice(&u64::MAX.to_be_bytes());
        h[16..24].copy_from_slice(&1536_u64.to_be_bytes());
        h[24..28].copy_from_slice(&0x0001_0000_u32.to_be_bytes());
        h[28..32].copy_from_slice(&2_u32.to_be_bytes());
        h[32..36].copy_from_slice(&1024_u32.to_be_bytes());
        let sum = checksum(h, 36);
        h[36..40].copy_from_slice(&sum.to_be_bytes());
        image[1536..1540].copy_from_slice(&4_u32.to_be_bytes());
        image[1540..1544].copy_from_slice(&u32::MAX.to_be_bytes());
        image[2048] = 0x80;
        image[2560..3072].fill(17);
        image[3072..3584].fill(99);
        image.extend(footer);
        image
    }

    fn image_fixture_footer() -> [u8; FOOTER] {
        image(3, 2048)[1024..].try_into().unwrap()
    }

    #[test]
    fn dynamic_honors_absent_sector_and_unallocated_block() {
        let image = dynamic_image();
        let (capacity, mut disk) = parse(&image).unwrap();
        assert_eq!(capacity, 2048);
        let mut contents = vec![0; capacity as usize];
        for chunk in contents.chunks_mut(73) {
            disk.read_exact(chunk).unwrap();
        }
        assert_eq!(disk.read(&mut [0]).unwrap(), 0);
        assert_eq!(&contents[..512], vec![17; 512]);
        assert_eq!(&contents[512..], vec![0; 1536]);
    }

    #[derive(Debug)]
    struct DynamicCase {
        block: usize,
        capacity: usize,
        blocks: Vec<Option<(u8, Vec<bool>)>>,
        order: Vec<usize>,
        reads: Vec<usize>,
    }

    fn pattern(seed: u8, i: usize) -> u8 {
        seed.wrapping_add(i as u8).wrapping_add(((i >> 8) as u8).wrapping_mul(97))
    }

    fn dynamic_case() -> impl Strategy<Value = DynamicCase> {
        (0_u32..4, 1_usize..=6).prop_flat_map(|(shift, count)| {
            let block = 512 << shift;
            let sectors = block / 512;
            (
                1..=sectors,
                vec(option::of((any::<u8>(), vec(any::<bool>(), sectors))), count),
                Just((0..count).collect::<Vec<_>>()).prop_shuffle(),
                vec(1_usize..=1500, 1..24),
            )
                .prop_map(move |(last, blocks, order, reads)| DynamicCase {
                    block,
                    capacity: (count - 1) * block + last * 512,
                    blocks,
                    order,
                    reads,
                })
        })
    }

    fn build_dynamic(case: &DynamicCase) -> (Vec<u8>, Vec<u8>) {
        let (block, count) = (case.block, case.blocks.len());
        let extent = 512 + block;
        let mut footer = image_fixture_footer();
        footer[40..48].copy_from_slice(&(case.capacity as u64).to_be_bytes());
        footer[48..56].copy_from_slice(&(case.capacity as u64).to_be_bytes());
        footer[16..24].copy_from_slice(&512_u64.to_be_bytes());
        let sum = checksum(&footer, 64);
        footer[64..68].copy_from_slice(&sum.to_be_bytes());
        let mut image = vec![0; 2048];
        image[..512].copy_from_slice(&footer);
        let h = &mut image[512..1536];
        h[..8].copy_from_slice(b"cxsparse");
        h[8..16].copy_from_slice(&u64::MAX.to_be_bytes());
        h[16..24].copy_from_slice(&1536_u64.to_be_bytes());
        h[24..28].copy_from_slice(&0x0001_0000_u32.to_be_bytes());
        h[28..32].copy_from_slice(&(count as u32).to_be_bytes());
        h[32..36].copy_from_slice(&(block as u32).to_be_bytes());
        let sum = checksum(h, 36);
        h[36..40].copy_from_slice(&sum.to_be_bytes());
        let mut table = vec![u32::MAX; count];
        let mut expected = vec![0; count * block];
        for &index in &case.order {
            let Some((seed, bitmap)) = &case.blocks[index] else { continue };
            table[index] = (image.len() / 512) as u32;
            let mut stored = vec![0; extent];
            for (sector, &present) in bitmap.iter().enumerate() {
                if present {
                    stored[sector / 8] |= 0x80 >> (sector % 8);
                }
                for i in sector * 512..(sector + 1) * 512 {
                    stored[512 + i] = pattern(*seed, i);
                    if present {
                        expected[index * block + i] = pattern(*seed, i);
                    }
                }
            }
            image.extend(stored);
        }
        for (index, entry) in table.iter().enumerate() {
            image[1536 + index * 4..1540 + index * 4].copy_from_slice(&entry.to_be_bytes());
        }
        image.extend(footer);
        expected.truncate(case.capacity);
        (image, expected)
    }

    proptest! {
        #![proptest_config(craft_testkit::prop::config(256))]

        #[test]
        fn dynamic_reads_back_as_its_block_table_and_bitmaps_say(case in dynamic_case()) {
            let (image, expected) = build_dynamic(&case);
            let (capacity, mut disk) = parse(&image).unwrap();
            prop_assert_eq!(capacity, case.capacity as u64);
            let mut contents = Vec::new();
            for &size in case.reads.iter().cycle() {
                let mut chunk = vec![0; size];
                let n = disk.read(&mut chunk).unwrap();
                if n == 0 {
                    break;
                }
                contents.extend_from_slice(&chunk[..n]);
            }
            prop_assert_eq!(contents, expected);
        }
    }

    #[test]
    fn dynamic_refuses_aliased_metadata_overlapping_and_parented_storage() {
        let image = dynamic_image();
        for (index, value) in [(1536, 3_u32), (1540, 4), (1540, 5), (1536, 10)] {
            let mut invalid = image.clone();
            invalid[index..index + 4].copy_from_slice(&value.to_be_bytes());
            assert!(parse(&invalid).is_err());
        }
        let mut bad = image;
        let h = &mut bad[512..1536];
        h[64] = 1;
        let sum = checksum(h, 36);
        h[36..40].copy_from_slice(&sum.to_be_bytes());
        assert!(parse(&bad).is_err());
    }

    fn footer_with_id(kind: u32, size: u64, data_offset: u64, unique_id: [u8; 16]) -> [u8; FOOTER] {
        let mut footer = [0; FOOTER];
        footer[..8].copy_from_slice(b"conectix");
        footer[8..12].copy_from_slice(&2_u32.to_be_bytes());
        footer[12..16].copy_from_slice(&0x0001_0000_u32.to_be_bytes());
        footer[16..24].copy_from_slice(&data_offset.to_be_bytes());
        footer[40..48].copy_from_slice(&size.to_be_bytes());
        footer[48..56].copy_from_slice(&size.to_be_bytes());
        footer[60..64].copy_from_slice(&kind.to_be_bytes());
        footer[68..84].copy_from_slice(&unique_id);
        let sum = checksum(&footer, 64);
        footer[64..68].copy_from_slice(&sum.to_be_bytes());
        footer
    }

    fn build_fixed_vhd(sectors: &[u8], unique_id: [u8; 16]) -> Vec<u8> {
        let size = (sectors.len() * 512) as u64;
        let mut image: Vec<u8> = sectors.iter().flat_map(|&b| [b; 512]).collect();
        image.extend_from_slice(&footer_with_id(2, size, u64::MAX, unique_id));
        image
    }

    fn build_sparse_vhd(
        size: u64,
        block: usize,
        unique_id: [u8; 16],
        parent_uid: Option<[u8; 16]>,
        blocks: &[Option<Vec<Option<u8>>>],
    ) -> Vec<u8> {
        let kind = if parent_uid.is_some() { 4 } else { 3 };
        let footer = footer_with_id(kind, size, 512, unique_id);
        let count = blocks.len();
        let bat_bytes = (count * 4).next_multiple_of(512);
        let mut image = vec![0; 512 + 1024 + bat_bytes];
        image[..512].copy_from_slice(&footer);
        let h = &mut image[512..1536];
        h[..8].copy_from_slice(b"cxsparse");
        h[8..16].copy_from_slice(&u64::MAX.to_be_bytes());
        h[16..24].copy_from_slice(&1536_u64.to_be_bytes());
        h[24..28].copy_from_slice(&0x0001_0000_u32.to_be_bytes());
        h[28..32].copy_from_slice(&(count as u32).to_be_bytes());
        h[32..36].copy_from_slice(&(block as u32).to_be_bytes());
        if let Some(parent) = parent_uid {
            h[40..56].copy_from_slice(&parent);
            h[64..70].copy_from_slice(&[0, b'.', 0, b'.', 0, b'/']);
            h[576..580].copy_from_slice(b"W2ru");
            h[580..584].copy_from_slice(&512_u32.to_be_bytes());
            h[584..588].copy_from_slice(&16_u32.to_be_bytes());
            h[592..600].copy_from_slice(&1536_u64.to_be_bytes());
        }
        let sum = checksum(h, 36);
        h[36..40].copy_from_slice(&sum.to_be_bytes());
        let bitmap_bytes = (block / 512).div_ceil(8).next_multiple_of(512);
        let mut table = vec![u32::MAX; count];
        for (idx, entry) in blocks.iter().enumerate() {
            let Some(sectors) = entry else { continue };
            table[idx] = (image.len() / 512) as u32;
            let mut stored = vec![0; bitmap_bytes + block];
            let (bitmap, payload) = stored.split_at_mut(bitmap_bytes);
            for (s, val) in sectors.iter().enumerate() {
                let dst = &mut payload[s * 512..(s + 1) * 512];
                match val {
                    Some(byte) => {
                        bitmap[s / 8] |= 0x80 >> (s % 8);
                        dst.fill(*byte);
                    }
                    None => dst.fill(0xee),
                }
            }
            image.extend_from_slice(&stored);
        }
        for (idx, entry) in table.iter().enumerate() {
            image[1536 + idx * 4..1540 + idx * 4].copy_from_slice(&entry.to_be_bytes());
        }
        image.extend_from_slice(&footer);
        image
    }

    fn write_temp_file(dir: &std::path::Path, name: &str, bytes: &[u8]) -> (Arc<File>, u64) {
        let path = dir.join(name);
        std::fs::write(&path, bytes).unwrap();
        (Arc::new(File::open(&path).unwrap()), bytes.len() as u64)
    }

    fn read_chunked(mut reader: impl Read, chunk_size: usize) -> Vec<u8> {
        let mut out = Vec::new();
        let mut buf = vec![0; chunk_size];
        loop {
            let n = reader.read(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            out.extend_from_slice(&buf[..n]);
        }
        out
    }

    #[test]
    fn shared_chain_merges_fixed_and_dynamic_bases_with_sector_granular_differencing() {
        let tmp = tempfile::tempdir().unwrap();
        let id_base: MachineId = "11223344-5566-7788-99aa-bbccddeeff01".parse().unwrap();
        let id_child_a: MachineId = "11223344-5566-7788-99aa-bbccddeeff02".parse().unwrap();
        let id_child_b: MachineId = "11223344-5566-7788-99aa-bbccddeeff03".parse().unwrap();
        let id_grandchild: MachineId = "11223344-5566-7788-99aa-bbccddeeff04".parse().unwrap();

        let base_bytes = build_fixed_vhd(&[1, 2, 3, 4], *id_base.as_bytes());
        let child_a_bytes = build_sparse_vhd(
            2048,
            1024,
            id_child_a.to_bytes_le(),
            Some(*id_base.as_bytes()),
            &[Some(vec![None, Some(0)]), None],
        );
        let child_b_bytes = build_sparse_vhd(
            2048,
            512,
            *id_child_b.as_bytes(),
            Some(*id_base.as_bytes()),
            &[None, None, Some(vec![Some(9)]), None],
        );
        let grandchild_bytes = build_sparse_vhd(
            2048,
            2048,
            *id_grandchild.as_bytes(),
            Some(id_child_a.to_bytes_le()),
            &[Some(vec![None, None, None, Some(7)])],
        );

        let (f_base, l_base) = write_temp_file(tmp.path(), "base.vhd", &base_bytes);
        let (f_a, l_a) = write_temp_file(tmp.path(), "a.vhd", &child_a_bytes);
        let (f_b, l_b) = write_temp_file(tmp.path(), "b.vhd", &child_b_bytes);
        let (f_g, l_g) = write_temp_file(tmp.path(), "g.vhd", &grandchild_bytes);

        let mut budget = 64 * 1024;
        let base = SharedLayer::open_chain(f_base, l_base, id_base, None, &mut budget).unwrap();
        let a = SharedLayer::open_chain(f_a, l_a, id_child_a, Some(Arc::clone(&base)), &mut budget).unwrap();
        let b = SharedLayer::open_chain(f_b, l_b, id_child_b, Some(Arc::clone(&base)), &mut budget).unwrap();
        let g = SharedLayer::open_chain(f_g, l_g, id_grandchild, Some(Arc::clone(&a)), &mut budget).unwrap();

        let expect = |sectors: [u8; 4]| -> Vec<u8> { sectors.into_iter().flat_map(|b| [b; 512]).collect() };
        assert_eq!(ChainDecoder::new(Arc::clone(&base)).virtual_size(), 2048);
        assert_eq!(read_chunked(ChainDecoder::new(Arc::clone(&base)), 73), expect([1, 2, 3, 4]));
        assert_eq!(read_chunked(ChainDecoder::new(Arc::clone(&a)), 73), expect([1, 0, 3, 4]));
        assert_eq!(read_chunked(ChainDecoder::new(Arc::clone(&b)), 127), expect([1, 2, 9, 4]));
        assert_eq!(read_chunked(ChainDecoder::new(Arc::clone(&g)), 513), expect([1, 0, 3, 7]));

        let id_dyn_base: MachineId = "22334455-6677-8899-aabb-ccddeeff0001".parse().unwrap();
        let id_dyn_child: MachineId = "22334455-6677-8899-aabb-ccddeeff0002".parse().unwrap();
        let dyn_base_bytes =
            build_sparse_vhd(2048, 1024, id_dyn_base.to_bytes_le(), None, &[Some(vec![None, Some(5)]), None]);
        let dyn_child_bytes = build_sparse_vhd(
            2048,
            1024,
            id_dyn_child.to_bytes_le(),
            Some(id_dyn_base.to_bytes_le()),
            &[None, Some(vec![Some(8), None])],
        );
        let (f_db, l_db) = write_temp_file(tmp.path(), "dyn-base.vhd", &dyn_base_bytes);
        let (f_dc, l_dc) = write_temp_file(tmp.path(), "dyn-child.vhd", &dyn_child_bytes);
        let db = SharedLayer::open_chain(f_db, l_db, id_dyn_base, None, &mut budget).unwrap();
        let dc = SharedLayer::open_chain(f_dc, l_dc, id_dyn_child, Some(Arc::clone(&db)), &mut budget).unwrap();
        assert_eq!(read_chunked(ChainDecoder::new(db), 97), expect([0, 5, 0, 0]));
        assert_eq!(read_chunked(ChainDecoder::new(dc), 97), expect([0, 5, 8, 0]));
    }

    #[test]
    fn shared_chain_rejects_mismatched_uuids_geometry_kinds_and_budget() {
        let tmp = tempfile::tempdir().unwrap();
        let id_base: MachineId = "33445566-7788-99aa-bbcc-ddeeff001101".parse().unwrap();
        let id_child: MachineId = "33445566-7788-99aa-bbcc-ddeeff001102".parse().unwrap();
        let id_other: MachineId = "33445566-7788-99aa-bbcc-ddeeff001199".parse().unwrap();

        let base_bytes = build_fixed_vhd(&[1, 2], *id_base.as_bytes());
        let (f_base, l_base) = write_temp_file(tmp.path(), "base.vhd", &base_bytes);
        let mut budget = 64 * 1024;
        assert!(SharedLayer::open_chain(Arc::clone(&f_base), l_base, id_other, None, &mut budget).is_err());
        let zero_bytes = build_fixed_vhd(&[1, 2], [0; 16]);
        let (f_zero, l_zero) = write_temp_file(tmp.path(), "zero.vhd", &zero_bytes);
        assert!(SharedLayer::open_chain(f_zero, l_zero, MachineId::nil(), None, &mut budget).is_err());

        let base = SharedLayer::open_chain(Arc::clone(&f_base), l_base, id_base, None, &mut budget).unwrap();
        let fixed_child = build_fixed_vhd(&[3, 4], *id_child.as_bytes());
        let (f_fc, l_fc) = write_temp_file(tmp.path(), "fixed-child.vhd", &fixed_child);
        assert!(SharedLayer::open_chain(f_fc, l_fc, id_child, Some(Arc::clone(&base)), &mut budget).is_err());
        let diff_ok = build_sparse_vhd(1024, 512, *id_child.as_bytes(), Some(*id_base.as_bytes()), &[None, None]);
        let (f_diff, l_diff) = write_temp_file(tmp.path(), "diff.vhd", &diff_ok);
        assert!(SharedLayer::open_chain(Arc::clone(&f_diff), l_diff, id_child, None, &mut budget).is_err());
        assert!(parse(&diff_ok).is_err());
        let wrong_parent = build_sparse_vhd(1024, 512, *id_child.as_bytes(), Some(*id_other.as_bytes()), &[None, None]);
        let (f_wp, l_wp) = write_temp_file(tmp.path(), "wrong-parent.vhd", &wrong_parent);
        assert!(SharedLayer::open_chain(f_wp, l_wp, id_child, Some(Arc::clone(&base)), &mut budget).is_err());
        let wrong_size =
            build_sparse_vhd(2048, 512, *id_child.as_bytes(), Some(*id_base.as_bytes()), &[None, None, None, None]);
        let (f_ws, l_ws) = write_temp_file(tmp.path(), "wrong-size.vhd", &wrong_size);
        assert!(SharedLayer::open_chain(f_ws, l_ws, id_child, Some(Arc::clone(&base)), &mut budget).is_err());
        let mut tiny_budget = 4;
        assert!(SharedLayer::open_chain(f_diff, l_diff, id_child, Some(base), &mut tiny_budget).is_err());
        assert_eq!(tiny_budget, 4);
    }

    proptest! {
        #![proptest_config(craft_testkit::prop::config(64))]

        #[test]
        fn differencing_chain_matches_sector_overlay_across_block_sizes(
            fixed_base in any::<bool>(),
            base_sectors in vec(any::<u8>(), 4..=8),
            child_shift in 0_u32..3,
            child_overrides in vec(option::of(any::<u8>()), 8),
            grand_shift in 0_u32..3,
            grand_overrides in vec(option::of(any::<u8>()), 8),
            read_size in 1_usize..=1024,
        ) {
            let tmp = tempfile::tempdir().unwrap();
            let count = base_sectors.len();
            let size = (count * 512) as u64;
            let id_base: MachineId = "44556677-8899-aabb-ccdd-eeff00112201".parse().unwrap();
            let id_child: MachineId = "44556677-8899-aabb-ccdd-eeff00112202".parse().unwrap();
            let id_grand: MachineId = "44556677-8899-aabb-ccdd-eeff00112203".parse().unwrap();

            let pack_blocks = |overrides: &[Option<u8>], block_sectors: usize| -> Vec<Option<Vec<Option<u8>>>> {
                let block_count = count.div_ceil(block_sectors);
                (0..block_count)
                    .map(|b| {
                        let start = b * block_sectors;
                        let slice: Vec<Option<u8>> = (0..block_sectors)
                            .map(|s| overrides.get(start + s).copied().flatten())
                            .collect();
                        if slice.iter().any(Option::is_some) { Some(slice) } else { None }
                    })
                    .collect()
            };

            let base_bytes = if fixed_base {
                build_fixed_vhd(&base_sectors, *id_base.as_bytes())
            } else {
                let base_opts: Vec<Option<u8>> = base_sectors.iter().copied().map(Some).collect();
                build_sparse_vhd(size, 1024, *id_base.as_bytes(), None, &pack_blocks(&base_opts, 2))
            };
            let child_block_sectors = 1usize << child_shift;
            let child_bytes = build_sparse_vhd(
                size,
                child_block_sectors * 512,
                id_child.to_bytes_le(),
                Some(*id_base.as_bytes()),
                &pack_blocks(&child_overrides[..count], child_block_sectors),
            );
            let grand_block_sectors = 1usize << grand_shift;
            let grand_bytes = build_sparse_vhd(
                size,
                grand_block_sectors * 512,
                *id_grand.as_bytes(),
                Some(id_child.to_bytes_le()),
                &pack_blocks(&grand_overrides[..count], grand_block_sectors),
            );

            let (f_base, l_base) = write_temp_file(tmp.path(), "b.vhd", &base_bytes);
            let (f_child, l_child) = write_temp_file(tmp.path(), "c.vhd", &child_bytes);
            let (f_grand, l_grand) = write_temp_file(tmp.path(), "g.vhd", &grand_bytes);
            let mut budget = 64 * 1024;
            let base = SharedLayer::open_chain(f_base, l_base, id_base, None, &mut budget).unwrap();
            let child = SharedLayer::open_chain(f_child, l_child, id_child, Some(base), &mut budget).unwrap();
            let grand = SharedLayer::open_chain(f_grand, l_grand, id_grand, Some(child), &mut budget).unwrap();

            let expected: Vec<u8> = (0..count)
                .flat_map(|s| {
                    let byte = grand_overrides[s].or(child_overrides[s]).unwrap_or(base_sectors[s]);
                    [byte; 512]
                })
                .collect();
            let actual = read_chunked(ChainDecoder::new(grand), read_size);
            prop_assert_eq!(actual, expected);
        }
    }

    #[test]
    fn oversized_vhd_names_the_128_gib_limit_while_corrupt_footers_stay_malformed() {
        let mut footer = [0u8; FOOTER];
        footer[..8].copy_from_slice(b"conectix");
        footer[8..12].copy_from_slice(&2u32.to_be_bytes());
        footer[12..16].copy_from_slice(&0x0001_0000u32.to_be_bytes());
        footer[16..24].copy_from_slice(&u64::MAX.to_be_bytes());
        footer[48..56].copy_from_slice(&(MAX_DISK + (1u64 << 30)).to_be_bytes());
        footer[60..64].copy_from_slice(&3u32.to_be_bytes());
        let sum = checksum(&footer, 64);
        footer[64..68].copy_from_slice(&sum.to_be_bytes());
        let err = open(Cursor::new(&footer), FOOTER as u64).err().unwrap().to_string();
        assert!(err.contains("128 GiB"), "{err}");

        footer[64] ^= 0xff;
        let err = open(Cursor::new(&footer), FOOTER as u64).err().unwrap().to_string();
        assert!(err.contains("Malformed"), "{err}");
    }
}
