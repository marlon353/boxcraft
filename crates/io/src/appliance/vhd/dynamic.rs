//! Standalone dynamic and parented differencing VHD blocks. The caller has validated the trailing footer and type.
use super::{BAD, Error, FOOTER, checksum, wide, word};
use std::io::{self, Read, Seek, SeekFrom};

pub(super) const FREE: u32 = u32::MAX;
const MAX_TABLE: u64 = 4 * 1024 * 1024;
pub(super) const SECTOR: u64 = 512;

pub(super) struct ParsedDynamic {
    pub(super) offsets: Vec<u32>,
    pub(super) bitmap_bytes: usize,
    pub(super) block: usize,
}

pub(super) fn parse_dynamic<R: Read + Seek>(
    file: &mut R,
    footer: &[u8; FOOTER],
    end: u64,
    header: u64,
    size: u64,
    parent_unique_id: Option<[u8; 16]>,
    budget: Option<&mut usize>,
) -> Result<ParsedDynamic, Error> {
    let header_end = header.checked_add(1024).ok_or(BAD)?;
    if header < SECTOR || !header.is_multiple_of(SECTOR) || header_end > end {
        return Err(BAD);
    }
    let mut leading = [0; FOOTER];
    file.seek(SeekFrom::Start(0))?;
    file.read_exact(&mut leading)?;
    if leading != *footer {
        return Err(BAD);
    }
    let mut h = [0; 1024];
    file.seek(SeekFrom::Start(header))?;
    file.read_exact(&mut h)?;
    let table = wide(&h, 16);
    let count = u64::from(word(&h, 28));
    let block = u64::from(word(&h, 32));
    if &h[..8] != b"cxsparse"
        || wide(&h, 8) != u64::MAX
        || word(&h, 24) != 0x0001_0000
        || word(&h, 36) != checksum(&h, 36)
        || !(SECTOR..=16 * 1024 * 1024).contains(&block)
        || !block.is_power_of_two()
        || count != size.div_ceil(block)
        || count * 4 > MAX_TABLE
        || table < header_end
        || !table.is_multiple_of(SECTOR)
    {
        return Err(BAD);
    }
    match parent_unique_id {
        None => {
            if h[40..].iter().any(|&b| b != 0) {
                return Err(BAD);
            }
        }
        Some(expected) => {
            // Verify only the 16-byte parent unique ID. Parent Unicode Name and Parent Locator
            // entries are intentionally never parsed or resolved against the filesystem.
            if h[40..56] != expected {
                return Err(Error::Appliance("VHD parent UUID does not match"));
            }
        }
    }
    let table_end = table.checked_add((count * 4).next_multiple_of(SECTOR)).ok_or(BAD)?;
    if table_end > end {
        return Err(BAD);
    }
    let map_bytes = (count as usize).saturating_mul(4);
    if let Some(remaining) = budget {
        if map_bytes > *remaining {
            return Err(Error::Appliance("The snapshot chain exceeds the metadata budget"));
        }
        *remaining -= map_bytes;
    }
    let bitmap_bytes = block.div_ceil(SECTOR * 8).next_multiple_of(SECTOR);
    let extent = bitmap_bytes + block;
    let mut offsets = Vec::with_capacity(count as usize);
    let mut allocated = Vec::with_capacity(count as usize);
    file.seek(SeekFrom::Start(table))?;
    let mut table_reader = std::io::BufReader::new(file);
    for _ in 0..count {
        let mut entry = [0; 4];
        table_reader.read_exact(&mut entry)?;
        let entry = u32::from_be_bytes(entry);
        if entry != FREE {
            let start = u64::from(entry) * SECTOR;
            if start < table_end || start + extent > end {
                return Err(BAD);
            }
            allocated.push(start);
        }
        offsets.push(entry);
    }
    allocated.sort_unstable();
    if allocated.windows(2).any(|pair| pair[0] + extent > pair[1]) {
        return Err(BAD);
    }
    Ok(ParsedDynamic { offsets, bitmap_bytes: bitmap_bytes as usize, block: block as usize })
}

pub(super) struct Dynamic<R> {
    file: R,
    offsets: Vec<u32>,
    data: Vec<u8>,
    bitmap_bytes: usize,
    block: usize,
    cached: Option<usize>,
    position: u64,
    size: u64,
}

impl<R: Read + Seek> Dynamic<R> {
    pub(super) fn open(mut file: R, footer: &[u8; FOOTER], end: u64, header: u64, size: u64) -> Result<Self, Error> {
        let parsed = parse_dynamic(&mut file, footer, end, header, size, None, None)?;
        Ok(Self {
            file,
            offsets: parsed.offsets,
            data: vec![0; parsed.bitmap_bytes + parsed.block],
            bitmap_bytes: parsed.bitmap_bytes,
            block: parsed.block,
            cached: None,
            position: 0,
            size,
        })
    }
}

impl<R: Read + Seek> Read for Dynamic<R> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if out.is_empty() || self.position == self.size {
            return Ok(0);
        }
        let index = (self.position / self.block as u64) as usize;
        let offset = (self.position % self.block as u64) as usize;
        let count = (out.len().min(self.block - offset) as u64).min(self.size - self.position) as usize;
        let entry = self.offsets[index];
        if entry == FREE {
            out[..count].fill(0);
        } else {
            if self.cached != Some(index) {
                self.cached = None;
                self.file.seek(SeekFrom::Start(u64::from(entry) * SECTOR))?;
                self.file.read_exact(&mut self.data)?;
                let (bitmap, data) = self.data.split_at_mut(self.bitmap_bytes);
                // Sector zero is the highest bit of the first bitmap byte.
                for (sector, bytes) in data.as_chunks_mut::<{ SECTOR as usize }>().0.iter_mut().enumerate() {
                    if bitmap[sector / 8] & (0x80 >> (sector % 8)) == 0 {
                        bytes.fill(0);
                    }
                }
                self.cached = Some(index);
            }
            let start = self.bitmap_bytes + offset;
            out[..count].copy_from_slice(&self.data[start..start + count]);
        }
        self.position += count as u64;
        Ok(count)
    }
}
