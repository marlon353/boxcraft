//! Standalone fixed and dynamic VHD per Microsoft's Virtual Hard Disk Image Format Specification.
//! Read only the original image, never any parent metadata.
use super::{Error, raw::MAX_DISK};
use std::io::{Read, Seek, SeekFrom};

const FOOTER: usize = 512;
const BAD: Error = Error::Appliance("Malformed or unsupported VHD disk");

mod dynamic;

fn word(bytes: &[u8], i: usize) -> u32 {
    u32::from_be_bytes(bytes[i..i + 4].try_into().unwrap())
}

fn wide(bytes: &[u8], i: usize) -> u64 {
    u64::from_be_bytes(bytes[i..i + 8].try_into().unwrap())
}

fn checksum(bytes: &[u8], i: usize) -> u32 {
    !bytes[..i].iter().chain(&bytes[i + 4..]).map(|&b| u32::from(b)).sum::<u32>()
}

pub(crate) fn open<'a, R: Read + Seek + Send + 'a>(
    mut file: R,
    length: u64,
) -> Result<(u64, Box<dyn Read + Send + 'a>), Error> {
    let end = length.checked_sub(FOOTER as u64).ok_or(BAD)?;
    let mut footer = [0; FOOTER];
    file.seek(SeekFrom::Start(end))?;
    file.read_exact(&mut footer)?;
    let capacity = wide(&footer, 48);
    if &footer[..8] != b"conectix"
        || word(&footer, 8) & !3 != 0
        || word(&footer, 8) & 2 == 0
        || word(&footer, 12) != 0x0001_0000
        || capacity == 0
        || capacity > MAX_DISK
        || !capacity.is_multiple_of(512)
        || word(&footer, 64) != checksum(&footer, 64)
    {
        return Err(BAD);
    }
    let offset = wide(&footer, 16);
    let reader: Box<dyn Read + Send + 'a> = match word(&footer, 60) {
        2 if offset == u64::MAX && capacity == end => {
            file.seek(SeekFrom::Start(0))?;
            Box::new(file.take(capacity))
        }
        3 => Box::new(dynamic::Dynamic::open(file, &footer, end, offset, capacity)?),
        4 => return Err(Error::Appliance("Differencing VHD disks cannot be imported; flatten the disk first")),
        _ => return Err(BAD),
    };
    Ok((capacity, reader))
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::collection::vec;
    use proptest::option;
    use proptest::prelude::{Just, Strategy, any, prop_assert_eq, proptest};
    use std::io::Cursor;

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
        image[3072..3584].fill(99); // Poison data for a sector the bitmap marks absent.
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

    /// A dynamic image as its generator describes it: the block size, the capacity, each block's
    /// optional (fill seed, per-sector bitmap), the order of allocated blocks in the file, and the
    /// sizes of successive reads.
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

    /// Builds the image and the contents it should read back as.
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
                    // Absent sectors hold the same bytes, which the reader must not return.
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
}
