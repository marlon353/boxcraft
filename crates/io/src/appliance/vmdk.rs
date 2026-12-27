//! Standalone and differencing sparse VMDK reader backed by `craft-vmdk`.
use super::raw::{MAX_DISK, TOO_LARGE};
use crate::Error;
use boxcraft_model::MachineId;
use std::fs::File;
use std::io::{self, Read};
use std::sync::Arc;

fn map_error(err: craft_vmdk::Error) -> Error {
    match err {
        craft_vmdk::Error::Malformed => Error::Appliance("Expected a standalone sparse VMDK with bounded geometry"),
        craft_vmdk::Error::MalformedChain => Error::Appliance("Malformed or unsupported differencing VMDK disk"),
        craft_vmdk::Error::TooLarge { .. } => TOO_LARGE,
        craft_vmdk::Error::CapacityMismatch { .. } => {
            Error::Appliance("VMDK capacity does not match the OVF descriptor")
        }
        craft_vmdk::Error::UnsafeExtentName => {
            Error::Appliance("Appliance member names must be local filenames, without paths or URLs")
        }
        craft_vmdk::Error::UuidMismatch => Error::Appliance("VMDK UUID does not match the media registry"),
        craft_vmdk::Error::ParentMissing => Error::Appliance("Differencing VMDK disk is missing its parent"),
        craft_vmdk::Error::GeometryMismatch => {
            Error::Appliance("VMDK differencing disk geometry does not match its parent")
        }
        craft_vmdk::Error::ChildNotDifferencing => {
            Error::Appliance("VirtualBox snapshot child disk is not a differencing VMDK")
        }
        craft_vmdk::Error::ParentMismatch => Error::Appliance("VMDK differencing disk does not match its parent"),
        craft_vmdk::Error::BudgetExceeded | craft_vmdk::Error::ChainTooDeep { .. } => {
            Error::Appliance("VirtualBox disk chain metadata exceeds memory budget")
        }
        craft_vmdk::Error::Io(io_err) => Error::File(io_err),
        _ => Error::Appliance("Expected a standalone sparse VMDK with bounded geometry"),
    }
}

pub(crate) struct Decoder(craft_vmdk::Decoder);

impl Decoder {
    pub(crate) fn open(file: File, offset: u64, size: u64, capacity: Option<u64>) -> Result<Self, Error> {
        let options = craft_vmdk::OpenOptions::with_max_virtual_size(MAX_DISK);
        craft_vmdk::Decoder::open_region(file, offset, size, capacity, false, options).map(Self).map_err(map_error)
    }

    pub(crate) fn open_standalone(file: File, size: u64) -> Result<Self, Error> {
        let options = craft_vmdk::OpenOptions::with_max_virtual_size(MAX_DISK);
        craft_vmdk::Decoder::open_region(file, 0, size, None, true, options).map(Self).map_err(map_error)
    }

    pub(crate) fn virtual_size(&self) -> u64 {
        self.0.virtual_size()
    }
}

impl Read for Decoder {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf)
    }
}

/// One parsed monolithic-sparse VMDK layer shared across every checkpoint chain that references it.
pub(crate) struct SharedLayer(Arc<craft_vmdk::SharedLayer>);

impl SharedLayer {
    pub(crate) fn open_chain(
        file: Arc<File>,
        length: u64,
        id: MachineId,
        parent: Option<Arc<Self>>,
        remaining_budget: &mut usize,
    ) -> Result<Arc<Self>, Error> {
        let options = craft_vmdk::OpenOptions::with_max_virtual_size(MAX_DISK);
        let parent_inner = parent.map(|p| Arc::clone(&p.0));
        let layer = craft_vmdk::SharedLayer::open_chain_with_options(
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

pub(crate) struct ChainDecoder(craft_vmdk::ChainDecoder);

impl ChainDecoder {
    pub(crate) fn new(head: Arc<SharedLayer>) -> Self {
        Self(craft_vmdk::ChainDecoder::new(Arc::clone(&head.0)))
    }

    pub(crate) fn virtual_size(&self) -> u64 {
        self.0.virtual_size()
    }
}

impl Read for ChainDecoder {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.0.read(buf)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    const SECTOR: u64 = 512;
    const GT_ENTRIES: usize = 512;
    const GT_BYTES: usize = GT_ENTRIES * 4;
    const GT_SECTORS: u64 = (GT_BYTES as u64) / SECTOR;
    const FLAG_VALID_NEWLINE: u32 = 1 << 0;
    const FLAG_REDUNDANT_GT: u32 = 1 << 1;
    const FLAG_ZEROED_GRAIN: u32 = 1 << 2;
    const NO_PARENT_CID: u32 = 0xffff_ffff;

    mod offsets {
        pub const VERSION: usize = 4;
        pub const FLAGS: usize = 8;
        pub const CAPACITY: usize = 12;
        pub const GRAIN_SIZE: usize = 20;
        pub const DESCRIPTOR_OFFSET: usize = 28;
        pub const DESCRIPTOR_SIZE: usize = 36;
        pub const NUM_GTES_PER_GT: usize = 44;
        pub const RGD_OFFSET: usize = 48;
        pub const GD_OFFSET: usize = 56;
        pub const OVER_HEAD: usize = 64;
        pub const UNCLEAN_SHUTDOWN: usize = 72;
        pub const COMPRESS_ALGORITHM: usize = 77;
    }

    fn stream_fixture(extents: &str, parent: &str, oversized: bool) -> Vec<u8> {
        const GRAIN: usize = 64 * 1024;
        let compressed = craft_gzip::deflate_zlib(&vec![0x5a; GRAIN], craft_gzip::Level::Fast).unwrap();
        let desc = format!(
            "# Disk DescriptorFile\nversion=1\nCID=12345678\n{parent}\ncreateType=\"streamOptimized\"\n{extents}\n"
        );
        let grain_sectors = (12 + compressed.len()).div_ceil(SECTOR as usize);
        let mut data = vec![0; (7 + grain_sectors) * SECTOR as usize];
        let h = &mut data[..SECTOR as usize];
        h[..4].copy_from_slice(b"KDMV");
        h[offsets::VERSION..][..4].copy_from_slice(&3_u32.to_le_bytes());
        h[offsets::FLAGS..][..4].copy_from_slice(&0x30001_u32.to_le_bytes());
        h[offsets::CAPACITY..][..8].copy_from_slice(&256_u64.to_le_bytes());
        h[offsets::GRAIN_SIZE..][..8].copy_from_slice(&(if oversized { 8192_u64 } else { 128 }).to_le_bytes());
        h[offsets::DESCRIPTOR_OFFSET..][..8].copy_from_slice(&1_u64.to_le_bytes());
        h[offsets::DESCRIPTOR_SIZE..][..8].copy_from_slice(&1_u64.to_le_bytes());
        h[offsets::NUM_GTES_PER_GT..][..4].copy_from_slice(&512_u32.to_le_bytes());
        h[offsets::GD_OFFSET..][..8].copy_from_slice(&2_u64.to_le_bytes());
        h[offsets::OVER_HEAD..][..8].copy_from_slice(&7_u64.to_le_bytes());
        h[73..77].copy_from_slice(b"\n \r\n");
        h[offsets::COMPRESS_ALGORITHM..][..2].copy_from_slice(&1_u16.to_le_bytes());
        data[512..][..desc.len()].copy_from_slice(desc.as_bytes());
        data[1024..][..4].copy_from_slice(&3_u32.to_le_bytes());
        data[1536..][..4].copy_from_slice(&7_u32.to_le_bytes());
        data[7 * 512 + 8..][..4].copy_from_slice(&(compressed.len() as u32).to_le_bytes());
        data[7 * 512 + 12..][..compressed.len()].copy_from_slice(&compressed);
        data
    }

    fn open(encoded: &[u8], size: usize, capacity: Option<u64>) -> Result<Decoder, Error> {
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(&[0x42; 512]).unwrap();
        file.write_all(encoded).unwrap();
        file.write_all(&[0x43; 512]).unwrap();
        Decoder::open(file, 512, size as u64, capacity)
    }

    #[test]
    fn staged_reader_decodes_compressed_and_sparse_grains_in_a_bounded_region() {
        let encoded = stream_fixture("RW 256 SPARSE \"Test disk.vmdk\"", "parentCID=ffffffff", false);
        let mut reader = open(&encoded, encoded.len(), Some(128 * 1024)).unwrap();
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes.len(), 128 * 1024);
        assert!(bytes[..64 * 1024].iter().all(|&b| b == 0x5a));
        assert!(bytes[64 * 1024..].iter().all(|&b| b == 0));
        assert!(open(&encoded, encoded.len(), Some(64 * 1024)).is_err());
        let mut truncated = open(&encoded, encoded.len() - 512, None).unwrap();
        assert!(truncated.read_to_end(&mut Vec::new()).is_err());
    }

    #[test]
    fn follows_a_valid_footer_directory_but_rejects_inconsistent_geometry() {
        let mut encoded = stream_fixture("RW 256 SPARSE \"disk.vmdk\"", "parentCID=ffffffff", false);
        let footer = encoded[..512].to_vec();
        let footer_at = encoded.len();
        encoded.extend_from_slice(&footer);
        encoded.extend_from_slice(&[0; 512]);
        encoded[offsets::GD_OFFSET..][..8].copy_from_slice(&u64::MAX.to_le_bytes());
        let mut reader = open(&encoded, encoded.len(), None).unwrap();
        let mut data = [0; 512];
        reader.read_exact(&mut data).unwrap();
        assert_eq!(data, [0x5a; 512]);
        encoded[footer_at + offsets::CAPACITY..][..8].copy_from_slice(&128_u64.to_le_bytes());
        assert!(open(&encoded, encoded.len(), None).is_err());
    }

    #[test]
    fn standalone_reads_monolithic_sparse_but_ovf_requires_stream_layout() {
        let encoded = stream_fixture("RW 256 SPARSE \"disk.vmdk\"", "parentCID=ffffffff", false);
        let mut plain = Vec::from(&encoded[..7 * 512]);
        plain.extend([0x23; 64 * 1024]);
        plain[offsets::VERSION..][..4].copy_from_slice(&1_u32.to_le_bytes());
        plain[offsets::FLAGS..][..4].copy_from_slice(&1_u32.to_le_bytes());
        plain[offsets::COMPRESS_ALGORITHM..][..2].fill(0);
        let start = plain.windows(b"streamOptimized".len()).position(|w| w == b"streamOptimized").unwrap();
        plain[start..start + b"monolithicSparse".len()].copy_from_slice(b"monolithicSparse");
        let end = start + b"monolithicSparse".len();
        let line = b"\"\nRW 256 SPARSE \"disk.vmdk\"\n";
        plain[end..512 * 2].fill(0);
        plain[end..end + line.len()].copy_from_slice(line);
        assert!(open(&plain, plain.len(), None).is_err());
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(&plain).unwrap();
        let mut loader = Decoder::open_standalone(file, plain.len() as u64).unwrap();
        let mut bytes = Vec::new();
        loader.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes.len(), 128 * 1024);
        assert!(bytes[..64 * 1024].iter().all(|&b| b == 0x23));
        assert!(bytes[64 * 1024..].iter().all(|&b| b == 0));
    }

    #[test]
    fn refuses_parents_split_extents_nonlocal_names_and_large_geometry() {
        for (extents, parent, oversized) in [
            ("RW 256 SPARSE \"disk.vmdk\"", "parentCID=aa7766ff", false),
            ("RW 128 SPARSE \"disk.vmdk\"\nRW 128 SPARSE \"extra.vmdk\"", "parentCID=ffffffff", false),
            ("RW 256 SPARSE \"../disk.vmdk\"", "parentCID=ffffffff", false),
            ("RW 256 SPARSE \"disk.vmdk\"", "parentCID=ffffffff", true),
        ] {
            let encoded = stream_fixture(extents, parent, oversized);
            assert!(open(&encoded, encoded.len(), None).is_err(), "{extents}");
        }
    }

    #[derive(Clone, Copy)]
    enum GrainSpec {
        Unallocated,
        Zeroed,
        Data(u8),
    }

    struct VmdkLayerSpec<'a> {
        version: u32,
        flags: u32,
        capacity_sectors: u64,
        grain_sectors: u64,
        cid: u32,
        parent_cid: u32,
        image_uuid: MachineId,
        parent_uuid: Option<MachineId>,
        parent_hint: Option<&'a str>,
        create_type: &'a str,
        grains: &'a [GrainSpec],
    }

    fn monolithic_vmdk(spec: &VmdkLayerSpec<'_>) -> Vec<u8> {
        let num_grains = spec.capacity_sectors.div_ceil(spec.grain_sectors) as usize;
        assert_eq!(spec.grains.len(), num_grains);
        let gd_entries = num_grains.div_ceil(GT_ENTRIES);
        let gd_sectors = (gd_entries * 4).div_ceil(SECTOR as usize) as u64;
        let desc_offset = 1u64;
        let desc_sectors = 2u64;
        let gd_offset = desc_offset + desc_sectors;
        let mut next_sector = gd_offset + gd_sectors;

        let mut gt_sectors = vec![0u32; gd_entries];
        for (gt_idx, slot) in gt_sectors.iter_mut().enumerate() {
            let start = gt_idx * GT_ENTRIES;
            let end = (start + GT_ENTRIES).min(num_grains);
            if spec.grains[start..end].iter().any(|g| !matches!(g, GrainSpec::Unallocated)) {
                *slot = next_sector as u32;
                next_sector += GT_SECTORS;
            }
        }
        let over_head = next_sector;

        let mut desc = format!(
            "# Disk DescriptorFile\nversion=1\nCID={:08x}\nparentCID={:08x}\ncreateType=\"{}\"\n",
            spec.cid, spec.parent_cid, spec.create_type
        );
        if let Some(hint) = spec.parent_hint {
            desc.push_str(&format!("parentFileNameHint=\"{hint}\"\n"));
        }
        desc.push_str(&format!("RW {} SPARSE \"disk.vmdk\"\n", spec.capacity_sectors));
        desc.push_str(&format!("ddb.uuid.image = \"{}\"\n", spec.image_uuid));
        if let Some(p) = spec.parent_uuid {
            desc.push_str(&format!("ddb.uuid.parent = \"{p}\"\n"));
        }

        let mut data = vec![0u8; (over_head * SECTOR) as usize];
        let h = &mut data[..SECTOR as usize];
        h[..4].copy_from_slice(b"KDMV");
        h[offsets::VERSION..][..4].copy_from_slice(&spec.version.to_le_bytes());
        h[offsets::FLAGS..][..4].copy_from_slice(&spec.flags.to_le_bytes());
        h[offsets::CAPACITY..][..8].copy_from_slice(&spec.capacity_sectors.to_le_bytes());
        h[offsets::GRAIN_SIZE..][..8].copy_from_slice(&spec.grain_sectors.to_le_bytes());
        h[offsets::DESCRIPTOR_OFFSET..][..8].copy_from_slice(&desc_offset.to_le_bytes());
        h[offsets::DESCRIPTOR_SIZE..][..8].copy_from_slice(&desc_sectors.to_le_bytes());
        h[offsets::NUM_GTES_PER_GT..][..4].copy_from_slice(&(GT_ENTRIES as u32).to_le_bytes());
        h[offsets::GD_OFFSET..][..8].copy_from_slice(&gd_offset.to_le_bytes());
        h[offsets::OVER_HEAD..][..8].copy_from_slice(&over_head.to_le_bytes());
        h[73..77].copy_from_slice(b"\n \r\n");

        assert!(desc.len() <= (desc_sectors * SECTOR) as usize);
        data[(desc_offset * SECTOR) as usize..][..desc.len()].copy_from_slice(desc.as_bytes());
        for (i, &gt_sector) in gt_sectors.iter().enumerate() {
            data[(gd_offset * SECTOR) as usize + i * 4..][..4].copy_from_slice(&gt_sector.to_le_bytes());
        }

        let grain_bytes = (spec.grain_sectors * SECTOR) as usize;
        for (gt_idx, &gt_sector) in gt_sectors.iter().enumerate() {
            if gt_sector == 0 {
                continue;
            }
            let gt_byte_off = (u64::from(gt_sector) * SECTOR) as usize;
            let start = gt_idx * GT_ENTRIES;
            let end = (start + GT_ENTRIES).min(num_grains);
            for (local, g) in spec.grains[start..end].iter().enumerate() {
                let gte: u32 = match *g {
                    GrainSpec::Unallocated => 0,
                    GrainSpec::Zeroed => 1,
                    GrainSpec::Data(fill) => {
                        let sector = (data.len() as u64 / SECTOR) as u32;
                        data.extend(std::iter::repeat_n(fill, grain_bytes));
                        sector
                    }
                };
                data[gt_byte_off + local * 4..][..4].copy_from_slice(&gte.to_le_bytes());
            }
        }
        data
    }

    fn open_mem_layer(
        bytes: &[u8],
        id: MachineId,
        parent: Option<Arc<SharedLayer>>,
        budget: &mut usize,
    ) -> Result<Arc<SharedLayer>, Error> {
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(bytes).unwrap();
        SharedLayer::open_chain(Arc::new(file), bytes.len() as u64, id, parent, budget)
    }

    #[test]
    fn shared_chain_merges_parent_child_and_zeroed_grains_across_grain_sizes() {
        let root_id: MachineId = "10000000-0000-0000-0000-000000000501".parse().unwrap();
        let child_id: MachineId = "10000000-0000-0000-0000-000000000502".parse().unwrap();
        let leaf_id: MachineId = "10000000-0000-0000-0000-000000000503".parse().unwrap();

        let root_bytes = monolithic_vmdk(&VmdkLayerSpec {
            version: 1,
            flags: FLAG_VALID_NEWLINE,
            capacity_sectors: 32,
            grain_sectors: 8,
            cid: 0x1111_1111,
            parent_cid: NO_PARENT_CID,
            image_uuid: root_id,
            parent_uuid: Some(MachineId::nil()),
            parent_hint: None,
            create_type: "monolithicSparse",
            grains: &[GrainSpec::Data(0x11), GrainSpec::Unallocated, GrainSpec::Data(0x33), GrainSpec::Data(0x44)],
        });
        let child_bytes = monolithic_vmdk(&VmdkLayerSpec {
            version: 1,
            flags: FLAG_VALID_NEWLINE,
            capacity_sectors: 32,
            grain_sectors: 16,
            cid: 0x2222_2222,
            parent_cid: 0x1111_1111,
            image_uuid: child_id,
            parent_uuid: Some(root_id),
            parent_hint: Some("../outside-must-never-be-opened.vmdk"),
            create_type: "monolithicSparse",
            grains: &[GrainSpec::Unallocated, GrainSpec::Data(0xaa)],
        });
        let leaf_bytes = monolithic_vmdk(&VmdkLayerSpec {
            version: 2,
            flags: FLAG_VALID_NEWLINE | FLAG_ZEROED_GRAIN,
            capacity_sectors: 32,
            grain_sectors: 8,
            cid: 0x3333_3333,
            parent_cid: 0x2222_2222,
            image_uuid: leaf_id,
            parent_uuid: Some(child_id),
            parent_hint: Some("/etc/passwd"),
            create_type: "monolithicSparse",
            grains: &[GrainSpec::Zeroed, GrainSpec::Data(0x22), GrainSpec::Unallocated, GrainSpec::Zeroed],
        });

        let mut budget = 64 * 1024 * 1024;
        let root = open_mem_layer(&root_bytes, root_id, None, &mut budget).unwrap();
        let child = open_mem_layer(&child_bytes, child_id, Some(Arc::clone(&root)), &mut budget).unwrap();
        let leaf = open_mem_layer(&leaf_bytes, leaf_id, Some(Arc::clone(&child)), &mut budget).unwrap();

        let read_all = |layer: Arc<SharedLayer>| {
            let mut dec = ChainDecoder::new(layer);
            assert_eq!(dec.virtual_size(), 32 * SECTOR);
            let mut out = Vec::new();
            let mut chunk = [0u8; 777];
            loop {
                let n = dec.read(&mut chunk).unwrap();
                if n == 0 {
                    break;
                }
                out.extend_from_slice(&chunk[..n]);
            }
            out
        };

        let r = read_all(root);
        let c = read_all(child);
        let l = read_all(leaf);
        let blk = |fill| vec![fill; (8 * SECTOR) as usize];
        assert_eq!(r, [blk(0x11), blk(0x00), blk(0x33), blk(0x44)].concat());
        assert_eq!(c, [blk(0x11), blk(0x00), blk(0xaa), blk(0xaa)].concat());
        assert_eq!(l, [blk(0x00), blk(0x22), blk(0xaa), blk(0x00)].concat());
    }

    #[test]
    fn shared_chain_rejects_mismatched_uuids_cids_geometry_flags_overlaps_and_budget() {
        let root_id: MachineId = "10000000-0000-0000-0000-000000000601".parse().unwrap();
        let child_id: MachineId = "10000000-0000-0000-0000-000000000602".parse().unwrap();
        let other_id: MachineId = "10000000-0000-0000-0000-000000000603".parse().unwrap();

        let valid_root = monolithic_vmdk(&VmdkLayerSpec {
            version: 1,
            flags: FLAG_VALID_NEWLINE,
            capacity_sectors: 16,
            grain_sectors: 8,
            cid: 0x1234_5678,
            parent_cid: NO_PARENT_CID,
            image_uuid: root_id,
            parent_uuid: None,
            parent_hint: None,
            create_type: "monolithicSparse",
            grains: &[GrainSpec::Data(0x55), GrainSpec::Unallocated],
        });
        let mut budget = 64 * 1024;
        let root = open_mem_layer(&valid_root, root_id, None, &mut budget).unwrap();

        assert!(open_mem_layer(&valid_root, other_id, None, &mut budget).is_err());

        let hinted_root = monolithic_vmdk(&VmdkLayerSpec {
            version: 1,
            flags: FLAG_VALID_NEWLINE,
            capacity_sectors: 16,
            grain_sectors: 8,
            cid: 0x1234_5678,
            parent_cid: NO_PARENT_CID,
            image_uuid: root_id,
            parent_uuid: None,
            parent_hint: Some("base.vmdk"),
            create_type: "monolithicSparse",
            grains: &[GrainSpec::Unallocated, GrainSpec::Unallocated],
        });
        assert!(open_mem_layer(&hinted_root, root_id, None, &mut budget).is_err());

        for bad_child in [
            monolithic_vmdk(&VmdkLayerSpec {
                version: 1,
                flags: FLAG_VALID_NEWLINE,
                capacity_sectors: 16,
                grain_sectors: 8,
                cid: 0x2222_2222,
                parent_cid: 0x9999_9999,
                image_uuid: child_id,
                parent_uuid: Some(root_id),
                parent_hint: None,
                create_type: "monolithicSparse",
                grains: &[GrainSpec::Unallocated, GrainSpec::Unallocated],
            }),
            monolithic_vmdk(&VmdkLayerSpec {
                version: 1,
                flags: FLAG_VALID_NEWLINE,
                capacity_sectors: 16,
                grain_sectors: 8,
                cid: 0x2222_2222,
                parent_cid: 0x1234_5678,
                image_uuid: child_id,
                parent_uuid: Some(other_id),
                parent_hint: None,
                create_type: "monolithicSparse",
                grains: &[GrainSpec::Unallocated, GrainSpec::Unallocated],
            }),
            monolithic_vmdk(&VmdkLayerSpec {
                version: 1,
                flags: FLAG_VALID_NEWLINE,
                capacity_sectors: 16,
                grain_sectors: 8,
                cid: 0x2222_2222,
                parent_cid: NO_PARENT_CID,
                image_uuid: child_id,
                parent_uuid: Some(root_id),
                parent_hint: None,
                create_type: "monolithicSparse",
                grains: &[GrainSpec::Unallocated, GrainSpec::Unallocated],
            }),
            monolithic_vmdk(&VmdkLayerSpec {
                version: 1,
                flags: FLAG_VALID_NEWLINE,
                capacity_sectors: 24,
                grain_sectors: 8,
                cid: 0x2222_2222,
                parent_cid: 0x1234_5678,
                image_uuid: child_id,
                parent_uuid: Some(root_id),
                parent_hint: None,
                create_type: "monolithicSparse",
                grains: &[GrainSpec::Unallocated, GrainSpec::Unallocated, GrainSpec::Unallocated],
            }),
            monolithic_vmdk(&VmdkLayerSpec {
                version: 1,
                flags: FLAG_VALID_NEWLINE,
                capacity_sectors: 16,
                grain_sectors: 8,
                cid: 0x2222_2222,
                parent_cid: 0x1234_5678,
                image_uuid: child_id,
                parent_uuid: Some(root_id),
                parent_hint: None,
                create_type: "streamOptimized",
                grains: &[GrainSpec::Unallocated, GrainSpec::Unallocated],
            }),
            monolithic_vmdk(&VmdkLayerSpec {
                version: 1,
                flags: FLAG_VALID_NEWLINE,
                capacity_sectors: 16,
                grain_sectors: 8,
                cid: 0x2222_2222,
                parent_cid: 0x1234_5678,
                image_uuid: child_id,
                parent_uuid: Some(root_id),
                parent_hint: None,
                create_type: "monolithicSparse",
                grains: &[GrainSpec::Zeroed, GrainSpec::Unallocated],
            }),
        ] {
            assert!(open_mem_layer(&bad_child, child_id, Some(Arc::clone(&root)), &mut budget).is_err());
        }

        let mut unclean = valid_root.clone();
        unclean[offsets::UNCLEAN_SHUTDOWN] = 1;
        assert!(open_mem_layer(&unclean, root_id, None, &mut budget).is_err());

        let mut bad_flags = valid_root.clone();
        bad_flags[offsets::FLAGS..][..4].copy_from_slice(&0x10001_u32.to_le_bytes());
        assert!(open_mem_layer(&bad_flags, root_id, None, &mut budget).is_err());

        let mut aliased = valid_root.clone();
        let gt_sector = u32::from_le_bytes(aliased[3 * 512..3 * 512 + 4].try_into().unwrap()) as usize;
        let first_gte = u32::from_le_bytes(aliased[gt_sector * 512..gt_sector * 512 + 4].try_into().unwrap());
        aliased[gt_sector * 512 + 4..gt_sector * 512 + 8].copy_from_slice(&first_gte.to_le_bytes());
        assert!(open_mem_layer(&aliased, root_id, None, &mut budget).is_err());

        let mut trailing = valid_root.clone();
        trailing[gt_sector * 512 + 8..gt_sector * 512 + 12].copy_from_slice(&first_gte.to_le_bytes());
        assert!(open_mem_layer(&trailing, root_id, None, &mut budget).is_err());

        let mut zero_budget = 0usize;
        assert!(open_mem_layer(&valid_root, root_id, None, &mut zero_budget).is_err());
    }

    #[test]
    fn shared_chain_validates_redundant_grain_directory_metadata_and_reads_primary() {
        let root_id: MachineId = "10000000-0000-0000-0000-000000000651".parse().unwrap();
        let base = monolithic_vmdk(&VmdkLayerSpec {
            version: 1,
            flags: FLAG_VALID_NEWLINE | FLAG_REDUNDANT_GT,
            capacity_sectors: 16,
            grain_sectors: 8,
            cid: 0x1234_5678,
            parent_cid: NO_PARENT_CID,
            image_uuid: root_id,
            parent_uuid: None,
            parent_hint: None,
            create_type: "monolithicSparse",
            grains: &[GrainSpec::Data(0x7a), GrainSpec::Unallocated],
        });
        let rgd_sector = (base.len() as u64) / SECTOR;
        let rgt_sector = rgd_sector + 1;
        let mut with_rgd = base;
        with_rgd[offsets::RGD_OFFSET..][..8].copy_from_slice(&rgd_sector.to_le_bytes());
        let mut rgd_block = vec![0u8; SECTOR as usize];
        rgd_block[..4].copy_from_slice(&(rgt_sector as u32).to_le_bytes());
        with_rgd.extend_from_slice(&rgd_block);
        with_rgd.extend(std::iter::repeat_n(0u8, GT_BYTES));

        let mut budget = 64 * 1024;
        let layer = open_mem_layer(&with_rgd, root_id, None, &mut budget).unwrap();
        let mut dec = ChainDecoder::new(layer);
        let mut out = Vec::new();
        dec.read_to_end(&mut out).unwrap();
        let expected = [vec![0x7a; (8 * SECTOR) as usize], vec![0x00; (8 * SECTOR) as usize]].concat();
        assert_eq!(out, expected);

        let mut overlaps_rgd = with_rgd.clone();
        let primary_gt = u32::from_le_bytes(overlaps_rgd[3 * 512..3 * 512 + 4].try_into().unwrap()) as usize;
        overlaps_rgd.extend(std::iter::repeat_n(0u8, (8 * SECTOR) as usize));
        overlaps_rgd[primary_gt * 512 + 4..primary_gt * 512 + 8].copy_from_slice(&(rgd_sector as u32).to_le_bytes());
        assert!(open_mem_layer(&overlaps_rgd, root_id, None, &mut budget).is_err());

        let mut oob_rgd = with_rgd.clone();
        oob_rgd[offsets::RGD_OFFSET..][..8].copy_from_slice(&999_999_u64.to_le_bytes());
        assert!(open_mem_layer(&oob_rgd, root_id, None, &mut budget).is_err());

        let mut aliased_rgd = with_rgd;
        let gd_offset = u64::from_le_bytes(aliased_rgd[offsets::GD_OFFSET..][..8].try_into().unwrap());
        aliased_rgd[offsets::RGD_OFFSET..][..8].copy_from_slice(&gd_offset.to_le_bytes());
        assert!(open_mem_layer(&aliased_rgd, root_id, None, &mut budget).is_err());
    }

    proptest::proptest! {
        #[test]
        fn differencing_chain_matches_sector_overlay_across_grain_sizes(
            root_gs_pow in 3u32..=5,
            child_gs_pow in 3u32..=5,
            root_pattern in proptest::collection::vec(0u8..=4, 8),
            child_pattern in proptest::collection::vec(0u8..=5, 8),
        ) {
            let root_gs = 1u64 << root_gs_pow;
            let child_gs = 1u64 << child_gs_pow;
            let capacity_sectors = 64u64;
            let to_specs = |pat: &[u8], count: usize, allow_zero: bool| -> Vec<GrainSpec> {
                (0..count).map(|i| {
                    let v = pat[i % pat.len()];
                    match v {
                        0 => GrainSpec::Unallocated,
                        1 if allow_zero => GrainSpec::Zeroed,
                        other => GrainSpec::Data(other.wrapping_mul(37).max(1)),
                    }
                }).collect()
            };
            let root_grains = to_specs(&root_pattern, (capacity_sectors / root_gs) as usize, false);
            let child_grains = to_specs(&child_pattern, (capacity_sectors / child_gs) as usize, true);

            let root_id: MachineId = "10000000-0000-0000-0000-000000000701".parse().unwrap();
            let child_id: MachineId = "10000000-0000-0000-0000-000000000702".parse().unwrap();
            let root_bytes = monolithic_vmdk(&VmdkLayerSpec {
                version: 1,
                flags: FLAG_VALID_NEWLINE,
                capacity_sectors,
                grain_sectors: root_gs,
                cid: 0x0a0b_0c0d,
                parent_cid: NO_PARENT_CID,
                image_uuid: root_id,
                parent_uuid: None,
                parent_hint: None,
                create_type: "monolithicSparse",
                grains: &root_grains,
            });
            let child_bytes = monolithic_vmdk(&VmdkLayerSpec {
                version: 2,
                flags: FLAG_VALID_NEWLINE | FLAG_ZEROED_GRAIN,
                capacity_sectors,
                grain_sectors: child_gs,
                cid: 0x0e0f_1011,
                parent_cid: 0x0a0b_0c0d,
                image_uuid: child_id,
                parent_uuid: Some(root_id),
                parent_hint: Some("base.vmdk"),
                create_type: "monolithicSparse",
                grains: &child_grains,
            });

            let mut expected = vec![0u8; (capacity_sectors * SECTOR) as usize];
            for (i, spec) in root_grains.iter().enumerate() {
                if let GrainSpec::Data(fill) = *spec {
                    let start = i * (root_gs * SECTOR) as usize;
                    expected[start..start + (root_gs * SECTOR) as usize].fill(fill);
                }
            }
            for (i, spec) in child_grains.iter().enumerate() {
                let start = i * (child_gs * SECTOR) as usize;
                let end = start + (child_gs * SECTOR) as usize;
                match *spec {
                    GrainSpec::Unallocated => {}
                    GrainSpec::Zeroed => expected[start..end].fill(0),
                    GrainSpec::Data(fill) => expected[start..end].fill(fill),
                }
            }

            let mut budget = 64 * 1024 * 1024;
            let root = open_mem_layer(&root_bytes, root_id, None, &mut budget).unwrap();
            let child = open_mem_layer(&child_bytes, child_id, Some(root), &mut budget).unwrap();
            let mut dec = ChainDecoder::new(child);
            let mut actual = Vec::new();
            dec.read_to_end(&mut actual).unwrap();
            proptest::prop_assert_eq!(actual, expected);
        }
    }

    #[test]
    fn oversized_vmdk_names_the_128_gib_limit_while_corrupt_headers_stay_malformed() {
        let mut img = vec![0u8; (4 * SECTOR) as usize];
        img[0..4].copy_from_slice(b"KDMV");
        img[4..8].copy_from_slice(&1u32.to_le_bytes());
        img[8..12].copy_from_slice(&1u32.to_le_bytes());
        let over_sectors = (MAX_DISK + (1u64 << 30)) / SECTOR;
        img[12..20].copy_from_slice(&over_sectors.to_le_bytes());
        img[20..28].copy_from_slice(&128u64.to_le_bytes());
        img[28..36].copy_from_slice(&1u64.to_le_bytes());
        img[36..44].copy_from_slice(&1u64.to_le_bytes());
        img[44..48].copy_from_slice(&512u32.to_le_bytes());
        img[73] = b'\n';
        img[74] = b' ';
        img[75] = b'\r';
        img[76] = b'\n';
        let mut f1 = tempfile::tempfile().unwrap();
        f1.write_all(&img).unwrap();
        let err = Decoder::open_standalone(f1, img.len() as u64).err().unwrap().to_string();
        assert!(err.contains("128 GiB"), "{err}");

        img[12..20].copy_from_slice(&0u64.to_le_bytes());
        let mut f2 = tempfile::tempfile().unwrap();
        f2.write_all(&img).unwrap();
        let err = Decoder::open_standalone(f2, img.len() as u64).err().unwrap().to_string();
        assert!(err.contains("bounded geometry"), "{err}");
    }
}
