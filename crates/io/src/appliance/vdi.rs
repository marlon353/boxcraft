//! Standalone VirtualBox VDI 1.1, based on the documented fields in
//! Oracle VirtualBox's VDICore.h. No path, parent lookup or guest execution.
use super::Error;
use super::raw::MAX_DISK;
use boxcraft_model::MachineId;
use std::io::{self, Read, Seek, SeekFrom};

const HEADER: usize = 456;
const MAP_CAP: u64 = 4 * 1024 * 1024;
const FREE: u32 = u32::MAX;
const ZERO: u32 = u32::MAX - 1;
const BAD: Error = Error::Appliance("Malformed or unsupported VDI 1.1 disk");
const LINKED: Error = Error::Appliance("Only standalone dynamic or fixed VDI disks without snapshots are supported");

pub(crate) struct Decoder<R> {
    file: R,
    map: Vec<u32>,
    block: u64,
    start: u64,
    capacity: u64,
    position: u64,
    id: MachineId,
    modification: [u8; 16],
    parent: Option<Box<Self>>,
}

impl<R: Read + Seek> Decoder<R> {
    pub(crate) fn open(file: R, length: u64) -> Result<Self, Error> {
        Self::layer(file, length, None)
    }

    pub(crate) fn open_chain(file: R, length: u64, id: MachineId, parent: Option<Self>) -> Result<Self, Error> {
        let decoder = Self::layer(file, length, parent.map(Box::new))?;
        if decoder.id != id || decoder.modification == [0; 16] {
            return Err(Error::Appliance("VDI UUID or modification UUID does not match the media registry"));
        }
        Ok(decoder)
    }

    fn layer(mut file: R, length: u64, parent: Option<Box<Self>>) -> Result<Self, Error> {
        let mut h = [0; HEADER];
        file.seek(SeekFrom::Start(0))?;
        file.read_exact(&mut h)?;
        let n = |i: usize| u32::from_le_bytes(h[i..i + 4].try_into().unwrap());
        let w = |i| u64::from(n(i));
        if n(64) != 0xbeda_107f || n(68) != 0x0001_0001 || w(72) < (HEADER - 72) as u64 {
            return Err(BAD);
        }
        let fixed = match (n(76), parent.as_ref()) {
            (1, None) => false,
            (2, None) => true,
            (4, Some(parent)) => {
                if MachineId::from_bytes_le(h[424..440].try_into().unwrap()) != parent.id
                    || h[440..456] != parent.modification
                {
                    return Err(Error::Appliance("VDI parent UUID or modification UUID does not match"));
                }
                false
            }
            _ => return Err(LINKED),
        };
        if parent.is_none() && h[424..456].iter().any(|&v| v != 0) {
            return Err(LINKED);
        }
        let (table, start, block, count, allocated) = (w(340), w(344), w(376), w(384), w(388));
        let capacity = u64::from_le_bytes(h[368..376].try_into().unwrap());
        if n(80) != 0
            || n(360) != 512
            || n(380) != 0
            || !(512..=16 * 1024 * 1024).contains(&block)
            || !block.is_power_of_two()
            || capacity == 0
            || capacity > MAX_DISK
            || !capacity.is_multiple_of(512)
            || capacity.div_ceil(block) != count
            || allocated > count
            || (fixed && allocated != count)
            || count * 4 > MAP_CAP
            || table < 72 + w(72)
            || start < table + count * 4
            || start + allocated * block > length
        {
            return Err(BAD);
        }
        if parent.as_ref().is_some_and(|p| p.block != block || p.capacity != capacity) {
            return Err(Error::Appliance("VDI differencing disk geometry does not match its parent"));
        }
        let mut map = Vec::with_capacity(count as usize);
        let mut used = vec![false; allocated as usize];
        file.seek(SeekFrom::Start(table))?;
        let mut reader = io::BufReader::new(&mut file);
        for _ in 0..count {
            let mut entry = [0; 4];
            reader.read_exact(&mut entry)?;
            let index = u32::from_le_bytes(entry);
            if fixed || !matches!(index, FREE | ZERO) {
                let seen = used.get_mut(index as usize).ok_or(BAD)?;
                if *seen {
                    return Err(BAD);
                }
                *seen = true;
            }
            map.push(index);
        }
        if used.contains(&false) {
            return Err(BAD);
        }
        Ok(Self {
            file,
            map,
            block,
            start,
            capacity,
            position: 0,
            id: MachineId::from_bytes_le(h[392..408].try_into().unwrap()),
            modification: h[408..424].try_into().unwrap(),
            parent,
        })
    }

    pub(crate) fn map_bytes(&self) -> usize {
        self.map.len() * 4 + self.parent.as_ref().map_or(0, |p| p.map_bytes())
    }

    pub(crate) fn virtual_size(&self) -> u64 {
        self.capacity
    }
}

impl<R: Read + Seek> Read for Decoder<R> {
    fn read(&mut self, dst: &mut [u8]) -> io::Result<usize> {
        let offset = self.position % self.block;
        let count = (dst.len() as u64).min(self.capacity - self.position).min(self.block - offset) as usize;
        if count == 0 {
            return Ok(0);
        }
        let index = self.map[(self.position / self.block) as usize];
        if index == FREE {
            if let Some(parent) = &mut self.parent {
                parent.position = self.position;
                parent.read_exact(&mut dst[..count])?;
            } else {
                dst[..count].fill(0);
            }
        } else if index == ZERO {
            dst[..count].fill(0);
        } else {
            self.file.seek(SeekFrom::Start(self.start + u64::from(index) * self.block + offset))?;
            self.file.read_exact(&mut dst[..count])?;
        }
        self.position += count as u64;
        Ok(count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::collection::vec;
    use proptest::option;
    use proptest::prelude::{Just, Strategy, any, prop_assert_eq, proptest};
    use std::io::Cursor;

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

    /// A dynamic VDI as its generator describes it: the block size, the capacity, each block's map
    /// entry (`None` for free, `Some(None)` for zero, `Some(Some(seed))` for stored data), the order
    /// of stored blocks in the file, and the sizes of successive reads.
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

    /// Builds the image and the contents it should read back as.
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
        let parent = || Decoder::open_chain(Cursor::new(&base), base.len() as u64, root, None).unwrap();
        let mut decoder =
            Decoder::open_chain(Cursor::new(&difference), difference.len() as u64, child, Some(parent())).unwrap();
        let mut out = Vec::new();
        decoder.read_to_end(&mut out).unwrap();
        assert_eq!(out, [1, 0, 1].into_iter().flat_map(|v| [v; 512]).collect::<Vec<_>>());
        difference[440] ^= 1;
        assert!(Decoder::open_chain(Cursor::new(&difference), difference.len() as u64, child, Some(parent())).is_err());
        assert!(Decoder::open(Cursor::new(&difference), difference.len() as u64).is_err());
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
}
