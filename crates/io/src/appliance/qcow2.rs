//! Standalone QEMU QCOW2 v2/v3 reader based on the published QCOW2 image format specification
//! (<https://www.qemu.org/docs/master/interop/qcow2.html>). Reads uncompressed and deflate-compressed
//! standalone images in process without invoking external tools or opening backing/external files.
use super::Error;
use super::raw::{MAX_DISK, TOO_LARGE};
use flate2::read::DeflateDecoder;
use std::collections::HashSet;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};

const MAGIC: &[u8; 4] = b"QFI\xfb";
const MIN_V2_HEADER: usize = 72;
const MIN_V3_HEADER: usize = 104;
const MIN_CLUSTER_BITS: u32 = 9;
const MAX_CLUSTER_BITS: u32 = 21;
/// Cumulative cap on L1 + L2 metadata bytes inspected upfront during `open`.
const METADATA_BUDGET: u64 = 64 * 1024 * 1024;
const L1_OFFSET_MASK: u64 = 0x00ff_ffff_ffff_fe00;
const L2_OFFSET_MASK: u64 = 0x00ff_ffff_ffff_fe00;
const OFLAG_COPIED: u64 = 1 << 63;
const OFLAG_COMPRESSED: u64 = 1 << 62;
const OFLAG_ZERO: u64 = 1;

const INCOMPAT_DIRTY: u64 = 1 << 0;
const INCOMPAT_CORRUPT: u64 = 1 << 1;
const INCOMPAT_DATA_FILE: u64 = 1 << 2;
const INCOMPAT_COMPRESSION_TYPE: u64 = 1 << 3;
const INCOMPAT_EXTENDED_L2: u64 = 1 << 4;
const KNOWN_INCOMPAT: u64 =
    INCOMPAT_DIRTY | INCOMPAT_CORRUPT | INCOMPAT_DATA_FILE | INCOMPAT_COMPRESSION_TYPE | INCOMPAT_EXTENDED_L2;

const BAD: Error = Error::Appliance("Malformed or unsupported QCOW2 disk");
const BACKED: Error = Error::Appliance("QCOW2 disks with a backing file cannot be imported; flatten the disk first");
const ENCRYPTED: Error = Error::Appliance("Encrypted QCOW2 disks cannot be imported");
const SNAPSHOTS: Error = Error::Appliance(
    "QCOW2 disks with internal snapshots cannot be imported directly; flatten or remove snapshots first",
);
const DIRTY: Error = Error::Appliance("QCOW2 disk is marked dirty or in use; power off and check the image first");
const CORRUPT: Error = Error::Appliance("QCOW2 disk is marked corrupt and cannot be imported");
const EXTERNAL_DATA: Error =
    Error::Appliance("QCOW2 disks with an external data file cannot be imported; flatten the disk first");
const UNSUPPORTED_COMPRESSION: Error =
    Error::Appliance("QCOW2 compression type is not supported; decompress or flatten the disk first");
const EXTENDED_L2: Error =
    Error::Appliance("QCOW2 disks with extended L2 entries cannot be imported; convert the disk first");
const BUDGET_EXCEEDED: Error = Error::Appliance("QCOW2 metadata exceeds the validation budget");

fn be_u32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_be_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

fn be_u64(bytes: &[u8], offset: usize) -> u64 {
    u64::from_be_bytes(bytes[offset..offset + 8].try_into().unwrap())
}

fn ranges_overlap(a_start: u64, a_len: u64, b_start: u64, b_len: u64) -> bool {
    let Some(a_end) = a_start.checked_add(a_len) else {
        return true;
    };
    let Some(b_end) = b_start.checked_add(b_len) else {
        return true;
    };
    a_start < b_end && b_start < a_end
}

fn compressed_span(entry: u64, cluster_bits: u32, cluster_size: u64, file_length: u64) -> Result<(u64, usize), Error> {
    // Per the QCOW2 spec: x = 62 - (cluster_bits - 8), bits [0, x) are the host byte offset,
    // and bits [x, 62) give the number of additional 512-byte sectors to read.
    let x = 62 - (cluster_bits - 8);
    let host_offset = entry & ((1u64 << x) - 1);
    let nb_csectors = (entry >> x) & ((1u64 << (62 - x)) - 1);
    if host_offset < cluster_size || host_offset >= file_length {
        return Err(BAD);
    }
    let raw_len = nb_csectors
        .checked_add(1)
        .and_then(|s| s.checked_mul(512))
        .and_then(|n| n.checked_sub(host_offset & 511))
        .filter(|&n| n > 0)
        .ok_or(BAD)?;
    let clamped = raw_len.min(file_length - host_offset);
    if clamped == 0 || clamped > cluster_size.saturating_add(1024) {
        return Err(BAD);
    }
    usize::try_from(clamped).map(|n| (host_offset, n)).map_err(|_| BAD)
}

fn read_u64_table<R: Read + Seek>(file: &mut R, offset: u64, entries: usize) -> Result<Vec<u64>, Error> {
    let byte_len = entries.checked_mul(8).ok_or(BAD)?;
    let mut raw = vec![0u8; byte_len];
    file.seek(SeekFrom::Start(offset))?;
    file.read_exact(&mut raw)?;
    Ok(raw.as_chunks::<8>().0.iter().map(|chunk| u64::from_be_bytes(*chunk)).collect())
}

pub(crate) struct Decoder<R: Read + Seek = File> {
    file: R,
    file_length: u64,
    version: u32,
    cluster_bits: u32,
    cluster_size: u64,
    l2_entries: u64,
    virtual_size: u64,
    l1: Vec<u64>,
    pos: u64,
    cached_l2_idx: Option<usize>,
    cached_l2: Vec<u64>,
    cached_cluster: Option<u64>,
    cluster_buf: Vec<u8>,
    compressed_buf: Vec<u8>,
}

impl<R: Read + Seek> Decoder<R> {
    pub(crate) fn open(mut file: R, length: u64) -> Result<Self, Error> {
        if length < MIN_V2_HEADER as u64 {
            return Err(BAD);
        }
        let mut h2 = [0u8; MIN_V2_HEADER];
        file.seek(SeekFrom::Start(0))?;
        file.read_exact(&mut h2)?;
        if &h2[..4] != MAGIC {
            return Err(BAD);
        }
        let version = be_u32(&h2, 4);
        if !matches!(version, 2 | 3) {
            return Err(BAD);
        }
        let backing_offset = be_u64(&h2, 8);
        let backing_size = be_u32(&h2, 16);
        if backing_offset != 0 || backing_size != 0 {
            return Err(BACKED);
        }
        let cluster_bits = be_u32(&h2, 20);
        if !(MIN_CLUSTER_BITS..=MAX_CLUSTER_BITS).contains(&cluster_bits) {
            return Err(BAD);
        }
        let cluster_size = 1u64 << cluster_bits;
        let virtual_size = be_u64(&h2, 24);
        if virtual_size == 0 || !virtual_size.is_multiple_of(512) {
            return Err(BAD);
        }
        if virtual_size > MAX_DISK {
            return Err(TOO_LARGE);
        }
        let crypt_method = be_u32(&h2, 32);
        if crypt_method != 0 {
            return Err(ENCRYPTED);
        }
        let l1_size = be_u32(&h2, 36);
        let l1_table_offset = be_u64(&h2, 40);
        let nb_snapshots = be_u32(&h2, 60);
        let snapshots_offset = be_u64(&h2, 64);
        if nb_snapshots != 0 || snapshots_offset != 0 {
            return Err(SNAPSHOTS);
        }

        if version == 3 {
            if length < MIN_V3_HEADER as u64 {
                return Err(BAD);
            }
            let mut h3 = [0u8; MIN_V3_HEADER - MIN_V2_HEADER];
            file.read_exact(&mut h3)?;
            let incompat = be_u64(&h3, 0);
            let refcount_order = be_u32(&h3, 24);
            let header_length = be_u32(&h3, 28);
            if u64::from(header_length) < MIN_V3_HEADER as u64
                || u64::from(header_length) > cluster_size
                || u64::from(header_length) > length
                || refcount_order > 6
            {
                return Err(BAD);
            }
            if incompat & INCOMPAT_DIRTY != 0 {
                return Err(DIRTY);
            }
            if incompat & INCOMPAT_CORRUPT != 0 {
                return Err(CORRUPT);
            }
            if incompat & INCOMPAT_DATA_FILE != 0 {
                return Err(EXTERNAL_DATA);
            }
            if incompat & INCOMPAT_EXTENDED_L2 != 0 {
                return Err(EXTENDED_L2);
            }
            if incompat & !KNOWN_INCOMPAT != 0 {
                return Err(BAD);
            }
            if incompat & INCOMPAT_COMPRESSION_TYPE != 0 {
                if header_length < 105 {
                    return Err(BAD);
                }
                let mut comp = [0u8; 1];
                file.read_exact(&mut comp)?;
                if comp[0] != 0 {
                    return Err(UNSUPPORTED_COMPRESSION);
                }
            }
        } else if (MIN_V2_HEADER as u64) > cluster_size {
            return Err(BAD);
        }

        let l2_entries = cluster_size / 8;
        let total_clusters = virtual_size.div_ceil(cluster_size);
        let needed_l1 = total_clusters.div_ceil(l2_entries);
        if u64::from(l1_size) < needed_l1 {
            return Err(BAD);
        }
        let l1_total_bytes = u64::from(l1_size).checked_mul(8).ok_or(BAD)?;
        if l1_total_bytes > METADATA_BUDGET {
            return Err(BUDGET_EXCEEDED);
        }
        if l1_table_offset < cluster_size
            || !l1_table_offset.is_multiple_of(cluster_size)
            || l1_table_offset.checked_add(l1_total_bytes).is_none_or(|end| end > length)
        {
            return Err(BAD);
        }

        let needed_l1_usize = usize::try_from(needed_l1).map_err(|_| BAD)?;
        let l1 = read_u64_table(&mut file, l1_table_offset, needed_l1_usize)?;

        // Upfront validation of every active L1 and L2 table within the metadata budget so
        // `inspect` rejects corrupt, truncated, or out-of-bounds images before any copy begins.
        let mut remaining_budget = METADATA_BUDGET.saturating_sub(l1_total_bytes);
        let mut seen_l2 = HashSet::new();
        let l2_entries_usize = usize::try_from(l2_entries).map_err(|_| BAD)?;
        let allowed_std_flags =
            if version == 3 { L2_OFFSET_MASK | OFLAG_COPIED | OFLAG_ZERO } else { L2_OFFSET_MASK | OFLAG_COPIED };
        for &l1_entry in &l1 {
            if (l1_entry & !(L1_OFFSET_MASK | OFLAG_COPIED)) != 0 {
                return Err(BAD);
            }
            let l2_offset = l1_entry & L1_OFFSET_MASK;
            if l2_offset == 0 {
                continue;
            }
            if l2_offset < cluster_size
                || !l2_offset.is_multiple_of(cluster_size)
                || l2_offset.checked_add(cluster_size).is_none_or(|end| end > length)
                || ranges_overlap(l2_offset, cluster_size, l1_table_offset, l1_total_bytes)
            {
                return Err(BAD);
            }
            if !seen_l2.insert(l2_offset) {
                continue;
            }
            if cluster_size > remaining_budget {
                return Err(BUDGET_EXCEEDED);
            }
            remaining_budget -= cluster_size;
            let l2 = read_u64_table(&mut file, l2_offset, l2_entries_usize)?;
            for &entry in &l2 {
                if (entry & OFLAG_COMPRESSED) != 0 {
                    compressed_span(entry, cluster_bits, cluster_size, length)?;
                } else {
                    if (entry & !allowed_std_flags) != 0 {
                        return Err(BAD);
                    }
                    if version == 3 && (entry & OFLAG_ZERO) != 0 {
                        continue;
                    }
                    let offset = entry & L2_OFFSET_MASK;
                    if offset != 0
                        && (offset < cluster_size
                            || !offset.is_multiple_of(cluster_size)
                            || offset.checked_add(cluster_size).is_none_or(|end| end > length))
                    {
                        return Err(BAD);
                    }
                }
            }
        }

        let cluster_usize = usize::try_from(cluster_size).map_err(|_| BAD)?;
        Ok(Self {
            file,
            file_length: length,
            version,
            cluster_bits,
            cluster_size,
            l2_entries,
            virtual_size,
            l1,
            pos: 0,
            cached_l2_idx: None,
            cached_l2: Vec::new(),
            cached_cluster: None,
            cluster_buf: vec![0u8; cluster_usize],
            compressed_buf: Vec::new(),
        })
    }

    pub(crate) fn virtual_size(&self) -> u64 {
        self.virtual_size
    }

    fn l2_entry(&mut self, cluster_idx: u64) -> io::Result<u64> {
        let l1_idx = usize::try_from(cluster_idx / self.l2_entries)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "L1 index overflow"))?;
        let l2_idx = usize::try_from(cluster_idx % self.l2_entries)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "L2 index overflow"))?;
        let l2_offset = self.l1[l1_idx] & L1_OFFSET_MASK;
        if l2_offset == 0 {
            return Ok(0);
        }
        if self.cached_l2_idx != Some(l1_idx) {
            let entries = usize::try_from(self.l2_entries)
                .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "L2 table size overflow"))?;
            self.cached_l2 = read_u64_table(&mut self.file, l2_offset, entries)
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
            self.cached_l2_idx = Some(l1_idx);
        }
        Ok(self.cached_l2[l2_idx])
    }

    fn load_cluster(&mut self, cluster_idx: u64, entry: u64) -> io::Result<()> {
        if self.cached_cluster == Some(cluster_idx) {
            return Ok(());
        }
        if (entry & OFLAG_COMPRESSED) != 0 {
            let (host_offset, read_len) =
                compressed_span(entry, self.cluster_bits, self.cluster_size, self.file_length)
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
            self.compressed_buf.resize(read_len, 0);
            self.file.seek(SeekFrom::Start(host_offset))?;
            self.file.read_exact(&mut self.compressed_buf)?;
            let mut inflate = DeflateDecoder::new(self.compressed_buf.as_slice());
            inflate.read_exact(&mut self.cluster_buf)?;
            // Reject streams that expand past one cluster rather than silently truncating them.
            let mut extra = [0u8; 1];
            if inflate.read(&mut extra)? != 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "Compressed QCOW2 cluster exceeds cluster size",
                ));
            }
        } else {
            let offset = entry & L2_OFFSET_MASK;
            self.file.seek(SeekFrom::Start(offset))?;
            self.file.read_exact(&mut self.cluster_buf)?;
        }
        self.cached_cluster = Some(cluster_idx);
        Ok(())
    }
}

impl<R: Read + Seek> Read for Decoder<R> {
    fn read(&mut self, mut out: &mut [u8]) -> io::Result<usize> {
        let mut total = 0usize;
        while self.pos < self.virtual_size && !out.is_empty() {
            let cluster_idx = self.pos / self.cluster_size;
            let in_cluster = (self.pos % self.cluster_size) as usize;
            let avail = ((self.cluster_size - in_cluster as u64).min(self.virtual_size - self.pos)) as usize;
            let take = avail.min(out.len());
            let entry = self.l2_entry(cluster_idx)?;
            let is_zero = (entry & OFLAG_COMPRESSED) == 0
                && ((self.version == 3 && (entry & OFLAG_ZERO) != 0) || (entry & L2_OFFSET_MASK) == 0);
            if is_zero {
                out[..take].fill(0);
            } else {
                self.load_cluster(cluster_idx, entry)?;
                out[..take].copy_from_slice(&self.cluster_buf[in_cluster..in_cluster + take]);
            }
            self.pos += take as u64;
            total += take;
            out = &mut out[take..];
        }
        Ok(total)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::Compression;
    use flate2::write::DeflateEncoder;
    use std::io::{Cursor, Write};
    use std::process::Command;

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
        // Layout: cluster 0 = header, cluster 1 = L1 table, then one L2 table per L1 entry, then data.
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
            img[96..100].copy_from_slice(&4u32.to_be_bytes()); // refcount_order = 4 (16-bit)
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
                    // Align end to cluster_size before appending uncompressed cluster.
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
                    let mut enc = DeflateEncoder::new(Vec::new(), Compression::default());
                    enc.write_all(data).unwrap();
                    let deflated = enc.finish().unwrap();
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
        let cs = 4096usize; // cluster_bits = 12
        let c0 = vec![0xAA; cs];
        let mut c3 = vec![0u8; cs];
        for (i, b) in c3.iter_mut().enumerate() {
            *b = (i as u8).wrapping_mul(37);
        }
        // Non-cluster-aligned virtual size (3 * 4096 + 1536 = 13824 bytes, sector-aligned).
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
        // Read in odd chunk sizes to exercise partial-cluster streaming.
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

        // QCOW2 v2 with raw + compressed clusters.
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

        // Backing file
        check_err(&|b| b[8..16].copy_from_slice(&104u64.to_be_bytes()), "backing file");
        // Encrypted
        check_err(&|b| b[32..36].copy_from_slice(&2u32.to_be_bytes()), "Encrypted");
        // Internal snapshots
        check_err(&|b| b[60..64].copy_from_slice(&1u32.to_be_bytes()), "internal snapshots");
        // Dirty, corrupt, external data file, extended L2, unknown incompat
        check_err(&|b| b[72..80].copy_from_slice(&INCOMPAT_DIRTY.to_be_bytes()), "dirty");
        check_err(&|b| b[72..80].copy_from_slice(&INCOMPAT_CORRUPT.to_be_bytes()), "corrupt");
        check_err(&|b| b[72..80].copy_from_slice(&INCOMPAT_DATA_FILE.to_be_bytes()), "external data file");
        check_err(&|b| b[72..80].copy_from_slice(&INCOMPAT_EXTENDED_L2.to_be_bytes()), "extended L2");
        check_err(&|b| b[72..80].copy_from_slice(&(1u64 << 20).to_be_bytes()), "Malformed");
        // Unsupported compression type (zstd = 1)
        check_err(
            &|b| {
                b[72..80].copy_from_slice(&INCOMPAT_COMPRESSION_TYPE.to_be_bytes());
                b[100..104].copy_from_slice(&105u32.to_be_bytes());
                b[104] = 1;
            },
            "compression type",
        );
        // Compression type flag with deflate (0) is accepted.
        let mut deflate_flag = base.clone();
        deflate_flag[72..80].copy_from_slice(&INCOMPAT_COMPRESSION_TYPE.to_be_bytes());
        deflate_flag[100..104].copy_from_slice(&105u32.to_be_bytes());
        deflate_flag[104] = 0;
        assert!(Decoder::open(Cursor::new(&deflate_flag), deflate_flag.len() as u64).is_ok());

        // Bad magic, bad version, non-sector-aligned size, reserved L1 bits, L2 pointing at header.
        check_err(&|b| b[0] = b'X', "Malformed");
        check_err(&|b| b[4..8].copy_from_slice(&4u32.to_be_bytes()), "Malformed");
        check_err(&|b| b[24..32].copy_from_slice(&1000u64.to_be_bytes()), "Malformed");
        check_err(
            &|b| {
                // Set reserved bit 1 in L1 entry 0.
                let off = 4096;
                let entry = be_u64(b, off) | 2;
                b[off..off + 8].copy_from_slice(&entry.to_be_bytes());
            },
            "Malformed",
        );
        check_err(
            &|b| {
                // Point L2 entry 0 at cluster 0 (the header).
                let l2_off = 2 * 4096;
                let bad_entry = 4096u64 * 100; // past EOF
                b[l2_off..l2_off + 8].copy_from_slice(&bad_entry.to_be_bytes());
            },
            "Malformed",
        );
        // v2 must reject OFLAG_ZERO in L2.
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
        // 512 KiB disk: cluster 0 patterned, cluster 1 zero (sparse), cluster 2 patterned, cluster 3-7 mixed.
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

        // Backed QCOW2 must be refused cleanly.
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

        // QCOW2 with an internal snapshot must be refused cleanly.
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
