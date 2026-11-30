//! The salvage adapter, against rust-fs-core's conformance set and against
//! the virtual disk it rebuilds from damaged images.
//!
//! The images are built here at literal offsets, as `src/format.rs` asks of
//! fixtures: they are the second opinion on the layout the crate parses.

use std::sync::Arc;

use fs_core::layers::conformance::salvage::{run, Damaged, Driver, Evidence};
use fs_core::layers::{DamageKind, Extent, SalvageError};
use fs_core::{BlockDevice, BlockRead};
use img_vhd::salvage::VhdSalvage;
use img_vhd::VhdReader;

// The layout of the healthy image:
//
//   0      footer mirror
//   512    dynamic header
//   1536   BAT, 4 entries
//   2048   block 0: 512-byte bitmap, 4096 bytes of data (sector 4)
//   6656   block 2: 512-byte bitmap, 4096 bytes of data (sector 13)
//   11264  footer
const BLOCK: usize = 4096;
const VIRTUAL: usize = 4 * BLOCK;
const BAT: usize = 1536;
const BLOCK_0: usize = 2048;
const BLOCK_2: usize = 6656;
const TAIL: usize = 11264;
const SIZE: usize = TAIL + 512;

/// One's complement of the byte sum, over bytes whose checksum field is zero.
fn seal(bytes: &mut [u8], at: usize) {
    bytes[at..at + 4].fill(0);
    let sum = bytes
        .iter()
        .fold(0u32, |sum, &b| sum.wrapping_add(u32::from(b)));
    bytes[at..at + 4].copy_from_slice(&(!sum).to_be_bytes());
}

fn footer(disk_type: u32, data_offset: u64, size: u64) -> [u8; 512] {
    let mut f = [0u8; 512];
    f[0..8].copy_from_slice(b"conectix");
    f[8..12].copy_from_slice(&2u32.to_be_bytes());
    f[12..16].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    f[16..24].copy_from_slice(&data_offset.to_be_bytes());
    f[40..48].copy_from_slice(&size.to_be_bytes());
    f[48..56].copy_from_slice(&size.to_be_bytes());
    f[60..64].copy_from_slice(&disk_type.to_be_bytes());
    f[68..84].copy_from_slice(&[0xAB; 16]);
    seal(&mut f, 64);
    f
}

fn set_entry(image: &mut [u8], index: usize, sector: u32) {
    image[BAT + index * 4..BAT + index * 4 + 4].copy_from_slice(&sector.to_be_bytes());
}

/// The byte block `block` holds at `at`. Never zero, so data and a hole
/// cannot be confused.
fn pattern(block: usize, at: usize) -> u8 {
    ((block * 31 + at / 512 * 7 + at) % 251) as u8 + 1
}

fn healthy() -> Vec<u8> {
    let mut image = vec![0u8; SIZE];
    let f = footer(3, 512, VIRTUAL as u64);
    image[..512].copy_from_slice(&f);
    image[TAIL..].copy_from_slice(&f);

    let mut header = [0u8; 1024];
    header[0..8].copy_from_slice(b"cxsparse");
    header[8..16].copy_from_slice(&u64::MAX.to_be_bytes());
    header[16..24].copy_from_slice(&(BAT as u64).to_be_bytes());
    header[24..28].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    header[28..32].copy_from_slice(&4u32.to_be_bytes());
    header[32..36].copy_from_slice(&(BLOCK as u32).to_be_bytes());
    seal(&mut header, 36);
    image[512..1536].copy_from_slice(&header);

    image[BAT..BLOCK_0].fill(0xFF);
    set_entry(&mut image, 0, 4);
    set_entry(&mut image, 2, 13);

    // Block 0 holds all eight sectors; block 2 holds sectors 0 and 2.
    image[BLOCK_0] = 0xFF;
    image[BLOCK_2] = 0b1010_0000;
    for at in 0..BLOCK {
        image[BLOCK_0 + 512 + at] = pattern(0, at);
        image[BLOCK_2 + 512 + at] = pattern(2, at);
    }
    image
}

/// What the healthy image's virtual disk holds.
fn guest() -> Vec<u8> {
    let mut disk = vec![0u8; VIRTUAL];
    for at in 0..BLOCK {
        disk[at] = pattern(0, at);
        if matches!(at / 512, 0 | 2) {
            disk[2 * BLOCK + at] = pattern(2, at);
        }
    }
    disk
}

/// A whole image in memory.
// image-in-memory: until rust-fs-core 0.5.2 ships SourceDriver, the next layer.
struct Memory(Vec<u8>);

impl BlockRead for Memory {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> fs_core::Result<()> {
        let start = offset as usize;
        let bytes = start
            .checked_add(buf.len())
            .and_then(|end| self.0.get(start..end));
        let Some(bytes) = bytes else {
            return Err(fs_core::Error::OutOfBounds {
                offset,
                len: buf.len() as u64,
                size: self.0.len() as u64,
            });
        };
        buf.copy_from_slice(bytes);
        Ok(())
    }

    fn size_bytes(&self) -> u64 {
        self.0.len() as u64
    }
}

impl BlockDevice for Memory {
    fn write_at(&self, _: u64, _: &[u8]) -> fs_core::Result<()> {
        Err(fs_core::Error::ReadOnly)
    }

    fn flush(&self) -> fs_core::Result<()> {
        Ok(())
    }

    fn is_writable(&self) -> bool {
        false
    }
}

struct Vhd;

impl Driver for Vhd {
    type Adapter = VhdSalvage;
    type StrictError = String;

    fn salvage(&self, source: &dyn BlockRead) -> VhdSalvage {
        VhdSalvage::new(source)
    }

    fn strict(&self, source: &dyn BlockRead) -> Result<(), String> {
        // image-in-memory: until rust-fs-core 0.5.2 ships SourceDriver, the next layer.
        let mut image = vec![0u8; source.size_bytes() as usize];
        source.read_at(0, &mut image).map_err(|e| e.to_string())?;
        let reader =
            VhdReader::open_on_device(Arc::new(Memory(image))).map_err(|e| e.to_string())?;
        // image-in-memory: until rust-fs-core 0.5.2 ships SourceDriver, the next layer.
        let mut disk = vec![0u8; reader.virtual_size() as usize];
        reader.read_at(0, &mut disk).map_err(|e| e.to_string())
    }

    fn healthy(&self) -> Vec<u8> {
        healthy()
    }

    fn damaged(&self) -> Vec<Damaged> {
        let mut checksum = healthy();
        checksum[512 + 60] ^= 1; // a reserved byte of the dynamic header

        let mut past = healthy();
        set_entry(&mut past, 1, 1000);

        let mut overlap = healthy();
        set_entry(&mut overlap, 1, 4);

        let mut footers = healthy();
        footers[0] ^= 1;
        footers[TAIL] ^= 1;

        vec![
            Damaged::new(
                "header checksum",
                checksum,
                Evidence::Damage(DamageKind::Checksum),
            ),
            Damaged::new("block past the end", past, Evidence::BrokenWalk),
            Damaged::new(
                "overlapping blocks",
                overlap,
                Evidence::Damage(DamageKind::Mismatch),
            ),
            Damaged::new(
                "both footers lost",
                footers,
                Evidence::Damage(DamageKind::Signature),
            ),
            Damaged::new(
                "unreadable table",
                healthy(),
                Evidence::Damage(DamageKind::Unreadable),
            )
            .unreadable(Extent::new(BAT as u64, 512)),
        ]
    }
}

#[test]
fn the_salvage_adapter_conforms() {
    run(&Vhd).assert_conforms();
}

/// The rebuilt virtual disk of `image`, with its unknown ranges, after
/// checking that every other byte is the healthy disk's.
fn rebuilt(image: Vec<u8>) -> Vec<Extent> {
    let source = Memory(image);
    let disk = VhdSalvage::new(&source)
        .virtual_disk(&source)
        .expect("a layout survives");
    assert_eq!(disk.size_bytes(), VIRTUAL as u64);
    let unknown = disk.unknown().to_vec();
    let expected = guest();
    for (sector, expected) in expected.chunks(512).enumerate() {
        let offset = sector as u64 * 512;
        let lost = unknown
            .iter()
            .any(|u| offset >= u.offset && offset < u.offset + u.length);
        let mut bytes = [0u8; 512];
        let read = disk.read_at(offset, &mut bytes);
        if lost {
            assert!(read.is_err(), "unknown sector {sector} was read");
        } else {
            read.expect("a known sector reads");
            assert_eq!(&bytes[..], expected, "sector {sector}");
        }
    }
    unknown
}

#[test]
fn a_healthy_image_rebuilds_whole() {
    assert_eq!(rebuilt(healthy()), []);
}

#[test]
fn either_footer_alone_is_enough() {
    for lost in [0, TAIL] {
        let mut image = healthy();
        image[lost..lost + 512].fill(0);
        assert_eq!(rebuilt(image), [], "footer at {lost} lost");
    }
}

#[test]
fn the_dynamic_header_alone_rebuilds_the_map() {
    let mut image = healthy();
    image[..512].fill(0);
    image[TAIL..].fill(0);
    assert_eq!(rebuilt(image), []);
}

#[test]
fn a_header_with_a_bad_checksum_is_still_used() {
    let mut image = healthy();
    image[512 + 60] ^= 1;
    assert_eq!(rebuilt(image), []);
}

#[test]
fn a_block_outside_the_image_is_unknown_and_the_rest_survives() {
    let mut image = healthy();
    set_entry(&mut image, 1, 1000);
    assert_eq!(rebuilt(image), [Extent::new(BLOCK as u64, BLOCK as u64)]);
}

#[test]
fn overlapping_blocks_are_both_unknown() {
    let mut image = healthy();
    set_entry(&mut image, 1, 4);
    assert_eq!(rebuilt(image), [Extent::new(0, 2 * BLOCK as u64)]);
}

#[test]
fn a_truncated_image_keeps_the_sectors_it_still_holds() {
    // Cut after the first two sectors of block 2's data. Block 2's third
    // sector, which its bitmap marks present, is gone.
    let mut image = healthy();
    image.truncate(BLOCK_2 + 512 + 1024);
    assert_eq!(
        rebuilt(image),
        [Extent::new(2 * BLOCK as u64 + 512, BLOCK as u64 - 512)]
    );
}

#[test]
fn a_fixed_image_cut_short_is_unknown_past_the_cut() {
    let mut image: Vec<u8> = (0..1024).map(|at| pattern(0, at)).collect();
    image.extend_from_slice(&footer(2, u64::MAX, 2048));
    let source = Memory(image);
    let disk = VhdSalvage::new(&source).virtual_disk(&source).unwrap();
    assert_eq!(disk.unknown(), [Extent::new(1024, 1024)]);
    let mut bytes = [0u8; 1024];
    disk.read_at(0, &mut bytes).unwrap();
    assert_eq!(bytes[..], source.0[..1024]);
    assert!(disk.read_at(1024, &mut bytes).is_err());
}

#[test]
fn a_source_with_no_layout_refuses_to_rebuild() {
    let source = Memory(vec![0u8; 4096]);
    assert!(matches!(
        VhdSalvage::new(&source).virtual_disk(&source),
        Err(SalvageError::NoGeometry)
    ));
}
