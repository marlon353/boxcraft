//! Standalone and differencing VirtualBox VDI 1.1 reader backed by `craft-vdi`.
use super::Error;
use super::raw::{MAX_DISK, TOO_LARGE};
use boxcraft_model::MachineId;
use std::fs::File;
use std::io::{self, Read, Seek};
use std::sync::Arc;

fn map_error(err: craft_vdi::Error) -> Error {
    match err {
        craft_vdi::Error::TooLarge { .. } => TOO_LARGE,
        craft_vdi::Error::UnsupportedLinkedOrSnapshot => {
            Error::Appliance("Only standalone dynamic or fixed VDI disks without snapshots are supported")
        }
        craft_vdi::Error::ParentMismatch => Error::Appliance("VDI parent UUID or modification UUID does not match"),
        craft_vdi::Error::GeometryMismatch => {
            Error::Appliance("VDI differencing disk geometry does not match its parent")
        }
        craft_vdi::Error::UuidMismatch => {
            Error::Appliance("VDI UUID or modification UUID does not match the media registry")
        }
        craft_vdi::Error::BudgetExceeded | craft_vdi::Error::ChainTooDeep { .. } => {
            Error::Appliance("The snapshot chain exceeds the metadata budget")
        }
        craft_vdi::Error::Io(io_err) => Error::File(io_err),
        _ => Error::Appliance("Malformed or unsupported VDI 1.1 disk"),
    }
}

pub(crate) struct Decoder<R>(craft_vdi::Decoder<R>);

impl<R: Read + Seek> Decoder<R> {
    pub(crate) fn open(file: R, length: u64) -> Result<Self, Error> {
        let options = craft_vdi::OpenOptions::with_max_virtual_size(MAX_DISK);
        craft_vdi::Decoder::open_with_options(file, length, options).map(Self).map_err(map_error)
    }

    #[cfg(test)]
    pub(crate) fn map_bytes(&self) -> usize {
        self.0.map_bytes()
    }

    pub(crate) fn virtual_size(&self) -> u64 {
        self.0.virtual_size()
    }
}

impl<R: Read + Seek> Read for Decoder<R> {
    fn read(&mut self, dst: &mut [u8]) -> io::Result<usize> {
        self.0.read(dst)
    }
}

/// One parsed VDI medium shared across every checkpoint chain that references it.
pub(crate) struct SharedLayer(Arc<craft_vdi::SharedLayer>);

impl SharedLayer {
    pub(crate) fn open_chain(
        file: Arc<File>,
        length: u64,
        id: MachineId,
        parent: Option<Arc<Self>>,
        remaining_budget: &mut usize,
    ) -> Result<Arc<Self>, Error> {
        let options = craft_vdi::OpenOptions::with_max_virtual_size(MAX_DISK);
        let parent_inner = parent.map(|p| Arc::clone(&p.0));
        let layer = craft_vdi::SharedLayer::open_chain_with_options(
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

pub(crate) struct ChainDecoder(craft_vdi::ChainDecoder);

impl ChainDecoder {
    pub(crate) fn new(head: Arc<SharedLayer>) -> Self {
        Self(craft_vdi::ChainDecoder::new(Arc::clone(&head.0)))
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

    const FREE: u32 = u32::MAX;
    const ZERO: u32 = u32::MAX - 1;

    fn fixture(kind: u32, map: [u32; 3], allocated: u32) -> Vec<u8> {
        let mut data = vec![0; 1024 + allocated as usize * 512];
        for (at, n) in [
            (64, 0xbeda_107f),
            (68, 0x10001),
            (72, 384),
            (76, kind),
            (340, 512),
            (344, 1024),
            (360, 512),
            (368, 1536),
            (376, 512),
            (384, 3),
            (388, allocated),
            (512, map[0]),
            (516, map[1]),
            (520, map[2]),
        ] {
            data[at..at + 4].copy_from_slice(&n.to_le_bytes());
        }
        for (i, b) in data[1024..].chunks_mut(512).enumerate() {
            b.fill((i + 1) as u8);
        }
        data
    }

    fn open(data: &[u8]) -> Result<Decoder<Cursor<&[u8]>>, Error> {
        Decoder::open(Cursor::new(data), data.len() as u64)
    }

    #[test]
    fn reads_ordered_logical_blocks_for_dynamic_and_fixed_vdi() {
        for (kind, map, allocated, expected) in [(1, [FREE, 0, ZERO], 1, [0, 1, 0]), (2, [2, 1, 0], 3, [3, 2, 1])] {
            let data = fixture(kind, map, allocated);
            let mut decoder = open(&data).unwrap();
            assert_eq!(decoder.virtual_size(), 1536);
            let mut decoded = Vec::new();
            decoder.read_to_end(&mut decoded).unwrap();
            assert_eq!(decoded, expected.into_iter().flat_map(|x| [x; 512]).collect::<Vec<_>>());
        }
    }

    #[derive(Debug)]
    struct DynamicCase {
        block: usize,
        capacity: usize,
        blocks: Vec<Option<Option<u8>>>,
        order: Vec<usize>,
        reads: Vec<usize>,
    }

    fn pattern(seed: u8, i: usize) -> u8 {
        seed.wrapping_add(i as u8).wrapping_add(((i >> 8) as u8).wrapping_mul(97))
    }

    fn dynamic_case() -> impl Strategy<Value = DynamicCase> {
        (0_u32..4, 1_usize..=6).prop_flat_map(|(shift, count)| {
            let block = 512 << shift;
            (
                1..=block / 512,
                vec(option::of(option::of(any::<u8>())), count),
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
        let stored: Vec<_> = case.order.iter().filter(|&&i| matches!(case.blocks[i], Some(Some(_)))).collect();
        let mut data = vec![0; 1024];
        for (at, n) in [
            (64, 0xbeda_107f),
            (68, 0x10001),
            (72, 384),
            (76, 1),
            (340, 512),
            (344, 1024),
            (360, 512),
            (376, block as u32),
            (384, count as u32),
            (388, stored.len() as u32),
        ] {
            data[at..at + 4].copy_from_slice(&n.to_le_bytes());
        }
        data[368..376].copy_from_slice(&(case.capacity as u64).to_le_bytes());
        let mut expected = vec![0; count * block];
        for (index, entry) in case.blocks.iter().enumerate() {
            let value = match entry {
                None => FREE,
                Some(None) => ZERO,
                Some(Some(_)) => stored.iter().position(|&&i| i == index).unwrap() as u32,
            };
            data[512 + index * 4..516 + index * 4].copy_from_slice(&value.to_le_bytes());
        }
        for &&index in &stored {
            let Some(Some(seed)) = case.blocks[index] else { unreachable!() };
            for i in 0..block {
                data.push(pattern(seed, i));
                expected[index * block + i] = pattern(seed, i);
            }
        }
        expected.truncate(case.capacity);
        (data, expected)
    }

    proptest! {
        #![proptest_config(craft_testkit::prop::config(256))]

        #[test]
        fn dynamic_reads_back_as_its_block_map_says(case in dynamic_case()) {
            let (data, expected) = build_dynamic(&case);
            let mut decoder = open(&data).unwrap();
            prop_assert_eq!(decoder.virtual_size(), case.capacity as u64);
            let mut contents = Vec::new();
            for &size in case.reads.iter().cycle() {
                let mut chunk = vec![0; size];
                let n = decoder.read(&mut chunk).unwrap();
                if n == 0 {
                    break;
                }
                contents.extend_from_slice(&chunk[..n]);
            }
            prop_assert_eq!(contents, expected);
        }
    }

    #[test]
    fn differencing_layers_distinguish_parent_blocks_and_explicit_zero() {
        let root = MachineId::new_v4();
        let child = MachineId::new_v4();
        let revision = MachineId::new_v4();
        let mut base = fixture(1, [0, 1, 2], 3);
        base[392..408].copy_from_slice(&root.to_bytes_le());
        base[408..424].copy_from_slice(&revision.to_bytes_le());
        let mut difference = fixture(4, [FREE, ZERO, 0], 1);
        difference[392..408].copy_from_slice(&child.to_bytes_le());
        difference[408..424].copy_from_slice(&MachineId::new_v4().to_bytes_le());
        difference[424..440].copy_from_slice(&root.to_bytes_le());
        difference[440..456].copy_from_slice(&revision.to_bytes_le());
        let write_temp = |bytes: &[u8]| {
            use std::io::Write;
            let mut f = tempfile::tempfile().unwrap();
            f.write_all(bytes).unwrap();
            Arc::new(f)
        };
        let mut budget = 1024usize;
        let parent = SharedLayer::open_chain(write_temp(&base), base.len() as u64, root, None, &mut budget).unwrap();
        let child_layer = SharedLayer::open_chain(
            write_temp(&difference),
            difference.len() as u64,
            child,
            Some(Arc::clone(&parent)),
            &mut budget,
        )
        .unwrap();
        let mut decoder = ChainDecoder::new(child_layer);
        let mut out = Vec::new();
        decoder.read_to_end(&mut out).unwrap();
        assert_eq!(out, [1, 0, 1].into_iter().flat_map(|v| [v; 512]).collect::<Vec<_>>());
        difference[440] ^= 1;
        assert!(
            SharedLayer::open_chain(
                write_temp(&difference),
                difference.len() as u64,
                child,
                Some(parent),
                &mut budget,
            )
            .is_err()
        );
        assert!(Decoder::open(Cursor::new(&difference), difference.len() as u64).is_err());
    }

    struct Image {
        block: u32,
        capacity: u64,
        header: u32,
        table: u32,
        start: u32,
        allocated: u32,
        map: Vec<u32>,
        words: Vec<(usize, u32)>,
    }

    impl Default for Image {
        fn default() -> Self {
            let map = vec![FREE, 0, ZERO];
            Image { block: 512, capacity: 1536, header: 384, table: 512, start: 1024, allocated: 1, map, words: vec![] }
        }
    }

    impl Image {
        fn bytes(&self) -> Vec<u8> {
            let map_end = self.table as usize + self.map.len() * 4;
            let mut data = vec![0; map_end.max(self.start as usize + self.allocated as usize * self.block as usize)];
            for (i, entry) in self.map.iter().enumerate() {
                data[self.table as usize + i * 4..][..4].copy_from_slice(&entry.to_le_bytes());
            }
            let fields = [
                (64, 0xbeda_107f),
                (68, 0x10001),
                (72, self.header),
                (76, 1),
                (340, self.table),
                (344, self.start),
                (360, 512),
                (376, self.block),
                (384, self.map.len() as u32),
                (388, self.allocated),
            ];
            for (at, n) in fields.into_iter().chain(self.words.iter().copied()) {
                data[at..at + 4].copy_from_slice(&n.to_le_bytes());
            }
            data[368..376].copy_from_slice(&self.capacity.to_le_bytes());
            data
        }
    }

    fn refusal<T>(result: Result<T, Error>) -> &'static str {
        match result {
            Err(Error::Appliance(why)) => why,
            Err(e) => panic!("another error: {e:?}"),
            Ok(_) => panic!("accepted"),
        }
    }

    const LARGEST_BLOCK: u32 = 16_777_216;
    const LARGEST_DISK: u64 = 137_438_953_472;
    const MOST_ENTRIES: u32 = 1_048_576;

    const MALFORMED: &str = "Malformed or unsupported VDI 1.1 disk";
    const NOT_STANDALONE: &str = "Only standalone dynamic or fixed VDI disks without snapshots are supported";

    #[test]
    fn a_header_with_one_field_out_of_range_is_malformed() {
        let word = |at, n| Image { words: vec![(at, n)], ..Image::default() };
        let free = |block, count: u32, capacity| Image {
            block,
            capacity,
            allocated: 0,
            map: vec![FREE; count as usize],
            start: 512 + count * 4,
            ..Image::default()
        };
        for (what, image) in [
            ("signature", word(64, 0xbeda_107e)),
            ("version", word(68, 0x10002)),
            ("header size", Image { header: 383, ..Image::default() }),
            ("image flags", word(80, 1)),
            ("sector size", word(360, 1024)),
            ("extra data in each block", word(380, 1)),
            ("block smaller than a sector", free(256, 6, 1536)),
            ("block too large", free(2 * LARGEST_BLOCK, 1, 512)),
            ("block not a power of two", free(1536, 1, 1536)),
            ("empty disk", free(512, 0, 0)),
            ("part of a sector", Image { capacity: 1535, ..Image::default() }),
            ("more blocks than the disk has", Image { map: vec![FREE, 0, ZERO, FREE], ..Image::default() }),
            ("fewer blocks than the disk has", Image { map: vec![FREE, 0], ..Image::default() }),
            ("block map too large", free(512, MOST_ENTRIES + 1, (u64::from(MOST_ENTRIES) + 1) * 512)),
            ("block map inside the header", Image { table: 452, map: vec![0, FREE, ZERO], ..Image::default() }),
            ("data inside the block map", Image { start: 520, ..Image::default() }),
        ] {
            let data = image.bytes();
            assert_eq!(refusal(open(&data)), MALFORMED, "{what}");
        }
        let oversized =
            free(LARGEST_BLOCK, (LARGEST_DISK / u64::from(LARGEST_BLOCK)) as u32 + 1, LARGEST_DISK + 512).bytes();
        assert_eq!(refusal(open(&oversized)), TOO_LARGE.to_string(), "disk too large");
        let data = Image::default().bytes();
        assert_eq!(refusal(open(&data[..data.len() - 1])), MALFORMED);
    }

    #[test]
    fn a_header_at_each_limit_is_read() {
        let free = |block, count: u32, capacity| Image {
            block,
            capacity,
            allocated: 0,
            map: vec![FREE; count as usize],
            start: 512 + count * 4,
            ..Image::default()
        };
        for (what, image) in [
            ("the default", Image::default()),
            ("block map right after the header", Image { table: 456, ..Image::default() }),
            ("data right after the block map", Image { start: 524, ..Image::default() }),
            (
                "largest block and disk",
                free(LARGEST_BLOCK, (LARGEST_DISK / u64::from(LARGEST_BLOCK)) as u32, LARGEST_DISK),
            ),
            ("largest block map", free(512, MOST_ENTRIES, u64::from(MOST_ENTRIES) * 512)),
            ("last block partly used", Image { capacity: 512, block: 1024, map: vec![0], ..Image::default() }),
        ] {
            let data = image.bytes();
            let decoder = open(&data).unwrap_or_else(|e| panic!("{what}: {e:?}"));
            assert_eq!((decoder.virtual_size(), decoder.map_bytes()), (image.capacity, image.map.len() * 4), "{what}");
        }
    }

    #[test]
    fn a_block_map_names_each_stored_block_once() {
        let dynamic = |allocated, map: [u32; 3]| Image { allocated, map: map.to_vec(), ..Image::default() };
        let fixed = |allocated, map: [u32; 3]| Image { words: vec![(76, 2)], ..dynamic(allocated, map) };
        for (what, image) in [
            ("a block past the stored ones", dynamic(1, [FREE, 1, ZERO])),
            ("one block named twice", dynamic(2, [0, 1, 1])),
            ("a stored block never named", dynamic(2, [FREE, 0, ZERO])),
            ("more stored blocks than the disk has", dynamic(4, [0, 1, 2])),
            ("a fixed disk with a free block", fixed(3, [0, FREE, 1])),
            ("a fixed disk with a zero block", fixed(3, [0, 1, ZERO])),
            ("a fixed disk with blocks left out", fixed(2, [0, 1, 1])),
        ] {
            let data = image.bytes();
            assert_eq!(refusal(open(&data)), MALFORMED, "{what}");
        }
        assert!(open(&fixed(3, [2, 0, 1]).bytes()).is_ok());
    }

    #[test]
    fn a_disk_that_needs_another_is_not_standalone() {
        for kind in [0, 3, 4, 5] {
            let data = Image { words: vec![(76, kind)], ..Image::default() }.bytes();
            assert_eq!(refusal(open(&data)), NOT_STANDALONE, "type {kind}");
        }
        for at in 424..456 {
            let mut data = Image::default().bytes();
            data[at] = 1;
            assert_eq!(refusal(open(&data)), NOT_STANDALONE, "byte {at}");
        }
    }

    #[test]
    fn a_layer_matches_the_registry_and_its_parent_in_every_field() {
        let [root, child, revision, change] = std::array::from_fn(|_| MachineId::new_v4());
        let layer = |image: &Image, own: [MachineId; 2], parent: Option<[MachineId; 2]>| {
            let mut data = image.bytes();
            for (at, id) in [392, 408, 424, 440].into_iter().zip(own.into_iter().chain(parent.into_iter().flatten())) {
                data[at..at + 16].copy_from_slice(&id.to_bytes_le());
            }
            data
        };
        let difference = || Image { words: vec![(76, 4)], ..Image::default() };
        let base = layer(&Image::default(), [root, revision], None);
        let write_temp = |bytes: &[u8]| {
            use std::io::Write;
            let mut f = tempfile::tempfile().unwrap();
            f.write_all(bytes).unwrap();
            Arc::new(f)
        };
        let chain = |data: &[u8], id, parent, budget: &mut usize| {
            SharedLayer::open_chain(write_temp(data), data.len() as u64, id, parent, budget)
        };
        let mut budget = 1024usize;
        let parent = chain(&base, root, None, &mut budget).unwrap();
        assert_eq!(budget, 1024 - 12);
        let good = layer(&difference(), [child, change], Some([root, revision]));
        let child_layer = chain(&good, child, Some(Arc::clone(&parent)), &mut budget).unwrap();
        assert_eq!(budget, 1024 - 24);
        let mut tiny = 8usize;
        assert_eq!(refusal(chain(&base, root, None, &mut tiny)), "The snapshot chain exceeds the metadata budget");
        assert_eq!(tiny, 8);
        let mut base_bytes = Vec::new();
        ChainDecoder::new(Arc::clone(&parent)).read_to_end(&mut base_bytes).unwrap();
        let mut child_bytes = Vec::new();
        ChainDecoder::new(child_layer).read_to_end(&mut child_bytes).unwrap();
        assert_eq!(base_bytes.len(), 1536);
        assert_eq!(child_bytes.len(), 1536);

        let registry = "VDI UUID or modification UUID does not match the media registry";
        assert_eq!(refusal(chain(&base, child, None, &mut budget)), registry);
        let mut unset = base.clone();
        unset[408..424].fill(0);
        assert_eq!(refusal(chain(&unset, root, None, &mut budget)), registry);

        let link = "VDI parent UUID or modification UUID does not match";
        for (what, named) in [("UUID", [child, revision]), ("modification UUID", [root, change])] {
            let data = layer(&difference(), [child, change], Some(named));
            assert_eq!(refusal(chain(&data, child, Some(Arc::clone(&parent)), &mut budget)), link, "{what}");
        }

        let geometry = "VDI differencing disk geometry does not match its parent";
        for (what, image) in [
            ("block size", Image { block: 1024, map: vec![FREE, 0], ..difference() }),
            ("disk size", Image { capacity: 1024, map: vec![FREE, 0], ..difference() }),
        ] {
            let data = layer(&image, [child, change], Some([root, revision]));
            assert_eq!(refusal(chain(&data, child, Some(Arc::clone(&parent)), &mut budget)), geometry, "{what}");
        }
        assert_eq!(refusal(chain(&base, root, Some(Arc::clone(&parent)), &mut budget)), NOT_STANDALONE);
    }

    #[test]
    fn refuses_linkage_truncation_and_aliases() {
        let base = fixture(1, [FREE, 0, ZERO], 1);
        for (byte, changed) in [(76, 4), (424, 1), (440, 1), (512, 0), (516, 1)] {
            let mut invalid = base.clone();
            if matches!(byte, 512 | 516) {
                invalid[byte..byte + 4].copy_from_slice(&u32::from(changed).to_le_bytes());
            } else {
                invalid[byte] = changed;
            }
            assert!(open(&invalid).is_err());
        }
        assert!(open(&base[..base.len() - 1]).is_err());
    }

    #[test]
    fn oversized_vdi_names_the_128_gib_limit_while_corrupt_headers_stay_malformed() {
        let block = 1u64 << 20;
        let capacity = MAX_DISK + (1u64 << 30);
        let count = (capacity / block) as u32;
        let table = 512u32;
        let start = table + count * 4;
        let mut img = vec![0u8; start as usize];
        img[64..68].copy_from_slice(&0xbeda_107fu32.to_le_bytes());
        img[68..72].copy_from_slice(&0x0001_0001u32.to_le_bytes());
        img[72..76].copy_from_slice(&400u32.to_le_bytes());
        img[76..80].copy_from_slice(&1u32.to_le_bytes());
        img[340..344].copy_from_slice(&table.to_le_bytes());
        img[344..348].copy_from_slice(&start.to_le_bytes());
        img[360..364].copy_from_slice(&512u32.to_le_bytes());
        img[368..376].copy_from_slice(&capacity.to_le_bytes());
        img[376..380].copy_from_slice(&(block as u32).to_le_bytes());
        img[384..388].copy_from_slice(&count.to_le_bytes());
        let err = open(&img).err().unwrap().to_string();
        assert!(err.contains("128 GiB"), "{err}");

        let mut bad = fixture(1, [FREE, 0, ZERO], 1);
        bad[68..72].copy_from_slice(&0x0002_0000u32.to_le_bytes());
        let err = open(&bad).err().unwrap().to_string();
        assert!(err.contains("Malformed"), "{err}");
    }
}
