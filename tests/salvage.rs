//! The salvage adapter, against rust-fs-core's conformance set and against
//! the virtual disk it rebuilds from damaged images.
//!
//! The images are built here at literal offsets, as `src/format.rs` asks of
//! fixtures: they are the second opinion on the layout the crate parses.

use std::sync::Arc;

use fs_core::layers::conformance::salvage::{
    run_sources, DamagedSource, Evidence, Overlay, SourceDriver,
};
use fs_core::layers::{DamageKind, Extent, SalvageError};
use fs_core::test_support::FileVolume;
use fs_core::{BlockRead, ReadOnlyDevice};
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

/// BAT entry `index` as the bytes to write at its offset.
fn entry(index: usize, sector: u32) -> (u64, [u8; 4]) {
    ((BAT + index * 4) as u64, sector.to_be_bytes())
}

fn set_entry(image: &FileVolume, index: usize, sector: u32) {
    let (at, bytes) = entry(index, sector);
    image.write(at, &bytes);
}

/// The byte block `block` holds at `at`. Never zero, so data and a hole
/// cannot be confused.
fn pattern(block: usize, at: usize) -> u8 {
    ((block * 31 + at / 512 * 7 + at) % 251) as u8 + 1
}

/// The healthy image, in a file, written a structure at a time.
fn healthy() -> FileVolume {
    let image = FileVolume::new("vhd-salvage", SIZE as u64);
    let f = footer(3, 512, VIRTUAL as u64);
    image.write(0, &f);
    image.write(TAIL as u64, &f);

    let mut header = [0u8; 1024];
    header[0..8].copy_from_slice(b"cxsparse");
    header[8..16].copy_from_slice(&u64::MAX.to_be_bytes());
    header[16..24].copy_from_slice(&(BAT as u64).to_be_bytes());
    header[24..28].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    header[28..32].copy_from_slice(&4u32.to_be_bytes());
    header[32..36].copy_from_slice(&(BLOCK as u32).to_be_bytes());
    seal(&mut header, 36);
    image.write(512, &header);

    image.write(BAT as u64, &[0xFF; BLOCK_0 - BAT]);
    set_entry(&image, 0, 4);
    set_entry(&image, 2, 13);

    // Block 0 holds all eight sectors; block 2 holds sectors 0 and 2.
    for (index, at, bitmap) in [(0, BLOCK_0, 0xFF), (2, BLOCK_2, 0b1010_0000)] {
        let mut block = [0u8; 512 + BLOCK];
        block[0] = bitmap;
        for (i, b) in block[512..].iter_mut().enumerate() {
            *b = pattern(index, i);
        }
        image.write(at as u64, &block);
    }
    image
}

/// The healthy image's byte at `at`, flipped: damage to plant.
fn flipped(image: &FileVolume, at: usize) -> [u8; 1] {
    [image.read(at as u64, 1)[0] ^ 1]
}

/// What the healthy image's virtual disk holds at `at`.
fn guest(at: usize) -> u8 {
    match at / BLOCK {
        0 => pattern(0, at),
        2 if matches!(at % BLOCK / 512, 0 | 2) => pattern(2, at % BLOCK),
        _ => 0,
    }
}

/// The healthy image, for the conformance set to read and damage.
struct Vhd {
    healthy: FileVolume,
}

impl SourceDriver for Vhd {
    type Adapter = VhdSalvage;
    type StrictError = String;

    fn salvage(&self, source: &dyn BlockRead) -> VhdSalvage {
        VhdSalvage::new(source)
    }

    /// The strict reader, over the source itself, reading the whole virtual
    /// disk a block at a time.
    fn strict(&self, source: Arc<dyn BlockRead>) -> Result<(), String> {
        let reader = VhdReader::open_on_device(Arc::new(ReadOnlyDevice::new(source)))
            .map_err(|e| e.to_string())?;
        let mut block = vec![0u8; BLOCK];
        let mut at = 0;
        while at < reader.virtual_size() {
            let want = BLOCK.min((reader.virtual_size() - at) as usize);
            reader
                .read_at(at, &mut block[..want])
                .map_err(|e| e.to_string())?;
            at += want as u64;
        }
        Ok(())
    }

    fn healthy(&self) -> Arc<dyn BlockRead> {
        self.healthy.read_only()
    }

    fn damaged(&self, healthy: &Arc<dyn BlockRead>) -> Vec<DamagedSource> {
        let over = || Overlay::new(Arc::clone(healthy));
        let (past_at, past) = entry(1, 1000);
        let (overlap_at, overlap) = entry(1, 4);
        let checksum = 512 + 60; // a reserved byte of the dynamic header
        vec![
            DamagedSource::new(
                "header checksum",
                Arc::new(over().patch(checksum as u64, flipped(&self.healthy, checksum))),
                Evidence::Damage(DamageKind::Checksum),
            ),
            DamagedSource::new(
                "block past the end",
                Arc::new(over().patch(past_at, past)),
                Evidence::BrokenWalk,
            ),
            DamagedSource::new(
                "overlapping blocks",
                Arc::new(over().patch(overlap_at, overlap)),
                Evidence::Damage(DamageKind::Mismatch),
            ),
            DamagedSource::new(
                "both footers lost",
                Arc::new(
                    over()
                        .patch(0, flipped(&self.healthy, 0))
                        .patch(TAIL as u64, flipped(&self.healthy, TAIL)),
                ),
                Evidence::Damage(DamageKind::Signature),
            ),
            DamagedSource::new(
                "unreadable table",
                Arc::clone(healthy),
                Evidence::Damage(DamageKind::Unreadable),
            )
            .unreadable(Extent::new(BAT as u64, 512)),
        ]
    }
}

#[test]
fn the_salvage_adapter_conforms() {
    run_sources(&Vhd { healthy: healthy() }).assert_conforms();
}

/// The rebuilt virtual disk of `image`, with its unknown ranges, after
/// checking that every other byte is the healthy disk's.
fn rebuilt(image: &FileVolume) -> Vec<Extent> {
    let source = image.read_only();
    let disk = VhdSalvage::new(&source)
        .virtual_disk(&source)
        .expect("a layout survives");
    assert_eq!(disk.size_bytes(), VIRTUAL as u64);
    let unknown = disk.unknown().to_vec();
    for sector in 0..VIRTUAL / 512 {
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
            let expected: Vec<u8> = (0..512).map(|i| guest(sector * 512 + i)).collect();
            assert_eq!(&bytes[..], &expected[..], "sector {sector}");
        }
    }
    unknown
}

#[test]
fn a_healthy_image_rebuilds_whole() {
    assert_eq!(rebuilt(&healthy()), []);
}

#[test]
fn either_footer_alone_is_enough() {
    for lost in [0, TAIL] {
        let image = healthy();
        image.write(lost as u64, &[0u8; 512]);
        assert_eq!(rebuilt(&image), [], "footer at {lost} lost");
    }
}

#[test]
fn the_dynamic_header_alone_rebuilds_the_map() {
    let image = healthy();
    image.write(0, &[0u8; 512]);
    image.write(TAIL as u64, &[0u8; 512]);
    assert_eq!(rebuilt(&image), []);
}

#[test]
fn a_header_with_a_bad_checksum_is_still_used() {
    let image = healthy();
    image.write(512 + 60, &flipped(&image, 512 + 60));
    assert_eq!(rebuilt(&image), []);
}

#[test]
fn a_block_outside_the_image_is_unknown_and_the_rest_survives() {
    let image = healthy();
    set_entry(&image, 1, 1000);
    assert_eq!(rebuilt(&image), [Extent::new(BLOCK as u64, BLOCK as u64)]);
}

#[test]
fn overlapping_blocks_are_both_unknown() {
    let image = healthy();
    set_entry(&image, 1, 4);
    assert_eq!(rebuilt(&image), [Extent::new(0, 2 * BLOCK as u64)]);
}

#[test]
fn a_truncated_image_keeps_the_sectors_it_still_holds() {
    // Cut after the first two sectors of block 2's data. Block 2's third
    // sector, which its bitmap marks present, is gone.
    const CUT: usize = BLOCK_2 + 512 + 1024;
    let image = FileVolume::new("vhd-salvage-cut", CUT as u64);
    image.write(0, &healthy().read(0, CUT));
    assert_eq!(
        rebuilt(&image),
        [Extent::new(2 * BLOCK as u64 + 512, BLOCK as u64 - 512)]
    );
}

#[test]
fn a_fixed_image_cut_short_is_unknown_past_the_cut() {
    let data: Vec<u8> = (0..1024).map(|at| pattern(0, at)).collect();
    let image = FileVolume::new("vhd-salvage-fixed", 1024 + 512);
    image.write(0, &data);
    image.write(1024, &footer(2, u64::MAX, 2048));
    let source = image.read_only();
    let disk = VhdSalvage::new(&source).virtual_disk(&source).unwrap();
    assert_eq!(disk.unknown(), [Extent::new(1024, 1024)]);
    let mut bytes = [0u8; 1024];
    disk.read_at(0, &mut bytes).unwrap();
    assert_eq!(bytes[..], data[..]);
    assert!(disk.read_at(1024, &mut bytes).is_err());
}

#[test]
fn a_source_with_no_layout_refuses_to_rebuild() {
    let image = FileVolume::new("vhd-salvage-blank", 4096);
    let source = image.read_only();
    assert!(matches!(
        VhdSalvage::new(&source).virtual_disk(&source),
        Err(SalvageError::NoGeometry)
    ));
}
