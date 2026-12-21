//! End-to-end tests built around hand-crafted VHD fixtures.
//!
//! Three image shapes:
//!
//! - **Fixed**: 16 KiB virtual, all data in place, footer trailing.
//! - **Dynamic**: 16 KiB virtual, block_size = 4 KiB, 4 BAT entries.
//!   Half allocated, half sparse. Sector bitmap exercised.
//! - **Differencing**: child with one block over a fixed parent, with
//!   the bitmap controlling per-sector defer-or-data.

use std::fs::File;
use std::io::{Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::{Arc, Barrier};

use crate::common;
use common::{
    cwd_path_with, first_difference, read_region, read_tail, snapshot, tmp_path_with, TempPath,
};
use img_vhd::dynamic::{
    compute_checksum as dyn_cs, BAT_UNALLOCATED, DYN_HEADER_COOKIE, DYN_HEADER_SIZE,
};
use img_vhd::footer::{compute_checksum as footer_cs, FOOTER_COOKIE, FOOTER_SIZE};
use img_vhd::{DiskType, VhdReader};

fn tmp_path(name: &str) -> TempPath {
    tmp_path_with("vhd_synth", name, "vhd")
}

trait WriteAt {
    fn write_all_at(&mut self, buf: &[u8], offset: u64) -> std::io::Result<()>;
}
impl WriteAt for File {
    fn write_all_at(&mut self, buf: &[u8], offset: u64) -> std::io::Result<()> {
        self.seek(SeekFrom::Start(offset))?;
        self.write_all(buf)
    }
}

fn build_footer(disk_type: DiskType, data_offset: u64, virt_size: u64) -> [u8; FOOTER_SIZE] {
    build_footer_with_id(disk_type, data_offset, virt_size, [0u8; 16])
}

/// As [`build_footer`], with the footer's `unique_id` — the value a
/// differencing child's `parent_unique_id` has to match.
fn build_footer_with_id(
    disk_type: DiskType,
    data_offset: u64,
    virt_size: u64,
    unique_id: [u8; 16],
) -> [u8; FOOTER_SIZE] {
    let mut f = [0u8; FOOTER_SIZE];
    f[68..84].copy_from_slice(&unique_id);
    f[0..8].copy_from_slice(FOOTER_COOKIE);
    f[8..12].copy_from_slice(&0x0000_0002u32.to_be_bytes()); // features
    f[12..16].copy_from_slice(&0x0001_0000u32.to_be_bytes()); // file_format_version
    f[16..24].copy_from_slice(&data_offset.to_be_bytes());
    f[40..48].copy_from_slice(&virt_size.to_be_bytes()); // original
    f[48..56].copy_from_slice(&virt_size.to_be_bytes()); // current
    let dt: u32 = match disk_type {
        DiskType::Fixed => 2,
        DiskType::Dynamic => 3,
        DiskType::Differencing => 4,
    };
    f[60..64].copy_from_slice(&dt.to_be_bytes());
    let cs = footer_cs(&f);
    f[64..68].copy_from_slice(&cs.to_be_bytes());
    f
}

// ---------------------------------------------------------------------------
// Fixed
// ---------------------------------------------------------------------------

#[test]
fn fixed_round_trip() {
    let path = tmp_path("fixed");
    let virt_size = 16u64 * 1024;

    // Lay down virt_size bytes of pattern + 512-byte footer.
    let mut f = File::create(&path).unwrap();
    let pattern: Vec<u8> = (0u8..=255u8).cycle().take(virt_size as usize).collect();
    f.write_all(&pattern).unwrap();

    let footer = build_footer(DiskType::Fixed, u64::MAX, virt_size);
    f.write_all(&footer).unwrap();
    drop(f);

    let r = VhdReader::open(&path).unwrap();
    assert_eq!(r.disk_type(), DiskType::Fixed);
    assert_eq!(r.virtual_size(), virt_size);
    assert_eq!(r.block_size(), 0);

    let mut buf = vec![0u8; 256];
    r.read_at(100, &mut buf).unwrap();
    assert_eq!(buf, pattern[100..356]);
}

/// A read running off the end is refused as `OutOfBounds`, and the
/// error says how far past the end it went.
///
/// The `matches!` that used to stand here was a statement, so its
/// `bool` was discarded and nothing was asserted: the test passed on
/// the `unwrap_err()` above it, which only says the read failed
/// somehow. This reader has other refusals a read can meet —
/// `ReadOnly` and `Unsupported` among them — and the test could not
/// tell any of them from the one it is named for.
///
/// The three fields are asserted rather than just the variant, because
/// `size` is the reader's answer to "how big is this image" and a
/// caller sizing a buffer after a short read acts on it.
#[test]
fn fixed_read_past_end_errors() {
    let path = tmp_path("fixed_oob");
    let virt_size = 4096u64;
    let mut f = File::create(&path).unwrap();
    f.write_all(&vec![0u8; virt_size as usize]).unwrap();
    let footer = build_footer(DiskType::Fixed, u64::MAX, virt_size);
    f.write_all(&footer).unwrap();
    drop(f);

    let r = VhdReader::open(&path).unwrap();
    let mut buf = [0u8; 16];
    match r.read_at(virt_size - 8, &mut buf) {
        Err(img_vhd::Error::OutOfBounds { offset, len, size }) => {
            assert_eq!(offset, virt_size - 8, "the refusal names the wrong offset");
            assert_eq!(len, 16, "the refusal names the wrong length");
            assert_eq!(size, virt_size, "the refusal names the wrong image size");
        }
        other => panic!("a read eight bytes short of the end gave {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// Dynamic
// ---------------------------------------------------------------------------

/// Lay out a dynamic VHD with:
///   sector 0       footer (mirror)
///   sector 1..2    dynamic header (1024 bytes = 2 sectors)
///   sector 3..4    BAT (8 bytes — 2 entries — fits in 1 sector but we
///                  pad up to 2 sectors so block 0's bitmap+data start
///                  cleanly at sector 5)
///   sector 5       block 0 bitmap (1 sector)
///   sector 6..13   block 0 data (4096 bytes = 8 sectors)
///   ...trailer footer
///
/// virt_size = 8 KiB; block_size = 4 KiB; max_table_entries = 2.
/// Block 0 allocated; block 1 sparse.
fn build_dynamic_vhd(path: &Path, block0_data: &[u8], bitmap: u8) {
    const SECTOR: u64 = 512;
    const FOOTER_OFF: u64 = 0;
    const DYN_HEADER_OFF: u64 = SECTOR; // sector 1
    const BAT_OFF: u64 = SECTOR * 3; // sector 3 (after dyn header sectors 1+2)
    const BLOCK0_OFF: u64 = SECTOR * 5; // sector 5
    const BLOCK_SIZE: u32 = 4096;
    const VIRT_SIZE: u64 = 8 * 1024;

    assert_eq!(block0_data.len(), BLOCK_SIZE as usize);

    // Mirror footer at offset 0.
    let footer = build_footer(DiskType::Dynamic, DYN_HEADER_OFF, VIRT_SIZE);

    // Dynamic header.
    let mut hdr = [0u8; DYN_HEADER_SIZE];
    hdr[0..8].copy_from_slice(DYN_HEADER_COOKIE);
    hdr[8..16].copy_from_slice(&u64::MAX.to_be_bytes()); // no next
    hdr[16..24].copy_from_slice(&BAT_OFF.to_be_bytes());
    hdr[24..28].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    hdr[28..32].copy_from_slice(&2u32.to_be_bytes()); // 2 entries
    hdr[32..36].copy_from_slice(&BLOCK_SIZE.to_be_bytes());
    let cs = dyn_cs(&hdr);
    hdr[36..40].copy_from_slice(&cs.to_be_bytes());

    // BAT: entry 0 = sector index of block 0's bitmap; entry 1 = unallocated.
    let mut bat = [0u8; 512]; // pad to a sector
    let bat0 = (BLOCK0_OFF / SECTOR) as u32;
    bat[0..4].copy_from_slice(&bat0.to_be_bytes());
    bat[4..8].copy_from_slice(&BAT_UNALLOCATED.to_be_bytes());

    // Block 0 bitmap (1 sector). For block_size=4096, sectors_per_block=8 →
    // 8 bits = 1 byte → bitmap[0] is the only meaningful byte.
    let mut block0_bitmap = [0u8; 512];
    block0_bitmap[0] = bitmap;

    // Compose the file. End-of-data offset:
    //   BLOCK0_OFF (2560) + bitmap (512) + block_size (4096) = 7168
    let end_of_data = BLOCK0_OFF + 512 + BLOCK_SIZE as u64;
    let total_with_footer = end_of_data + FOOTER_SIZE as u64;
    let mut f = File::create(path).unwrap();
    f.set_len(total_with_footer).unwrap();
    f.write_all_at(&footer, FOOTER_OFF).unwrap();
    f.write_all_at(&hdr, DYN_HEADER_OFF).unwrap();
    f.write_all_at(&bat, BAT_OFF).unwrap();
    f.write_all_at(&block0_bitmap, BLOCK0_OFF).unwrap();
    f.write_all_at(block0_data, BLOCK0_OFF + 512).unwrap();
    // Trailing footer at end of file.
    f.write_all_at(&footer, end_of_data).unwrap();
}

#[test]
fn dynamic_allocated_block_reads_back_data() {
    let path = tmp_path("dynamic_alloc");
    let block: Vec<u8> = (0u8..=255u8).cycle().take(4096).collect();
    // bitmap: all 8 sectors of block 0 allocated → 0xFF.
    build_dynamic_vhd(&path, &block, 0xFF);

    let r = VhdReader::open(&path).unwrap();
    assert_eq!(r.disk_type(), DiskType::Dynamic);
    assert_eq!(r.virtual_size(), 8 * 1024);
    assert_eq!(r.block_size(), 4096);

    let mut buf = vec![0u8; 4096];
    r.read_at(0, &mut buf).unwrap();
    if buf != block {
        let first_diff = buf
            .iter()
            .zip(block.iter())
            .position(|(a, b)| a != b)
            .unwrap_or(usize::MAX);
        panic!(
            "buf and block differ: first diff at idx {first_diff}, \
             got 0x{:02X}, expected 0x{:02X}; buf.len()={}, block.len()={}",
            buf[first_diff],
            block[first_diff],
            buf.len(),
            block.len()
        );
    }
}

#[test]
fn dynamic_unallocated_block_reads_zeros() {
    let path = tmp_path("dynamic_unalloc");
    let block = vec![0u8; 4096];
    build_dynamic_vhd(&path, &block, 0xFF);

    let r = VhdReader::open(&path).unwrap();
    let mut buf = vec![0xAAu8; 4096];
    r.read_at(4096, &mut buf).unwrap(); // virt block 1 — unallocated
    assert!(buf.iter().all(|&b| b == 0));
}

#[test]
fn dynamic_partial_bitmap_zero_fills_unset_sectors() {
    let path = tmp_path("dynamic_partial");
    let block: Vec<u8> = vec![0xCC; 4096];
    // Bitmap 0b1010_1010 → only every other sector is allocated.
    // The MSB (bit 7) corresponds to sector 0; LSB (bit 0) is sector 7.
    // 0xAA = 1010_1010 → sectors 0, 2, 4, 6 allocated; 1, 3, 5, 7 not.
    build_dynamic_vhd(&path, &block, 0xAA);

    let r = VhdReader::open(&path).unwrap();
    let mut buf = vec![0u8; 4096];
    r.read_at(0, &mut buf).unwrap();

    for sector in 0..8u64 {
        let start = (sector * 512) as usize;
        let end = start + 512;
        let allocated = sector % 2 == 0;
        let expected = if allocated { 0xCC } else { 0 };
        assert!(
            buf[start..end].iter().all(|&b| b == expected),
            "sector {sector}: allocated={allocated}"
        );
    }
}

/// A `BlockDevice` over a file that counts `read_at` calls.
struct CountingReads {
    inner: fs_core::FileDevice,
    reads: std::sync::atomic::AtomicUsize,
}

impl fs_core::BlockRead for CountingReads {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> fs_core::Result<()> {
        self.reads
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.inner.read_at(offset, buf)
    }
    fn size_bytes(&self) -> u64 {
        fs_core::BlockRead::size_bytes(&self.inner)
    }
}
// THE DEFAULTS ARE NOT INHERITED, THEY ARE ASSERTED. `set_len` and
// `can_grow` are defaulted on the trait, so a wrapper that leaves them
// alone answers `Err(ReadOnly)` / `false` for a device that would have
// answered otherwise -- silently, because it compiles. This one wraps a
// read-only `FileDevice`, which refuses both anyway; forwarding says so
// because the inner device said so, rather than by accident.
impl fs_core::BlockDevice for CountingReads {
    fn set_len(&self, new_len: u64) -> fs_core::Result<()> {
        fs_core::BlockDevice::set_len(&self.inner, new_len)
    }
    fn can_grow(&self) -> bool {
        fs_core::BlockDevice::can_grow(&self.inner)
    }
}

/// Open `path` on a counting device, with the counter reset after open.
fn open_counting(path: &Path) -> (VhdReader, Arc<CountingReads>) {
    let dev = Arc::new(CountingReads {
        inner: fs_core::FileDevice::open(path).unwrap(),
        reads: std::sync::atomic::AtomicUsize::new(0),
    });
    let r = VhdReader::open_on_device(dev.clone()).unwrap();
    dev.reads.store(0, std::sync::atomic::Ordering::Relaxed);
    (r, dev)
}

/// A run of present sectors is one device read, not one per sector.
///
/// `read_sparse` used to cap every `dev_read` at the end of the current
/// sector, so a full read of a fully-present block cost one read per 512
/// bytes plus the bitmap -- 4,097 reads for a 2 MiB block. Here the
/// block is 4 KiB (8 sectors): one bitmap read and one data read.
#[test]
fn a_fully_present_block_is_read_in_one_device_read() {
    let path = tmp_path("coalesce_full");
    let block: Vec<u8> = (0u8..=255u8).cycle().take(4096).collect();
    build_dynamic_vhd(&path, &block, 0xFF);
    let (r, dev) = open_counting(&path);

    let mut buf = vec![0u8; 4096];
    r.read_at(0, &mut buf).unwrap();
    assert_eq!(buf, block);
    assert_eq!(
        dev.reads.load(std::sync::atomic::Ordering::Relaxed),
        2,
        "one bitmap read and one data read for eight present sectors"
    );
}

/// Runs are split where the bitmap changes, and a run that starts or
/// ends mid-sector reads exactly the requested bytes: sectors 0-3 are
/// present, 4-7 are absent (zeros, no device read), and the request
/// starts and ends inside a sector.
#[test]
fn a_mixed_block_reads_each_run_once_and_exactly() {
    let path = tmp_path("coalesce_mixed");
    let block: Vec<u8> = (0u8..=255u8).cycle().take(4096).collect();
    build_dynamic_vhd(&path, &block, 0xF0);
    let (r, dev) = open_counting(&path);

    let (start, len) = (700usize, 3000usize);
    let mut buf = vec![0xAAu8; len];
    r.read_at(start as u64, &mut buf).unwrap();
    let mut want = block[start..start + len].to_vec();
    want[2048 - start..].fill(0);
    assert_eq!(buf, want);
    assert_eq!(
        dev.reads.load(std::sync::atomic::Ordering::Relaxed),
        2,
        "one bitmap read and one read for the present run"
    );
}

// ---------------------------------------------------------------------------
// Differencing — child with one block over a fixed parent.
// ---------------------------------------------------------------------------

#[test]
fn differencing_falls_through_to_parent_for_unallocated() {
    let parent_path = tmp_path("diff_parent");
    let virt_size = 8u64 * 1024;
    let parent_data: Vec<u8> = vec![0xAB; virt_size as usize];

    // Parent: fixed, 8 KiB of 0xAB, footer.
    let mut p = File::create(&parent_path).unwrap();
    p.write_all(&parent_data).unwrap();
    let parent_footer = build_footer(DiskType::Fixed, u64::MAX, virt_size);
    p.write_all(&parent_footer).unwrap();
    drop(p);

    // Child: differencing dynamic with parent_unicode_name = parent_path's filename.
    let child_path = tmp_path("diff_child");
    build_differencing_vhd(&child_path, &parent_path, 0xAA, 0xCD);
    // bitmap 0xAA → sectors 0,2,4,6 from child (0xCD), 1,3,5,7 from parent (0xAB).

    let r = VhdReader::open(&child_path).unwrap();
    assert_eq!(r.disk_type(), DiskType::Differencing);
    assert!(r.has_parent());

    let mut buf = vec![0u8; 4096];
    r.read_at(0, &mut buf).unwrap();
    for sector in 0..8u64 {
        let start = (sector * 512) as usize;
        let end = start + 512;
        let from_child = sector % 2 == 0;
        let expected = if from_child { 0xCD } else { 0xAB };
        assert!(
            buf[start..end].iter().all(|&b| b == expected),
            "sector {sector}: from_child={from_child}"
        );
    }

    // Block 1 is unallocated entirely → all bytes from parent (0xAB).
    let mut buf2 = vec![0u8; 4096];
    r.read_at(4096, &mut buf2).unwrap();
    assert!(buf2.iter().all(|&b| b == 0xAB));

    let _ = std::fs::remove_file(&child_path);
    let _ = std::fs::remove_file(&parent_path);
}

fn build_differencing_vhd(child_path: &Path, parent_path: &Path, bitmap: u8, child_block_byte: u8) {
    const SECTOR: u64 = 512;
    const DYN_HEADER_OFF: u64 = SECTOR;
    const BAT_OFF: u64 = SECTOR * 3;
    const BLOCK0_OFF: u64 = SECTOR * 5;
    const BLOCK_SIZE: u32 = 4096;
    const VIRT_SIZE: u64 = 8 * 1024;

    let footer = build_footer(DiskType::Differencing, DYN_HEADER_OFF, VIRT_SIZE);

    // Dynamic header with parent name.
    let mut hdr = [0u8; DYN_HEADER_SIZE];
    hdr[0..8].copy_from_slice(DYN_HEADER_COOKIE);
    hdr[8..16].copy_from_slice(&u64::MAX.to_be_bytes());
    hdr[16..24].copy_from_slice(&BAT_OFF.to_be_bytes());
    hdr[24..28].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    hdr[28..32].copy_from_slice(&2u32.to_be_bytes()); // 2 entries
    hdr[32..36].copy_from_slice(&BLOCK_SIZE.to_be_bytes());

    // parent_unicode_name (UTF-16 BE, 512 bytes).
    let parent_name = parent_path.file_name().unwrap().to_string_lossy();
    for (i, c) in parent_name.encode_utf16().enumerate() {
        if i * 2 + 2 > 512 {
            break;
        }
        hdr[64 + i * 2..64 + i * 2 + 2].copy_from_slice(&c.to_be_bytes());
    }

    let cs = dyn_cs(&hdr);
    hdr[36..40].copy_from_slice(&cs.to_be_bytes());

    let mut bat = [0u8; 512];
    let bat0 = (BLOCK0_OFF / SECTOR) as u32;
    bat[0..4].copy_from_slice(&bat0.to_be_bytes());
    bat[4..8].copy_from_slice(&BAT_UNALLOCATED.to_be_bytes());

    let mut block0_bitmap = [0u8; 512];
    block0_bitmap[0] = bitmap;

    let block0_data = vec![child_block_byte; BLOCK_SIZE as usize];

    let end_of_data = BLOCK0_OFF + 512 + BLOCK_SIZE as u64;
    let total_with_footer = end_of_data + FOOTER_SIZE as u64;
    let mut f = File::create(child_path).unwrap();
    f.set_len(total_with_footer).unwrap();
    f.write_all_at(&footer, 0).unwrap();
    f.write_all_at(&hdr, DYN_HEADER_OFF).unwrap();
    f.write_all_at(&bat, BAT_OFF).unwrap();
    f.write_all_at(&block0_bitmap, BLOCK0_OFF).unwrap();
    f.write_all_at(&block0_data, BLOCK0_OFF + 512).unwrap();
    f.write_all_at(&footer, end_of_data).unwrap();
}

// ---------------------------------------------------------------------------
// Fixed write path
// ---------------------------------------------------------------------------

#[test]
fn create_fixed_round_trip_pattern() {
    let path = tmp_path("create_rt");
    let r = VhdReader::create_fixed(&path, 64 * 1024).unwrap();
    assert_eq!(r.disk_type(), DiskType::Fixed);
    // Rounded up to a size its geometry describes; see
    // create_fixed_writes_a_geometry_that_describes_its_whole_size.
    let virt_size = r.virtual_size();
    assert!(virt_size >= 64 * 1024, "created smaller than requested");
    assert!(r.writable());

    // Write a pattern then read it back through a freshly opened RO reader.
    let pattern: Vec<u8> = (0u8..=255u8).cycle().take(virt_size as usize).collect();
    r.write_at(0, &pattern).unwrap();
    r.flush_writes().unwrap();
    drop(r);

    let r2 = VhdReader::open(&path).unwrap();
    let mut buf = vec![0u8; virt_size as usize];
    r2.read_at(0, &mut buf).unwrap();
    assert_eq!(buf, pattern);
    assert_eq!(r2.virtual_size(), virt_size);
}

/// The footer's CHS geometry describes exactly `current_size` for every
/// image `create_fixed` writes, so a reader that derives the disk size
/// from C*H*S (Virtual PC; qemu-img for some creator strings) sees the
/// same disk as one that reads `current_size`.
///
/// Requests the ladder cannot describe exactly are rounded UP to the
/// smallest geometry that covers them -- what qemu-img does. Below 34,816
/// bytes the ladder's answer for the request itself has zero cylinders,
/// so without rounding the CHS reading is an empty disk (#35); above it,
/// the CHS reading is short by up to a track (#36). The expected sizes
/// are the ones `qemu-img create -f vpc -o subformat=fixed` writes.
#[test]
fn create_fixed_writes_a_geometry_that_describes_its_whole_size() {
    for (requested, expected) in [
        (512u64, 34_816u64),
        (4096, 34_816),
        (34_304, 34_816),
        (34_816, 34_816),
        (4 * 1024 * 1024, 4_212_736),
        (8 * 1024 * 1024, 8_390_656),
    ] {
        let path = tmp_path(&format!("create_chs_{requested}"));
        let r = VhdReader::create_fixed(&path, requested).unwrap();
        let file_len = std::fs::metadata(&path).unwrap().len();
        let footer = read_tail(&path, FOOTER_SIZE);
        let current = u64::from_be_bytes(footer[48..56].try_into().unwrap());
        let c = u16::from_be_bytes([footer[56], footer[57]]) as u64;
        let (h, s) = (footer[58] as u64, footer[59] as u64);
        assert_eq!(
            c * h * s * 512,
            current,
            "{requested}: geometry {c}/{h}/{s} describes {} bytes but current_size is {current}",
            c * h * s * 512
        );
        assert_eq!(current, expected, "{requested}: current_size");
        assert_eq!(r.virtual_size(), expected, "{requested}: virtual_size");
        assert_eq!(
            file_len,
            expected + FOOTER_SIZE as u64,
            "{requested}: the data area must match the size the footer declares"
        );
    }
}

#[test]
fn create_fixed_partial_write_within_bounds() {
    let path = tmp_path("create_partial");
    let virt_size = 32u64 * 1024;
    let r = VhdReader::create_fixed(&path, virt_size).unwrap();

    // Write 4 KiB starting at offset 8 KiB.
    let chunk: Vec<u8> = vec![0xA5; 4096];
    r.write_at(8 * 1024, &chunk).unwrap();
    r.flush_writes().unwrap();

    let mut buf = vec![0u8; 4096];
    r.read_at(8 * 1024, &mut buf).unwrap();
    assert_eq!(buf, chunk);

    // Surrounding region should still read as zero (sparse data area).
    let mut zero = vec![0xFFu8; 1024];
    r.read_at(0, &mut zero).unwrap();
    assert!(zero.iter().all(|&b| b == 0));
}

#[test]
fn write_past_virtual_size_returns_out_of_bounds() {
    let path = tmp_path("create_oob");
    let r = VhdReader::create_fixed(&path, 8 * 1024).unwrap();
    let virt_size = r.virtual_size();
    let buf = vec![0u8; 16];
    let err = r.write_at(virt_size - 8, &buf).unwrap_err();
    assert!(
        matches!(err, img_vhd::Error::OutOfBounds { .. }),
        "got {err:?}"
    );
}

#[test]
fn write_into_footer_region_returns_out_of_bounds() {
    let path = tmp_path("create_footer_oob");
    let r = VhdReader::create_fixed(&path, 8 * 1024).unwrap();
    let virt_size = r.virtual_size();
    // Trying to write a single byte at virtual_size (== footer host offset)
    // must be rejected: that's footer territory.
    let buf = [0u8; 1];
    let err = r.write_at(virt_size, &buf).unwrap_err();
    assert!(
        matches!(err, img_vhd::Error::OutOfBounds { .. }),
        "got {err:?}"
    );
    // After a rejected write, the footer must still parse cleanly: reopen.
    drop(r);
    let _r2 = VhdReader::open(&path).expect("footer survives rejected write");
}

#[test]
fn fixed_opened_read_only_is_not_writable() {
    let path = tmp_path("ro_fixed");
    let virt_size = 4u64 * 1024;
    {
        let r = VhdReader::create_fixed(&path, virt_size).unwrap();
        assert!(r.writable());
    }
    // Reopen RO.
    let r = VhdReader::open(&path).unwrap();
    assert!(!r.writable());
    assert!(!<VhdReader as fs_core::BlockDevice>::is_writable(&r));
    let buf = [0u8; 16];
    let err = r.write_at(0, &buf).unwrap_err();
    assert!(
        matches!(err, img_vhd::Error::ReadOnly("reader was opened read-only")),
        "got {err:?}"
    );
}

#[test]
fn fixed_opened_read_write_is_writable() {
    let path = tmp_path("rw_fixed");
    let virt_size = 4u64 * 1024;
    {
        let _r = VhdReader::create_fixed(&path, virt_size).unwrap();
    }
    let r = VhdReader::open_rw(&path).unwrap();
    assert!(r.writable());
    let chunk = vec![0x42u8; 512];
    r.write_at(1024, &chunk).unwrap();
    r.flush_writes().unwrap();
    let mut buf = vec![0u8; 512];
    r.read_at(1024, &mut buf).unwrap();
    assert_eq!(buf, chunk);
}

#[test]
fn dynamic_opened_read_only_rejects_writes() {
    let path = tmp_path("dynamic_ro_writes_rejected");
    let block: Vec<u8> = vec![0u8; 4096];
    build_dynamic_vhd(&path, &block, 0xFF);

    let r = VhdReader::open(&path).unwrap();
    assert_eq!(r.disk_type(), DiskType::Dynamic);
    assert!(!r.writable());
    let buf = [0u8; 16];
    let err = r.write_at(0, &buf).unwrap_err();
    assert!(
        matches!(err, img_vhd::Error::ReadOnly("reader was opened read-only")),
        "got {err:?}"
    );
}

#[test]
fn dynamic_opened_rw_is_writable() {
    let path = tmp_path("dynamic_rw_writable");
    let block: Vec<u8> = vec![0u8; 4096];
    build_dynamic_vhd(&path, &block, 0xFF);

    let r = VhdReader::open_rw(&path).unwrap();
    assert_eq!(r.disk_type(), DiskType::Dynamic);
    assert!(r.writable());
    assert!(<VhdReader as fs_core::BlockDevice>::is_writable(&r));
}

#[test]
fn differencing_write_keeps_parent_bytes_it_does_not_overwrite() {
    let parent_path = tmp_path("diff_parent_rw");
    let virt_size = 8u64 * 1024;
    let parent_data: Vec<u8> = vec![0xAB; virt_size as usize];
    let mut p = File::create(&parent_path).unwrap();
    p.write_all(&parent_data).unwrap();
    let parent_footer = build_footer(DiskType::Fixed, u64::MAX, virt_size);
    p.write_all(&parent_footer).unwrap();
    drop(p);

    let child_path = tmp_path("diff_child_rw");
    // bitmap 0x11: sectors 3 and 7 are 0xCD, the rest fall through to
    // the parent's 0xAB. Block 1 is unallocated so it stays the parent's.
    build_differencing_vhd(&child_path, &parent_path, 0x11, 0xCD);

    let r = VhdReader::open_rw(&child_path).unwrap();
    assert_eq!(r.disk_type(), DiskType::Differencing);
    assert!(r.writable());
    assert!(<VhdReader as fs_core::BlockDevice>::is_writable(&r));

    // A full sector over a clear bit inside an allocated block.
    let full = vec![0x4Eu8; 512];
    r.write_at(2 * 512, &full).unwrap();
    // A partial sector over a clear bit: the bytes around it are the
    // parent's 0xAB, not zero.
    let partial = vec![0x5Au8; 16];
    r.write_at(6 * 512 + 16, &partial).unwrap();
    // A partial sector in an unallocated block: allocating it must not
    // lose the parent's bytes around the write.
    r.write_at(4096 + 100, &partial).unwrap();
    r.flush_writes().unwrap();
    drop(r);

    let r = VhdReader::open(&child_path).unwrap();
    assert_eq!(r.disk_type(), DiskType::Differencing);
    let mut got = vec![0u8; virt_size as usize];
    r.read_at(0, &mut got).unwrap();
    let mut want = parent_data.clone();
    want[3 * 512..4 * 512].fill(0xCD);
    want[7 * 512..8 * 512].fill(0xCD);
    want[2 * 512..3 * 512].fill(0x4E);
    want[6 * 512 + 16..6 * 512 + 32].copy_from_slice(&partial);
    want[4096 + 100..4096 + 116].copy_from_slice(&partial);
    assert_eq!(got, want);

    let _ = std::fs::remove_file(&child_path);
    let _ = std::fs::remove_file(&parent_path);
}

#[test]
fn fs_core_blockdevice_write_passes_through_for_fixed_rw() {
    use fs_core::BlockDevice;
    let path = tmp_path("fs_core_rw");
    let virt_size = 4u64 * 1024;
    let r = VhdReader::create_fixed(&path, virt_size).unwrap();
    let payload = vec![0x7Eu8; 256];
    BlockDevice::write_at(&r, 512, &payload).unwrap();
    BlockDevice::flush(&r).unwrap();
    assert!(BlockDevice::is_writable(&r));

    let mut buf = vec![0u8; 256];
    r.read_at(512, &mut buf).unwrap();
    assert_eq!(buf, payload);
}

#[test]
fn create_fixed_rejects_unaligned_size() {
    let path = tmp_path("create_unaligned");
    match VhdReader::create_fixed(&path, 1024 + 1) {
        Ok(_) => panic!("expected error for unaligned size"),
        Err(e) => assert!(matches!(e, img_vhd::Error::Corrupt(_)), "got {e:?}"),
    }
}

// ---------------------------------------------------------------------------
// fs_core::BlockRead bridge sanity
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// On-device entry points (FileDevice round-trip + parent-on-device rejection)
// ---------------------------------------------------------------------------

#[test]
fn open_on_device_round_trips_fixed_image() {
    use fs_core::FileDevice;
    use std::sync::Arc;
    let path = tmp_path("on_device_fixed");
    let virt_size = 8u64 * 1024;
    let pattern: Vec<u8> = (0u8..=255u8).cycle().take(virt_size as usize).collect();
    let mut f = File::create(&path).unwrap();
    f.write_all(&pattern).unwrap();
    let footer = build_footer(DiskType::Fixed, u64::MAX, virt_size);
    f.write_all(&footer).unwrap();
    drop(f);

    let dev = Arc::new(FileDevice::open(&path).unwrap()) as Arc<dyn fs_core::BlockDevice>;
    let r = VhdReader::open_on_device(dev).unwrap();
    assert_eq!(r.disk_type(), DiskType::Fixed);
    assert_eq!(r.virtual_size(), virt_size);

    let mut buf = vec![0u8; 256];
    r.read_at(64, &mut buf).unwrap();
    assert_eq!(buf, pattern[64..64 + 256]);
}

#[test]
fn open_rw_on_device_supports_fixed_writes() {
    use fs_core::FileDevice;
    use std::sync::Arc;
    let path = tmp_path("on_device_rw_fixed");
    let virt_size = 4u64 * 1024;
    {
        let _r = VhdReader::create_fixed(&path, virt_size).unwrap();
    }

    let dev = Arc::new(FileDevice::open_rw(&path).unwrap()) as Arc<dyn fs_core::BlockDevice>;
    let r = VhdReader::open_rw_on_device(dev).unwrap();
    assert!(r.writable());

    let payload = vec![0xCDu8; 256];
    r.write_at(512, &payload).unwrap();
    r.flush_writes().unwrap();
    let mut buf = vec![0u8; 256];
    r.read_at(512, &mut buf).unwrap();
    assert_eq!(buf, payload);
}

#[test]
fn open_rw_on_device_rejects_readonly_inner() {
    use fs_core::FileDevice;
    use std::sync::Arc;
    let path = tmp_path("on_device_ro_inner");
    let virt_size = 4u64 * 1024;
    {
        let _r = VhdReader::create_fixed(&path, virt_size).unwrap();
    }
    let dev = Arc::new(FileDevice::open(&path).unwrap()) as Arc<dyn fs_core::BlockDevice>;
    match VhdReader::open_rw_on_device(dev) {
        Err(img_vhd::Error::ReadOnly("backing device is not writable")) => {}
        Err(e) => panic!("expected ReadOnly, got error {e:?}"),
        Ok(_) => panic!("expected ReadOnly, got Ok"),
    }
}

/// The C entry point is where this refusal is observed, and all it can
/// carry is NULL plus `fs_core_last_error_message()` -- there is no code.
/// So the message has to name the cause the caller can act on: their own
/// device is not writable. It used to say "opened RO, or write path not
/// yet implemented for this subtype", pointing at the image instead.
#[cfg(feature = "ffi")]
#[test]
fn vhd_open_rw_on_device_says_the_backing_device_is_not_writable() {
    use fs_core::ffi::{fs_core_last_error_message, FsCoreDevice};
    use fs_core::FileDevice;
    use std::ffi::CStr;
    use std::sync::Arc;
    let path = tmp_path("c_on_device_ro_inner");
    {
        let _r = VhdReader::create_fixed(&path, 4 * 1024).unwrap();
    }
    let ro = Arc::new(FileDevice::open(&path).unwrap()) as Arc<dyn fs_core::BlockDevice>;
    let inner = FsCoreDevice::into_handle(ro);
    let out = unsafe { img_vhd::capi::vhd_open_rw_on_device(inner) };
    assert!(
        out.is_null(),
        "a read-only inner device was opened read-write"
    );
    let msg = unsafe { CStr::from_ptr(fs_core_last_error_message()) }
        .to_string_lossy()
        .into_owned();
    assert!(
        msg.contains("backing device is not writable"),
        "the C caller is not told their device is the cause: {msg:?}"
    );
}

/// The C ABI creates a dynamic image, and reports the size it created.
///
/// A refused create returns NULL with a last-error message, and must not
/// create or truncate the file.
#[cfg(feature = "ffi")]
#[test]
fn vhd_create_dynamic_creates_a_handle_and_refuses_invalid_inputs() {
    use fs_core::ffi::{
        fs_core_device_close, fs_core_device_size_bytes, fs_core_last_error_message,
    };
    use std::ffi::{CStr, CString};
    use std::ptr;

    let last_error = || unsafe {
        CStr::from_ptr(fs_core_last_error_message())
            .to_string_lossy()
            .into_owned()
    };

    // A request the geometry rounds up: the handle reports the size
    // created, not the size asked for.
    let asked = 8u64 << 20;
    let block_size = 1u32 << 20;
    let path = tmp_path("capi_create_dynamic");
    let c_path = CString::new(path.to_str().unwrap()).unwrap();
    let handle = unsafe { img_vhd::capi::vhd_create_dynamic(c_path.as_ptr(), asked, block_size) };
    assert!(
        !handle.is_null(),
        "a valid dynamic create returned NULL: {}",
        last_error()
    );
    let created = unsafe { fs_core_device_size_bytes(handle) };
    assert_eq!(
        created,
        img_vhd::footer_build::size_with_exact_geometry(asked),
        "the handle's size is not the size created"
    );
    assert!(created >= asked, "the created size is smaller than asked");
    unsafe { fs_core_device_close(handle) };

    // A NULL path is refused with a message, not a crash.
    let null = unsafe { img_vhd::capi::vhd_create_dynamic(ptr::null(), asked, block_size) };
    assert!(null.is_null(), "a NULL path produced a handle");
    let msg = last_error();
    assert!(msg.contains("path is null"), "got {msg:?}");

    // Invalid inputs are refused before a file is made.
    for (what, size, block) in [
        ("a block size that is not a power of two", asked, 3000u32),
        ("a block size below 512", asked, 256),
        ("a zero virtual size", 0, block_size),
        ("a virtual size that is not whole sectors", 1000, block_size),
    ] {
        let bad = tmp_path(&format!("capi_create_dynamic_{block}_{size}"));
        let c_bad = CString::new(bad.to_str().unwrap()).unwrap();
        let out = unsafe { img_vhd::capi::vhd_create_dynamic(c_bad.as_ptr(), size, block) };
        assert!(out.is_null(), "{what}: accepted, got a handle");
        let msg = last_error();
        assert!(!msg.is_empty(), "{what}: refused with no message");
        assert!(!bad.exists(), "{what}: a refused create left a file behind");
    }

    // The BAT entry bound is part of create_dynamic's validation too.
    let over = (u64::from(1u32 << 24) + 1) * 4096;
    let huge = tmp_path("capi_create_dynamic_bat");
    let c_huge = CString::new(huge.to_str().unwrap()).unwrap();
    let out = unsafe { img_vhd::capi::vhd_create_dynamic(c_huge.as_ptr(), over, 4096) };
    assert!(out.is_null(), "a block table past 64 MiB produced a handle");
    let msg = last_error();
    assert!(msg.contains("64 MiB"), "got {msg:?}");
    assert!(!huge.exists(), "a refused block table left a file behind");

    // An existing file is not truncated by a refused create.
    let existing = tmp_path("capi_create_dynamic_existing");
    std::fs::write(&existing, b"keep").unwrap();
    let c_existing = CString::new(existing.to_str().unwrap()).unwrap();
    let refused = unsafe { img_vhd::capi::vhd_create_dynamic(c_existing.as_ptr(), asked, 3000) };
    assert!(refused.is_null(), "an invalid block size produced a handle");
    assert_eq!(
        std::fs::read(&existing).unwrap(),
        b"keep",
        "a refused create truncated the existing file"
    );
}

#[test]
fn differencing_on_device_rejected() {
    use fs_core::FileDevice;
    use std::sync::Arc;
    let parent_path = tmp_path("diff_on_dev_parent");
    let virt_size = 8u64 * 1024;
    let parent_data: Vec<u8> = vec![0xAB; virt_size as usize];
    let mut p = File::create(&parent_path).unwrap();
    p.write_all(&parent_data).unwrap();
    let parent_footer = build_footer(DiskType::Fixed, u64::MAX, virt_size);
    p.write_all(&parent_footer).unwrap();
    drop(p);

    let child_path = tmp_path("diff_on_dev_child");
    build_differencing_vhd(&child_path, &parent_path, 0xFF, 0x11);

    let dev = Arc::new(FileDevice::open(&child_path).unwrap()) as Arc<dyn fs_core::BlockDevice>;
    match VhdReader::open_on_device(dev) {
        Err(img_vhd::Error::Unsupported(_)) => {}
        Err(e) => panic!("expected Unsupported, got error {e:?}"),
        Ok(_) => panic!("expected Unsupported, got Ok"),
    }
    let _ = std::fs::remove_file(&child_path);
    let _ = std::fs::remove_file(&parent_path);
}

// ---------------------------------------------------------------------------
// Dynamic write path
// ---------------------------------------------------------------------------

#[test]
fn dynamic_write_into_existing_block_round_trips() {
    let path = tmp_path("dynamic_write_existing");
    // Block 0 starts with pattern; bitmap fully set so the pre-write
    // read sees the original bytes.
    let original: Vec<u8> = (0u8..=255u8).cycle().take(4096).collect();
    build_dynamic_vhd(&path, &original, 0xFF);

    let r = VhdReader::open_rw(&path).unwrap();
    assert!(r.writable());

    // Overwrite 256 bytes inside block 0.
    let payload = vec![0x5Au8; 256];
    r.write_at(100, &payload).unwrap();
    r.flush_writes().unwrap();

    // Read it back through the same handle.
    let mut buf = vec![0u8; 256];
    r.read_at(100, &mut buf).unwrap();
    assert_eq!(buf, payload);

    // Bytes outside the written window are untouched.
    let mut head = vec![0u8; 100];
    r.read_at(0, &mut head).unwrap();
    assert_eq!(head, original[..100]);

    // Re-open RO; the on-disk image must reflect the write.
    drop(r);
    let r2 = VhdReader::open(&path).unwrap();
    let mut buf2 = vec![0u8; 256];
    r2.read_at(100, &mut buf2).unwrap();
    assert_eq!(buf2, payload);
}

#[test]
fn dynamic_write_allocates_fresh_block() {
    // Block 0 allocated, block 1 sparse. Write into block 1 to force
    // a fresh allocation, then verify both the new content and that
    // the trailing footer mirror still parses on re-open.
    let path = tmp_path("dynamic_write_alloc");
    let block0: Vec<u8> = vec![0u8; 4096];
    build_dynamic_vhd(&path, &block0, 0xFF);

    let r = VhdReader::open_rw(&path).unwrap();
    assert!(r.writable());

    // Block 1 is virt offset [4096, 8192).
    let payload = vec![0xE3u8; 1024];
    r.write_at(4096 + 200, &payload).unwrap();
    r.flush_writes().unwrap();

    // Read back through the same handle.
    let mut buf = vec![0u8; 1024];
    r.read_at(4096 + 200, &mut buf).unwrap();
    assert_eq!(buf, payload);

    // Untouched parts of block 1 still read as zeros.
    let mut head = vec![0xFFu8; 200];
    r.read_at(4096, &mut head).unwrap();
    assert!(head.iter().all(|&b| b == 0), "block 1 head should be zero");

    // Trailing parts of block 1 also zero.
    let mut tail = vec![0xFFu8; 4096 - 200 - 1024];
    r.read_at(4096 + 200 + 1024, &mut tail).unwrap();
    assert!(tail.iter().all(|&b| b == 0), "block 1 tail should be zero");

    // Re-open RO — exercises footer-mirror rewrite + BAT durability.
    drop(r);
    let r2 = VhdReader::open(&path).unwrap();
    let mut buf2 = vec![0u8; 1024];
    r2.read_at(4096 + 200, &mut buf2).unwrap();
    assert_eq!(buf2, payload);
    assert_eq!(r2.virtual_size(), 8 * 1024);
}

#[test]
fn dynamic_write_spanning_block_boundary_allocates_both() {
    // Both blocks start sparse. A single write that straddles the
    // boundary must allocate two fresh blocks and splice the payload
    // correctly across them.
    //
    // Build a dynamic VHD with both BAT entries unallocated.
    let path = tmp_path("dynamic_write_span");
    build_dynamic_vhd_all_sparse(&path);

    let r = VhdReader::open_rw(&path).unwrap();
    assert!(r.writable());

    // Write 2 KiB straddling block boundary at virt offset 4096-512:
    //   first 512 bytes land at end of block 0, next 1536 bytes at
    //   start of block 1.
    let payload: Vec<u8> = (0u8..=255u8).cycle().take(2048).collect();
    let start = 4096u64 - 512;
    r.write_at(start, &payload).unwrap();
    r.flush_writes().unwrap();

    // Same-handle read.
    let mut buf = vec![0u8; 2048];
    r.read_at(start, &mut buf).unwrap();
    assert_eq!(buf, payload);

    // Untouched preceding bytes of block 0 still zero.
    let mut head = vec![0xFFu8; 512];
    r.read_at(0, &mut head).unwrap();
    assert!(head.iter().all(|&b| b == 0));

    // Untouched trailing bytes of block 1 still zero.
    let mut tail = vec![0xFFu8; 4096 - 1536];
    r.read_at(start + 2048, &mut tail).unwrap();
    assert!(tail.iter().all(|&b| b == 0));

    // Reopen RO; the image must be coherent.
    drop(r);
    let r2 = VhdReader::open(&path).unwrap();
    let mut buf2 = vec![0u8; 2048];
    r2.read_at(start, &mut buf2).unwrap();
    assert_eq!(buf2, payload);
}

/// Like `build_dynamic_vhd` but with both BAT entries marked unallocated.
/// Used for tests that exercise the allocation path on first write.
fn build_dynamic_vhd_all_sparse(path: &Path) {
    // No allocated blocks: end-of-data == BAT_OFF + bat sector.
    build_dynamic_vhd_all_sparse_ending_at(path, 512 * 5);
}

/// [`build_dynamic_vhd_all_sparse`] with the trailing footer at
/// `END_OF_DATA` instead of sector 5, the gap left sparse.
fn build_dynamic_vhd_all_sparse_ending_at(path: &Path, end_of_data: u64) {
    const SECTOR: u64 = 512;
    const FOOTER_OFF: u64 = 0;
    const DYN_HEADER_OFF: u64 = SECTOR;
    const BAT_OFF: u64 = SECTOR * 3;
    const BLOCK_SIZE: u32 = 4096;
    const VIRT_SIZE: u64 = 8 * 1024;

    let footer = build_footer(DiskType::Dynamic, DYN_HEADER_OFF, VIRT_SIZE);

    let mut hdr = [0u8; DYN_HEADER_SIZE];
    hdr[0..8].copy_from_slice(DYN_HEADER_COOKIE);
    hdr[8..16].copy_from_slice(&u64::MAX.to_be_bytes());
    hdr[16..24].copy_from_slice(&BAT_OFF.to_be_bytes());
    hdr[24..28].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    hdr[28..32].copy_from_slice(&2u32.to_be_bytes());
    hdr[32..36].copy_from_slice(&BLOCK_SIZE.to_be_bytes());
    let cs = dyn_cs(&hdr);
    hdr[36..40].copy_from_slice(&cs.to_be_bytes());

    let mut bat = [0u8; 512];
    bat[0..4].copy_from_slice(&BAT_UNALLOCATED.to_be_bytes());
    bat[4..8].copy_from_slice(&BAT_UNALLOCATED.to_be_bytes());

    let total_with_footer = end_of_data + FOOTER_SIZE as u64;
    let mut f = File::create(path).unwrap();
    f.set_len(total_with_footer).unwrap();
    f.write_all_at(&footer, FOOTER_OFF).unwrap();
    f.write_all_at(&hdr, DYN_HEADER_OFF).unwrap();
    f.write_all_at(&bat, BAT_OFF).unwrap();
    f.write_all_at(&footer, end_of_data).unwrap();
}

// ---------------------------------------------------------------------------
// Concurrent writers
// ---------------------------------------------------------------------------

/// `VhdReader` is `Sync`, `write_at` takes `&self`, and `capi.rs` hands
/// the reader out inside an `Arc`, so two threads writing at once is a
/// supported use rather than a hypothetical one. These two tests are the
/// only thing in the suite that exercises it.
///
/// Both look for a timing window rather than a fixed ordering, so each
/// runs several trials against a fresh image. One trial that happened to
/// serialise would prove nothing either way.
const CONCURRENCY_TRIALS: usize = 8;

/// The all-sparse fixture's data ends at sector 5, one block costs a
/// bitmap sector plus the 4 KiB block, and the footer mirror trails
/// whatever the last block is. So the file length says exactly how many
/// blocks were allocated.
const SPARSE_FIXTURE_END_OF_DATA: u64 = 512 * 5;
const SPARSE_FIXTURE_BLOCK_TOTAL: u64 = 512 + 4096;

fn file_len_after_allocations(n: u64) -> u64 {
    SPARSE_FIXTURE_END_OF_DATA + n * SPARSE_FIXTURE_BLOCK_TOTAL + FOOTER_SIZE as u64
}

/// Run `(offset, payload)` writes on one thread each, released together.
fn write_concurrently(reader: &Arc<VhdReader>, writes: [(u64, u8); 2], len: usize) {
    let gate = Arc::new(Barrier::new(writes.len()));
    let handles: Vec<_> = writes
        .into_iter()
        .map(|(offset, fill)| {
            let reader = Arc::clone(reader);
            let gate = Arc::clone(&gate);
            std::thread::spawn(move || {
                let payload = vec![fill; len];
                gate.wait();
                reader.write_at(offset, &payload).unwrap();
            })
        })
        .collect();
    for h in handles {
        h.join().expect("writer thread panicked");
    }
}

fn assert_reads_back(reader: &VhdReader, offset: u64, fill: u8, len: usize, what: &str) {
    let mut got = vec![0u8; len];
    reader.read_at(offset, &mut got).unwrap();
    assert!(
        got.iter().all(|&b| b == fill),
        "{what}: expected {len} bytes of {fill:#04x} at offset {offset}, got {:02x?}...",
        &got[..8.min(got.len())]
    );
}

/// Two threads writing into the *same* unallocated block must leave one
/// allocation behind, with both payloads readable.
///
/// Two distinct ways this fails without a lock held across the whole of
/// one block's write:
///
///   * "Read the BAT entry, then allocate if it is unallocated" is a
///     check-then-act. Both threads see `BAT_UNALLOCATED`, both
///     allocate, the image grows by two blocks, one BAT entry wins, and
///     the loser's payload is stranded in a block nothing points at.
///   * The sector bitmap's read-modify-write is a check-then-act too.
///     Both threads read the same bitmap, and the second write-back
///     drops the first thread's bits — the payload bytes are in the
///     block, but the bitmap says that sector was never written, so it
///     reads back as zero.
///
/// The file-length assertion catches the first; the read-back
/// assertions catch either.
#[test]
fn concurrent_writes_into_one_unallocated_block_allocate_once() {
    // Both offsets sit inside block 0 ([0, 4096)) and in different
    // sectors, so a correct run leaves both payloads intact.
    const A_OFF: u64 = 0;
    const B_OFF: u64 = 2048;
    const LEN: usize = 512;

    for trial in 0..CONCURRENCY_TRIALS {
        let path = tmp_path(&format!("concurrent_same_block_{trial}"));
        build_dynamic_vhd_all_sparse(&path);

        let r = Arc::new(VhdReader::open_rw(&path).unwrap());
        write_concurrently(&r, [(A_OFF, 0xA1), (B_OFF, 0xB2)], LEN);
        r.flush_writes().unwrap();
        drop(r);

        let len = std::fs::metadata(&path).unwrap().len();
        let expected = file_len_after_allocations(1);
        assert_eq!(
            len, expected,
            "trial {trial}: two writers into one unallocated block must allocate it \
             once — the image is {len} bytes, one allocation is {expected}"
        );

        let r2 = VhdReader::open(&path).unwrap();
        assert_reads_back(
            &r2,
            A_OFF,
            0xA1,
            LEN,
            &format!("trial {trial}, first writer"),
        );
        assert_reads_back(
            &r2,
            B_OFF,
            0xB2,
            LEN,
            &format!("trial {trial}, second writer"),
        );
        drop(r2);
    }
}

/// Two threads writing into *different* unallocated blocks must produce
/// two allocations at distinct offsets, both intact.
///
/// This is what the tail offset exists for. If both allocations
/// resolved to the same tail — or if one thread's failure handling
/// reset the tail over the other thread's live reservation — the second
/// block would be written on top of the first.
#[test]
fn concurrent_writes_into_different_unallocated_blocks_allocate_both() {
    // Block 0 is [0, 4096); block 1 is [4096, 8192).
    const A_OFF: u64 = 0;
    const B_OFF: u64 = 4096;
    const LEN: usize = 512;

    for trial in 0..CONCURRENCY_TRIALS {
        let path = tmp_path(&format!("concurrent_two_blocks_{trial}"));
        build_dynamic_vhd_all_sparse(&path);

        let r = Arc::new(VhdReader::open_rw(&path).unwrap());
        write_concurrently(&r, [(A_OFF, 0xC3), (B_OFF, 0xD4)], LEN);
        r.flush_writes().unwrap();
        drop(r);

        let len = std::fs::metadata(&path).unwrap().len();
        let expected = file_len_after_allocations(2);
        assert_eq!(
            len, expected,
            "trial {trial}: writers into two unallocated blocks must allocate both \
             — the image is {len} bytes, two allocations are {expected}"
        );

        let r2 = VhdReader::open(&path).unwrap();
        assert_reads_back(&r2, A_OFF, 0xC3, LEN, &format!("trial {trial}, block 0"));
        assert_reads_back(&r2, B_OFF, 0xD4, LEN, &format!("trial {trial}, block 1"));
        drop(r2);
    }
}

#[test]
fn fs_core_blockread_size_matches_virtual() {
    let path = tmp_path("fs_core");
    let virt_size = 4096u64;
    let mut f = File::create(&path).unwrap();
    f.write_all(&vec![0u8; virt_size as usize]).unwrap();
    let footer = build_footer(DiskType::Fixed, u64::MAX, virt_size);
    f.write_all(&footer).unwrap();
    drop(f);

    let r = VhdReader::open(&path).unwrap();
    assert_eq!(<VhdReader as fs_core::BlockRead>::size_bytes(&r), virt_size);
}

/// A dynamic VHD whose `max_table_entries` is absurd is refused at open
/// rather than used to size an allocation.
///
/// The field is a `u32` read straight off disk. Unbounded, it asks for
/// up to 16 GiB — `vec![0u8; max_table_entries * 4]` — before a single
/// byte of the BAT has been read, so a hostile image needs only a header
/// to exhaust memory. The struct's own comment used to assert the table
/// was "always small", which was a claim about a number nothing checked.
///
/// The bound is the image's own arithmetic: the table must fit inside
/// the file it lives in.
#[test]
fn absurd_max_table_entries_is_refused_before_allocating() {
    let path = tmp_path("absurd_bat");
    build_dynamic_vhd(&path, &[0xABu8; 4096], 0xFF);
    {
        use std::io::Read;
        // Rewrite max_table_entries (offset 28 of the dynamic header,
        // which this fixture puts at sector 1) AND its checksum, so the
        // header parses and the size bound is what rejects the image
        // rather than the checksum.
        let mut hdr = [0u8; DYN_HEADER_SIZE];
        let mut rf = std::fs::File::open(&path).unwrap();
        rf.seek(SeekFrom::Start(512)).unwrap();
        rf.read_exact(&mut hdr).unwrap();

        hdr[28..32].copy_from_slice(&0xFFFF_FFFFu32.to_be_bytes());
        hdr[36..40].copy_from_slice(&0u32.to_be_bytes());
        let cs = dyn_cs(&hdr);
        hdr[36..40].copy_from_slice(&cs.to_be_bytes());

        // Seek-then-write rather than a positional write: the
        // positional syscalls live in `std::os::unix`, and CI runs this
        // on Windows too.
        let mut wf = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
        wf.seek(SeekFrom::Start(512)).unwrap();
        wf.write_all(&hdr).unwrap();
    }

    // `VhdReader` is not Debug, so `expect_err` is unavailable.
    let msg = match VhdReader::open(&path) {
        Ok(_) => panic!("a BAT larger than the image must be refused, not allocated"),
        Err(e) => format!("{e}"),
    };
    assert!(
        msg.contains("BAT"),
        "the refusal should name the BAT, got: {msg}"
    );
}

// ---------------------------------------------------------------------
// A BAT entry is a sector index chosen by the image, and the address it
// names has to be one a block can legitimately occupy.
//
// `build_dynamic_vhd`'s layout, for the numbers below: footer mirror at
// 0, dynamic header at 512 (1024 bytes), BAT at sector 3 (1536), block 0
// bitmap at sector 5 (2560), block 0 data at 3072, trailing footer at
// 7168. So the first byte a block may occupy is 2048.
// ---------------------------------------------------------------------

const FIXTURE_BAT_OFFSET: u64 = 512 * 3;

/// Overwrite bytes in an image that already exists.
fn patch(path: &Path, off: u64, bytes: &[u8]) {
    let mut f = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .unwrap();
    f.write_all_at(bytes, off).unwrap();
}

/// Build the standard dynamic fixture with BAT entry 0 replaced.
fn dynamic_with_bat0(name: &str, entry: u32) -> TempPath {
    let path = tmp_path(name);
    let block: Vec<u8> = (0u8..=255u8).cycle().take(4096).collect();
    build_dynamic_vhd(&path, &block, 0xFF);
    patch(&path, FIXTURE_BAT_OFFSET, &entry.to_be_bytes());
    path
}

#[test]
fn a_bat_entry_pointing_into_the_metadata_is_refused_at_open() {
    // Entry 0 makes the footer mirror the block's sector bitmap and the
    // bytes after it the block's data.
    let path = dynamic_with_bat0("bat_zero", 0);
    let err = VhdReader::open(&path)
        .err()
        .expect("an image whose BAT points at its own footer must be refused");
    assert!(matches!(err, img_vhd::Error::Corrupt(_)), "got {err:?}");
}

#[test]
fn a_bat_entry_landing_on_the_last_metadata_sector_is_refused_at_open() {
    // Sector 3 is the BAT itself — one sector below the first address a
    // block may occupy, so this pins the boundary rather than just the
    // obviously-absurd zero.
    let path = dynamic_with_bat0("bat_on_table", 3);
    let err = VhdReader::open(&path)
        .err()
        .expect("an image whose BAT points at the BAT must be refused");
    assert!(matches!(err, img_vhd::Error::Corrupt(_)), "got {err:?}");
}

#[test]
fn a_bat_entry_at_the_first_legal_sector_is_accepted() {
    // Sector 4 is `align_up(BAT end, 512)` — the first byte a block may
    // occupy. The pair with the test above is the point: a bound wants
    // the last value it must refuse and the first it must accept, or a
    // bound one sector too strict passes just as quietly as one a sector
    // too loose.
    let path = dynamic_with_bat0("bat_first_legal", 4);
    VhdReader::open(&path).expect("a block at the first legal sector must open");
}

#[test]
fn a_bat_entry_past_the_end_of_the_image_is_refused_at_open() {
    let path = dynamic_with_bat0("bat_past_end", 0x00FF_FFFF);
    let err = VhdReader::open(&path)
        .err()
        .expect("an image whose BAT points past its own end must be refused");
    assert!(matches!(err, img_vhd::Error::Corrupt(_)), "got {err:?}");
}

#[test]
fn a_bat_entry_whose_block_reaches_the_trailing_footer_is_refused_at_open() {
    // The data area ends where the trailing footer begins, not at the
    // end of the file. Entry 6 puts the block at 3072, so it ends at
    // 3072 + 4608 == 7680, which is exactly `dev_size` — and its last
    // sector IS the footer. Measured against a bound of `dev_size`,
    // which is what this was before: the image opened, and reading
    // virtual sector 7 of block 0 returned
    //
    //     Ok(())  buf=[63, 6f, 6e, 65, 63, 74, 69, 78, ...]  "conectix"
    //
    // the VHD footer cookie, as the guest's file data. That is the
    // defect this walk exists to stop, arriving through the check meant
    // to stop it.
    let path = dynamic_with_bat0("bat_over_footer", 6);
    let err = VhdReader::open(&path)
        .err()
        .expect("a block whose last sector is the trailing footer must be refused");
    assert!(matches!(err, img_vhd::Error::Corrupt(_)), "got {err:?}");
}

#[test]
fn a_bat_entry_whose_block_ends_exactly_at_the_footer_is_accepted() {
    // Sector 5 is where `build_dynamic_vhd` really puts block 0:
    // 2560 + 4608 == 7168 == dev_size - 512, so the block ends exactly
    // where the footer begins. This is the last value the bound must
    // accept, and tightening it by one footer too many — the obvious way
    // to overshoot the correction above — would reject the last
    // legitimate block of every canonical image.
    let path = dynamic_with_bat0("bat_last_legal", 5);
    let r = VhdReader::open(&path).expect("a block ending at the footer must open");
    let mut buf = vec![0u8; 4096];
    r.read_at(0, &mut buf).unwrap();
    assert_eq!(
        buf,
        (0u8..=255u8).cycle().take(4096).collect::<Vec<u8>>(),
        "and it must still read"
    );
}

#[test]
fn two_bat_entries_naming_one_block_are_refused_at_open() {
    // Entry 1 is normally unallocated; pointing it at block 0 makes two
    // virtual blocks share one host block, so a write through either
    // silently changes the other.
    let path = tmp_path("bat_aliased");
    let block: Vec<u8> = (0u8..=255u8).cycle().take(4096).collect();
    build_dynamic_vhd(&path, &block, 0xFF);
    patch(&path, FIXTURE_BAT_OFFSET + 4, &5u32.to_be_bytes());

    let err = VhdReader::open(&path)
        .err()
        .expect("an image with two BAT entries at one address must be refused");
    assert!(matches!(err, img_vhd::Error::Corrupt(_)), "got {err:?}");
}

/// The canonical dynamic fixture with its BAT set to `entries` and its
/// trailing footer moved to `footer_off`, so the data area is as long as
/// the test needs. The old footer's sector is left behind as data.
fn dynamic_with_bat_and_footer_at(name: &str, entries: [u32; 2], footer_off: u64) -> TempPath {
    let path = tmp_path(name);
    let block: Vec<u8> = (0u8..=255u8).cycle().take(4096).collect();
    build_dynamic_vhd(&path, &block, 0xFF);
    let footer = read_tail(&path, FOOTER_SIZE);
    patch(&path, footer_off, &footer);
    patch(&path, FIXTURE_BAT_OFFSET, &entries[0].to_be_bytes());
    patch(&path, FIXTURE_BAT_OFFSET + 4, &entries[1].to_be_bytes());
    path
}

#[test]
fn two_bat_entries_whose_blocks_partially_overlap_are_refused_at_open() {
    // Each entry owns bitmap + block = 512 + 4096 = 4608 bytes, nine
    // sectors. Entries 4 and 5 are one sector apart: block 0 is
    // [2048, 6656) and block 1 is [2560, 7168), so block 1's bitmap is
    // block 0's first data sector and a write through either changes
    // the other. Both lie inside the data area, so only a comparison of
    // the extents -- not of the entries -- can see it. An equality scan
    // opened this image and served block 1's bitmap as block 0's data.
    let path = dynamic_with_bat_and_footer_at("bat_partial_overlap", [4, 5], 7168);
    let err = VhdReader::open(&path)
        .err()
        .expect("two BAT entries one sector apart alias each other's bytes and must be refused");
    assert!(matches!(err, img_vhd::Error::Corrupt(_)), "got {err:?}");
}

#[test]
fn two_bat_entries_exactly_one_block_apart_are_accepted() {
    // The boundary the overlap check must not cross: entries 4 and 13
    // are nine sectors apart, exactly one bitmap + block, which is how
    // this crate's own allocator packs blocks. The footer moves to
    // 13 * 512 + 4608 = 11264 so block 1 ends where it begins.
    let path = dynamic_with_bat_and_footer_at("bat_adjacent", [4, 13], 11264);
    VhdReader::open(&path).expect("blocks packed end to end must open");

    // And one sector closer is the first overlap.
    let path = dynamic_with_bat_and_footer_at("bat_adjacent_minus_one", [4, 12], 11264);
    let err = VhdReader::open(&path)
        .err()
        .expect("blocks eight sectors apart share a sector and must be refused");
    assert!(matches!(err, img_vhd::Error::Corrupt(_)), "got {err:?}");
}

/// A differencing child beside a real parent, with parent-locator 0 set
/// to `(code, space, length, offset)`. The child's layout is
/// `build_differencing_vhd`'s: header at 512, BAT at [1536, 1544), sector
/// 4 free, block 0 (bitmap + data) at [2560, 7168), trailing footer at
/// 7168. The payload text is written at `offset` only when `plant`, so a
/// locator over existing metadata leaves that metadata intact and the
/// image fails, if at all, for the overlap alone.
fn differencing_with_locator(
    name: &str,
    code: &[u8; 4],
    space: u32,
    length: u32,
    offset: u64,
    plant: bool,
) -> (TempPath, TempPath) {
    const LOCATOR0: u64 = 512 + 576;
    let parent = tmp_path(&format!("{name}_parent"));
    let mut p = File::create(&parent).unwrap();
    p.write_all(&[0xAB; 8 * 1024]).unwrap();
    p.write_all(&build_footer(DiskType::Fixed, u64::MAX, 8 * 1024))
        .unwrap();
    drop(p);
    let child = tmp_path(&format!("{name}_child"));
    build_differencing_vhd(&child, &parent, 0xFF, 0x11);

    let mut hdr = read_region(&child, 512, DYN_HEADER_SIZE);
    let at = (LOCATOR0 - 512) as usize;
    hdr[at..at + 4].copy_from_slice(code);
    hdr[at + 4..at + 8].copy_from_slice(&space.to_be_bytes());
    hdr[at + 8..at + 12].copy_from_slice(&length.to_be_bytes());
    hdr[at + 16..at + 24].copy_from_slice(&offset.to_be_bytes());
    hdr[36..40].fill(0);
    let cs = dyn_cs(&hdr);
    hdr[36..40].copy_from_slice(&cs.to_be_bytes());
    patch(&child, 512, &hdr);
    if plant {
        patch(
            &child,
            offset,
            b"LOCATOR-PAYLOAD-DO-NOT-SERVE-AS-GUEST-DATA",
        );
    }
    (child, parent)
}

#[test]
fn a_parent_locator_inside_a_block_is_refused_at_open() {
    // The payload sits in block 0's data at host 3072, so a guest read of
    // virtual 0 would return the locator bytes and a guest write there
    // would destroy the structure other tools use to find the parent.
    let (child, _parent) = differencing_with_locator("loc_in_block", b"W2ru", 512, 42, 3072, true);
    let err = VhdReader::open(&child)
        .err()
        .expect("a locator payload inside a block aliases guest data and must be refused");
    assert!(matches!(err, img_vhd::Error::Corrupt(_)), "got {err:?}");
}

#[test]
fn a_parent_locator_over_the_image_metadata_is_refused_at_open() {
    // Below data_start, or on the trailing footer, so a check against
    // blocks alone would miss every one of these. Nothing is planted:
    // the metadata stays intact, so only the overlap can refuse it.
    for (what, offset) in [
        ("the footer mirror", 0u64),
        ("the dynamic header", 1000),
        ("the BAT", 1536),
        ("the trailing footer", 7168),
    ] {
        let (child, _parent) = differencing_with_locator(
            &format!("loc_meta_{offset}"),
            b"W2ku",
            512,
            42,
            offset,
            false,
        );
        let err = VhdReader::open(&child)
            .err()
            .unwrap_or_else(|| panic!("a locator payload overlapping {what} must be refused"));
        assert!(
            matches!(err, img_vhd::Error::Corrupt(_)),
            "{what}: got {err:?}"
        );
    }
}

#[test]
fn a_parent_locator_between_the_bat_and_the_blocks_is_accepted() {
    // Sector 4 is free: after the BAT, before block 0. That is where a
    // real writer puts it. The extent is judged by platform_data_length,
    // so a space written in bytes (512) and one written in sectors (1)
    // are both accepted rather than one being read 512 times too large.
    for space in [512u32, 1] {
        let (child, _parent) =
            differencing_with_locator(&format!("loc_ok_{space}"), b"W2ru", space, 42, 2048, true);
        let r = VhdReader::open(&child).expect("a locator in free space must open");
        let mut buf = [0u8; 8];
        r.read_at(0, &mut buf).unwrap();
        assert_eq!(
            buf, [0x11; 8],
            "block 0 must still read as the child's data"
        );
    }
}

/// The canonical dynamic fixture with its last 512 bytes -- the trailing
/// footer -- zeroed, and optionally the mirror at offset 0 too.
fn dynamic_with_damaged_footer(name: &str, mirror_too: bool) -> (TempPath, Vec<u8>) {
    let path = tmp_path(name);
    let block: Vec<u8> = (0u8..=255u8).cycle().take(4096).collect();
    build_dynamic_vhd(&path, &block, 0xFF);
    let len = std::fs::metadata(&path).unwrap().len();
    patch(&path, len - FOOTER_SIZE as u64, &[0u8; FOOTER_SIZE]);
    if mirror_too {
        patch(&path, 0, &[0u8; FOOTER_SIZE]);
    }
    (path, block)
}

/// A dynamic VHD whose trailing footer is destroyed still opens from the
/// mirror at offset 0, which exists for exactly this -- a copy that stopped
/// short, or a failed write at the tail. The BAT, header and blocks are
/// untouched, and the reference tool opens the same shape.
#[test]
fn a_dynamic_image_with_a_damaged_trailing_footer_opens_from_the_mirror() {
    let (path, block) = dynamic_with_damaged_footer("footer_tail_zeroed", false);
    let r = VhdReader::open(&path)
        .expect("the footer mirror at offset 0 is intact, so the image must open");
    assert_eq!(r.disk_type(), DiskType::Dynamic);
    assert_eq!(r.virtual_size(), 8 * 1024, "the mirror's current_size");
    let mut buf = vec![0u8; 4096];
    r.read_at(0, &mut buf).unwrap();
    assert_eq!(buf, block, "block 0 must read through the recovered footer");
    assert!(
        r.footer_recovered_from_mirror(),
        "a recovered image must say so, or a caller cannot tell it from a healthy one"
    );
}

/// A copy that stopped exactly one footer short -- the file ends where
/// the last block does -- opens from the mirror too, rather than having
/// that block refused for running into a footer that is not there.
#[test]
fn a_dynamic_image_truncated_by_its_footer_opens_from_the_mirror() {
    let path = tmp_path("footer_truncated");
    let block: Vec<u8> = (0u8..=255u8).cycle().take(4096).collect();
    build_dynamic_vhd(&path, &block, 0xFF);
    let len = std::fs::metadata(&path).unwrap().len();
    std::fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .unwrap()
        .set_len(len - FOOTER_SIZE as u64)
        .unwrap();

    let r = VhdReader::open(&path)
        .expect("only the redundant trailing footer is gone, so the image must open");
    assert!(r.footer_recovered_from_mirror());
    let mut buf = vec![0u8; 4096];
    r.read_at(0, &mut buf).unwrap();
    assert_eq!(buf, block, "the last block must read in full");
}

/// Writing to a recovered, truncated image allocates after the last
/// block rather than over it, and leaves an image that opens normally.
#[test]
fn a_write_to_a_truncated_image_allocates_after_its_last_block() {
    let path = tmp_path("footer_truncated_rw");
    let block: Vec<u8> = (0u8..=255u8).cycle().take(4096).collect();
    build_dynamic_vhd(&path, &block, 0xFF);
    let len = std::fs::metadata(&path).unwrap().len();
    std::fs::OpenOptions::new()
        .write(true)
        .open(&path)
        .unwrap()
        .set_len(len - FOOTER_SIZE as u64)
        .unwrap();

    let r = VhdReader::open_rw(&path).unwrap();
    assert!(r.footer_recovered_from_mirror());
    r.write_at(4096, &[0xEE; 512]).unwrap();
    r.flush_writes().unwrap();
    drop(r);

    let r = VhdReader::open(&path).expect("the allocation wrote a trailing footer");
    assert!(!r.footer_recovered_from_mirror());
    let mut buf = vec![0u8; 8192];
    r.read_at(0, &mut buf).unwrap();
    assert_eq!(
        &buf[..4096],
        &block[..],
        "block 0 was overwritten by the allocation"
    );
    assert_eq!(&buf[4096..4608], &[0xEE; 512][..]);
}

/// When the tail does not parse and the mirror cannot even be read, the
/// error is the tail's: that is the footer the image was meant to have,
/// and a storage error at offset 0 would send the caller after the wrong
/// sector.
#[test]
fn an_unreadable_mirror_reports_the_trailing_footer_error() {
    struct NoSectorZero(fs_core::FileDevice);
    impl fs_core::BlockRead for NoSectorZero {
        fn read_at(&self, offset: u64, buf: &mut [u8]) -> fs_core::Result<()> {
            if offset == 0 {
                return Err(fs_core::Error::Custom("sector 0 is unreadable".into()));
            }
            self.0.read_at(offset, buf)
        }
        fn size_bytes(&self) -> u64 {
            fs_core::BlockRead::size_bytes(&self.0)
        }
    }
    impl fs_core::BlockDevice for NoSectorZero {
        fn set_len(&self, new_len: u64) -> fs_core::Result<()> {
            fs_core::BlockDevice::set_len(&self.0, new_len)
        }
        fn can_grow(&self) -> bool {
            fs_core::BlockDevice::can_grow(&self.0)
        }
    }

    let (path, _) = dynamic_with_damaged_footer("footer_mirror_unreadable", false);
    let dev = NoSectorZero(fs_core::FileDevice::open(&path).unwrap());
    let err = VhdReader::open_on_device(std::sync::Arc::new(dev))
        .err()
        .expect("no readable footer must be refused");
    assert!(matches!(err, img_vhd::Error::NotVhd), "got {err:?}");
}

/// A trailing footer damaged in place but still carrying its cookie is
/// known to be the footer's sector, so a BAT block that runs into it is
/// refused on the recovered image exactly as on a healthy one -- the
/// widened bound for a truncated file does not let footer bytes be
/// served as guest data.
#[test]
fn a_block_over_a_damaged_footer_that_kept_its_cookie_is_refused() {
    let path = tmp_path("footer_cookie_block_over");
    let block: Vec<u8> = (0u8..=255u8).cycle().take(4096).collect();
    build_dynamic_vhd(&path, &block, 0xFF);
    // Entry 6 puts block 0 at [3072, 7680): its last sector is the footer.
    patch(&path, FIXTURE_BAT_OFFSET, &6u32.to_be_bytes());
    let len = std::fs::metadata(&path).unwrap().len();
    // Break the trailing footer's checksum, keep its cookie.
    patch(
        &path,
        len - FOOTER_SIZE as u64 + 64,
        &[0xDE, 0xAD, 0xBE, 0xEF],
    );

    let err = VhdReader::open(&path)
        .err()
        .expect("a block whose last sector is the (damaged) footer must be refused");
    assert!(matches!(err, img_vhd::Error::Corrupt(_)), "got {err:?}");
}

/// With both copies gone there is nothing to recover from.
#[test]
fn a_dynamic_image_with_both_footers_damaged_is_refused() {
    let (path, _) = dynamic_with_damaged_footer("footer_both_zeroed", true);
    let err = VhdReader::open(&path)
        .err()
        .expect("no valid footer anywhere must be refused");
    assert!(matches!(err, img_vhd::Error::NotVhd), "got {err:?}");
}

/// Only a sparse footer is a mirror. A fixed image has none: its first
/// sector is guest data, and guest data that happens to look like a fixed
/// footer must not stand in for a damaged tail.
#[test]
fn a_fixed_footer_at_offset_0_does_not_stand_in_for_a_damaged_tail() {
    let path = tmp_path("footer_fixed_lookalike");
    let footer = build_footer(DiskType::Fixed, u64::MAX, 8 * 1024);
    let mut f = File::create(&path).unwrap();
    f.write_all(&footer).unwrap();
    f.write_all(&[0u8; 8 * 1024 - FOOTER_SIZE]).unwrap();
    f.write_all(&[0u8; FOOTER_SIZE]).unwrap();
    drop(f);
    let err = VhdReader::open(&path)
        .err()
        .expect("a fixed image with no trailing footer must be refused");
    assert!(matches!(err, img_vhd::Error::NotVhd), "got {err:?}");
}

#[test]
fn the_unmodified_fixture_still_opens_and_reads() {
    // The positive control for the four refusals above: the same
    // builder, untouched, must keep working.
    let path = tmp_path("bat_ok");
    let block: Vec<u8> = (0u8..=255u8).cycle().take(4096).collect();
    build_dynamic_vhd(&path, &block, 0xFF);
    let r = VhdReader::open(&path).unwrap();
    let mut buf = vec![0u8; 4096];
    r.read_at(0, &mut buf).unwrap();
    assert_eq!(buf, block);
    assert!(
        !r.footer_recovered_from_mirror(),
        "an intact trailing footer is the one used"
    );
}

/// Rebuild the all-sparse fixture with its trailing footer one byte past
/// the sector boundary, so the file is 3073 bytes long and its last 512
/// bytes are still a valid footer.
///
/// This is the shape the `open_*_on_device` entry points make reachable:
/// they accept any `BlockDevice`, so the device's length is not this
/// crate's to assume.
fn dynamic_with_unaligned_length(name: &str) -> TempPath {
    let path = tmp_path(name);
    build_dynamic_vhd_all_sparse(&path);
    let footer = read_tail(&path, FOOTER_SIZE);
    let mut f = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .unwrap();
    f.write_all_at(&footer, 512 * 5 + 1).unwrap();
    assert_eq!(std::fs::metadata(&path).unwrap().len(), 512 * 5 + 1 + 512);
    path
}

/// A sparse image whose length is not a multiple of 512 is refused,
/// because its blocks cannot sit where a BAT entry can name them.
///
/// Before this, the image opened, `write_at` returned `Ok(())`, and the
/// bytes it wrote were unreachable for ever: the block landed at 2561,
/// the BAT recorded 2561 / 512 == 5, and the reader went to 2560.
#[test]
fn a_sparse_image_whose_length_is_not_a_multiple_of_512_is_refused() {
    let path = dynamic_with_unaligned_length("unaligned_len");
    let err = VhdReader::open(&path)
        .err()
        .expect("an off-grid sparse image must be refused");
    assert!(matches!(err, img_vhd::Error::Corrupt(_)), "got {err:?}");

    let err = VhdReader::open_rw(&path)
        .err()
        .expect("and refused for writing too");
    assert!(matches!(err, img_vhd::Error::Corrupt(_)), "got {err:?}");
}

/// The positive control: the same fixture at its natural length still
/// opens, allocates on first write, and reads the bytes back.
#[test]
fn an_aligned_sparse_image_still_allocates_and_reads_back() {
    let path = tmp_path("aligned_len");
    build_dynamic_vhd_all_sparse(&path);
    let payload = [0xABu8; 16];
    {
        let r = VhdReader::open_rw(&path).unwrap();
        r.write_at(0, &payload).unwrap();
        r.flush_writes().unwrap();
    }
    let r = VhdReader::open(&path).unwrap();
    let mut buf = [0u8; 16];
    r.read_at(0, &mut buf).unwrap();
    assert_eq!(buf, payload);
}

/// A partial-sector write into a block somebody else allocated must not
/// publish the rest of the sector.
///
/// The fixture is the case the format allows and this crate did not
/// handle: block 0 is allocated, its bitmap is all clear — so every
/// sector reads as zero — and its data area holds `0xEE`, because the
/// format leaves the bytes under a clear bit undefined and a writer is
/// free to leave anything there.
#[test]
fn a_partial_sector_write_publishes_only_what_was_written() {
    let path = tmp_path("partial_sector");
    build_dynamic_vhd(&path, &[0xEEu8; 4096], 0x00);

    // Before anything is written, the block reads as zeros.
    {
        let r = VhdReader::open(&path).unwrap();
        let mut buf = vec![0u8; 512];
        r.read_at(0, &mut buf).unwrap();
        assert!(
            buf.iter().all(|&b| b == 0),
            "an all-clear bitmap must read as zeros, got {:02x?}",
            &buf[..8]
        );
    }

    {
        let r = VhdReader::open_rw(&path).unwrap();
        r.write_at(100, &[0xABu8; 16]).unwrap();
        r.flush_writes().unwrap();
    }

    let r = VhdReader::open(&path).unwrap();
    let mut buf = vec![0u8; 512];
    r.read_at(0, &mut buf).unwrap();

    assert_eq!(&buf[100..116], &[0xABu8; 16], "the payload did not land");
    let stray: Vec<usize> = (0..512)
        .filter(|&i| !(100..116).contains(&i) && buf[i] != 0)
        .collect();
    assert!(
        stray.is_empty(),
        "{} bytes the caller never wrote were published; first at {:?}",
        stray.len(),
        &stray[..stray.len().min(8)]
    );
}

/// A write that starts mid-sector and ends mid-sector two sectors later
/// leaves both partial ends undefined-free, and does not disturb the
/// sector between them, which the payload covers in full.
#[test]
fn a_write_spanning_three_sectors_publishes_only_what_was_written() {
    let path = tmp_path("partial_span");
    build_dynamic_vhd(&path, &[0xEEu8; 4096], 0x00);

    let start = 512 + 300u64; // mid-sector 1
    let len = 512 + 400usize; // through sector 2, ending mid-sector 3
    {
        let r = VhdReader::open_rw(&path).unwrap();
        r.write_at(start, &vec![0xCDu8; len]).unwrap();
        r.flush_writes().unwrap();
    }

    let r = VhdReader::open(&path).unwrap();
    let mut buf = vec![0u8; 4 * 512];
    r.read_at(0, &mut buf).unwrap();

    let s = start as usize;
    assert_eq!(&buf[s..s + len], &vec![0xCDu8; len][..]);
    let stray: Vec<usize> = (0..buf.len())
        .filter(|&i| !(s..s + len).contains(&i) && buf[i] != 0)
        .collect();
    assert!(
        stray.is_empty(),
        "{} bytes the caller never wrote were published; first at {:?}",
        stray.len(),
        &stray[..stray.len().min(8)]
    );
}

/// Build a differencing child that names `parent_path` and declares
/// `parent_unique_id`.
fn build_differencing_vhd_claiming(
    child_path: &Path,
    parent_path: &Path,
    parent_unique_id: [u8; 16],
) {
    let name = parent_path
        .file_name()
        .unwrap()
        .to_string_lossy()
        .into_owned();
    build_differencing_vhd_named(child_path, &name, parent_unique_id);
}

/// As above, with the parent name written into the header verbatim.
///
/// The name is 512 bytes of UTF-16 chosen by whoever wrote the image,
/// so a test of what the reader accepts has to be able to write one
/// that no sane tool would.
fn build_differencing_vhd_named(
    child_path: &Path,
    parent_name_text: &str,
    parent_unique_id: [u8; 16],
) {
    const SECTOR: u64 = 512;
    const DYN_HEADER_OFF: u64 = SECTOR;
    const BAT_OFF: u64 = SECTOR * 3;
    const BLOCK_SIZE: u32 = 4096;
    const VIRT_SIZE: u64 = 8 * 1024;

    let footer = build_footer(DiskType::Differencing, DYN_HEADER_OFF, VIRT_SIZE);

    let mut hdr = [0u8; DYN_HEADER_SIZE];
    hdr[0..8].copy_from_slice(DYN_HEADER_COOKIE);
    hdr[8..16].copy_from_slice(&u64::MAX.to_be_bytes());
    hdr[16..24].copy_from_slice(&BAT_OFF.to_be_bytes());
    hdr[24..28].copy_from_slice(&0x0001_0000u32.to_be_bytes());
    hdr[28..32].copy_from_slice(&2u32.to_be_bytes());
    hdr[32..36].copy_from_slice(&BLOCK_SIZE.to_be_bytes());
    hdr[40..56].copy_from_slice(&parent_unique_id);
    for (i, c) in parent_name_text.encode_utf16().enumerate() {
        if i * 2 + 2 > 512 {
            break;
        }
        hdr[64 + i * 2..64 + i * 2 + 2].copy_from_slice(&c.to_be_bytes());
    }
    let cs = dyn_cs(&hdr);
    hdr[36..40].copy_from_slice(&cs.to_be_bytes());

    // BAT: both blocks unallocated, so every byte comes from the parent
    // — which is what makes the parent's identity the whole answer.
    let mut bat = [0u8; 512];
    bat[0..4].copy_from_slice(&BAT_UNALLOCATED.to_be_bytes());
    bat[4..8].copy_from_slice(&BAT_UNALLOCATED.to_be_bytes());

    let end_of_data = BAT_OFF + 512;
    let mut f = File::create(child_path).unwrap();
    f.set_len(end_of_data + FOOTER_SIZE as u64).unwrap();
    f.write_all_at(&footer, 0).unwrap();
    f.write_all_at(&hdr, DYN_HEADER_OFF).unwrap();
    f.write_all_at(&bat, BAT_OFF).unwrap();
    f.write_all_at(&footer, end_of_data).unwrap();
}

/// A parent whose `unique_id` and contents are given.
fn build_fixed_parent(path: &Path, unique_id: [u8; 16], fill: u8) {
    const VIRT_SIZE: u64 = 8 * 1024;
    let mut f = File::create(path).unwrap();
    f.write_all(&vec![fill; VIRT_SIZE as usize]).unwrap();
    let footer = build_footer_with_id(DiskType::Fixed, u64::MAX, VIRT_SIZE, unique_id);
    f.write_all(&footer).unwrap();
}

/// A child must not accept a parent that is not the one it names.
///
/// Resolution is by name, so any file at that path that parses as a VHD
/// was taken. A differencing image is a delta — the child holds only
/// the sectors it changed — so bolting it onto a different parent
/// produces a disk that is internally consistent, opens without
/// complaint, and is wrong, with no checksum over the composite for
/// anything downstream to catch.
///
/// Before this: `read Ok(()) first8=[bb, bb, bb, bb, bb, bb, bb, bb]`,
/// the wrong parent's bytes served as the child's.
#[test]
fn a_parent_that_is_not_the_one_the_child_names_is_refused() {
    let parent = tmp_path("identity_wrong_parent");
    build_fixed_parent(&parent, [0x22; 16], 0xBB);

    let child = tmp_path("identity_wrong_child");
    build_differencing_vhd_claiming(&child, &parent, [0x11; 16]);

    let err = VhdReader::open(&child)
        .err()
        .expect("a parent whose unique_id does not match must be refused");
    match err {
        img_vhd::Error::ParentNotFound(m) => {
            assert!(
                m.contains("22222222"),
                "the message must name what it found: {m}"
            );
            assert!(m.contains("11111111"), "and what the child asked for: {m}");
        }
        other => panic!("expected ParentNotFound, got {other:?}"),
    }
}

/// Two ids that differ in exactly one byte are still different ids, and
/// there is a case at each end.
///
/// One minimal difference discriminates only at its own position. The
/// pair in the test above differ in every byte, so a comparison looking
/// at only `unique_id[0]` refuses them and passes; a pair differing
/// only in byte 15 catches that, and a comparison looking at only
/// `unique_id[15]` then passes instead. Any comparison examining a
/// strict subset of the bytes misses one end or the other, so both ends
/// are needed to close the class.
///
/// A GUID's bytes are not ordered by significance, so two real ids
/// agreeing in fifteen of sixteen positions is realistic rather than
/// contrived — at either end.
#[test]
fn a_parent_id_differing_in_one_byte_at_either_end_is_still_a_different_parent() {
    for at in [0usize, 15] {
        let mut theirs = [0x22u8; 16];
        let mut ours = [0x22u8; 16];
        theirs[at] = 0xFE;
        ours[at] = 0xFF;

        let parent = tmp_path(&format!("identity_byte{at}_parent"));
        build_fixed_parent(&parent, theirs, 0xBB);

        let child = tmp_path(&format!("identity_byte{at}_child"));
        build_differencing_vhd_claiming(&child, &parent, ours);

        assert!(
            matches!(
                VhdReader::open(&child),
                Err(img_vhd::Error::ParentNotFound(_))
            ),
            "a difference in byte {at} is still a different parent"
        );
    }
}

/// The positive control: the right parent still opens, and the child
/// still reads through to it.
///
/// Without this, refusing every parent would pass the test above. The
/// child here has both blocks unallocated, so every byte it serves
/// comes from the parent — which is what makes the parent's identity
/// the whole answer rather than a detail.
#[test]
fn a_parent_whose_unique_id_matches_is_accepted_and_read_through() {
    let parent = tmp_path("identity_right_parent");
    build_fixed_parent(&parent, [0x22; 16], 0xBB);

    let child = tmp_path("identity_right_child");
    build_differencing_vhd_claiming(&child, &parent, [0x22; 16]);

    let r = VhdReader::open(&child).expect("the named parent must be accepted");
    assert!(r.has_parent());
    let mut buf = vec![0u8; 512];
    r.read_at(0, &mut buf).unwrap();
    assert!(
        buf.iter().all(|&b| b == 0xBB),
        "every byte comes from the parent"
    );
}

// ---------------------------------------------------------------------------
// Where a parent may be
// ---------------------------------------------------------------------------

/// An absolute parent name is refused, though the file it names is
/// there and would open.
///
/// `Path::join` with an absolute path replaces the base rather than
/// extending it, so `child_dir.join("/tmp/x.vhd")` is `/tmp/x.vhd`.
/// Opening an image therefore made this process open, read and serve
/// the contents of any file the image named that parses as a VHD.
///
/// The parent here is real, matches the child's `parent_unique_id`, and
/// would be accepted if it were a sibling — so the refusal is about
/// where it is and nothing else, which is what makes this test about
/// containment rather than about identity.
#[test]
fn an_absolute_parent_name_is_refused_though_the_file_is_there() {
    let parent = tmp_path("escape_absolute_parent");
    build_fixed_parent(&parent, [0x22u8; 16], 0xBB);

    // The child lives somewhere else entirely, and names the parent by
    // its full path.
    let child = tmp_path("escape_absolute_child");
    let absolute = parent.to_string_lossy().into_owned();
    // Asked of the path rather than of its first character: on Windows
    // an absolute path starts with a drive letter, and `starts_with('/')`
    // is a Unix-shaped assumption that failed there while the behaviour
    // under test was fine. What the assertion is for is that the
    // fixture really is naming an absolute path, so the refusal below
    // is about being one.
    assert!(
        Path::new(&absolute).is_absolute(),
        "the fixture's path is not absolute, so this test proves nothing: {absolute}"
    );
    build_differencing_vhd_named(&child, &absolute, [0x22u8; 16]);

    match VhdReader::open(&child) {
        Err(img_vhd::Error::ParentNotFound(m)) => assert!(
            m.contains("path rather than a file name"),
            "refused, but not for being a path: {m}"
        ),
        Ok(_) => panic!("an absolute parent name opened the file it named"),
        Err(e) => panic!("an absolute parent name gave {e:?}"),
    }
}

/// A parent name that climbs out of the child's directory is refused.
///
/// `..` was not filtered, so a name could reach anywhere the process
/// could read. The parent is planted where the name points, so the test
/// fails if the name is followed.
#[test]
fn a_parent_name_that_climbs_out_of_the_directory_is_refused() {
    let parent = tmp_path("escape_climb_parent");
    build_fixed_parent(&parent, [0x22u8; 16], 0xBB);

    let child = tmp_path("escape_climb_child");
    let name = format!(
        "../{}/{}",
        parent
            .parent()
            .unwrap()
            .file_name()
            .unwrap()
            .to_string_lossy(),
        parent.file_name().unwrap().to_string_lossy()
    );
    build_differencing_vhd_named(&child, &name, [0x22u8; 16]);

    match VhdReader::open(&child) {
        Err(img_vhd::Error::ParentNotFound(m)) => assert!(
            m.contains("path rather than a file name"),
            "refused, but not for being a path: {m}"
        ),
        Ok(_) => panic!("a climbing parent name opened the file it named"),
        Err(e) => panic!("a climbing parent name gave {e:?}"),
    }
}

/// A Windows-spelled path is a path here too.
///
/// An image written by a Windows tool spells its paths with `\`, which
/// on this host is an ordinary character in a file name. Refusing only
/// `/` would let `..\..\elsewhere\base.vhd` through as a single
/// strange-looking sibling — which would not resolve, but would also
/// not say why, and would resolve on a host where `\` separates.
#[test]
fn a_windows_spelled_parent_path_is_refused_as_a_path() {
    let child = tmp_path("escape_backslash_child");
    build_differencing_vhd_named(&child, "..\\elsewhere\\base.vhd", [0x22u8; 16]);

    match VhdReader::open(&child) {
        Err(img_vhd::Error::ParentNotFound(m)) => assert!(
            m.contains("path rather than a file name"),
            "refused, but not for being a path: {m}"
        ),
        Ok(_) => panic!("a backslash parent name opened the file it named"),
        Err(e) => panic!("a backslash parent name gave {e:?}"),
    }
}

/// A drive-letter name is a path as well.
#[test]
fn a_drive_letter_parent_name_is_refused_as_a_path() {
    let child = tmp_path("escape_drive_child");
    build_differencing_vhd_named(&child, "C:base.vhd", [0x22u8; 16]);

    match VhdReader::open(&child) {
        Err(img_vhd::Error::ParentNotFound(m)) => assert!(
            m.contains("path rather than a file name"),
            "refused, but not for being a path: {m}"
        ),
        Ok(_) => panic!("a drive-letter parent name opened the file it named"),
        Err(e) => panic!("a drive-letter parent name gave {e:?}"),
    }
}

/// The refusal is about the name, not about parents: a plain file name
/// beside the child still opens and still reads through.
///
/// Without this the whole set above is satisfied by a reader that
/// refuses every differencing image, which would be a worse driver than
/// the one with the defect.
#[test]
fn a_plain_parent_name_beside_the_child_still_opens() {
    let parent = tmp_path("contained_parent");
    build_fixed_parent(&parent, [0x22u8; 16], 0xBB);

    let child = tmp_path("contained_child");
    let name = parent.file_name().unwrap().to_string_lossy().into_owned();
    build_differencing_vhd_named(&child, &name, [0x22u8; 16]);

    let r = VhdReader::open(&child).expect("a sibling parent is where a parent may be");
    let mut buf = [0u8; 8];
    r.read_at(0, &mut buf).unwrap();
    assert_eq!(buf, [0xBB; 8], "the parent's bytes did not come through");
}

/// A parent that exists only in the process's working directory is not
/// found.
///
/// The old resolution had a third route out of the child's directory,
/// beside the absolute name and the `..` climb: when the join produced
/// nothing, it fell back to `PathBuf::from(parent_name)`, which
/// resolves against the CWD. A filtered name is exactly a bare file
/// name, which is what that fallback takes — so the filter does not
/// make the fallback dead, and removing it is a second behaviour
/// change that needs its own test.
///
/// Without it, the same image opens different files depending on where
/// the caller happens to be standing, which is not something an image
/// reader should be sensitive to.
///
/// The parent is planted in the working directory rather than beside
/// the child, and the child names it plainly. Cargo runs an
/// integration test with the crate root as the working directory, so
/// this needs no `set_current_dir` — which would be unsafe here in any
/// case, the working directory being process-global while the harness
/// threads.
#[test]
fn a_parent_only_in_the_working_directory_is_not_found() {
    // In the working directory, not the temp directory: the point is
    // that it is somewhere tmp_path is not. Unique per process and per
    // test so a concurrent run in the same checkout cannot delete it
    // mid-test, and removed on drop so a panic cannot leave it behind.
    let in_cwd = cwd_path_with("vhd_cwd_only_parent", "fixture", "vhd");
    let name = in_cwd
        .file_name()
        .and_then(|n| n.to_str())
        .expect("a unicode file name");
    build_fixed_parent(&in_cwd, [0x22u8; 16], 0xBB);

    let child = tmp_path("cwd_fallback_child");
    build_differencing_vhd_named(&child, name, [0x22u8; 16]);

    // Without the parent actually in the working directory this test
    // passes whatever the resolver does, so a missing fixture must be a
    // failure rather than a vacuous green.
    assert!(
        in_cwd.exists(),
        "the working-directory parent {} is gone before the open, so a \
         refusal here would prove nothing",
        in_cwd.display()
    );
    let opened = VhdReader::open(&child);

    match opened {
        Err(img_vhd::Error::ParentNotFound(m)) => assert!(
            m.contains("beside the child"),
            "refused, but not for the parent's absence beside the child: {m}"
        ),
        Ok(_) => panic!(
            "a parent in the working directory was opened, so the same image \
             reads different files depending on where the caller stands"
        ),
        Err(e) => panic!("a working-directory parent gave {e:?}"),
    }
}

/// The working-directory fixture above is removed even when its test
/// panics, and two of them never share a name.
///
/// It used to be a fixed name with a `remove_file` after the open, so a
/// panic in a builder or in `open` left it in the repository, and two
/// concurrent runs in one checkout deleted each other's fixture — which
/// turned that test into a green that proved nothing.
#[test]
fn a_working_directory_fixture_is_unique_and_removed_on_panic() {
    let first = cwd_path_with("vhd_cwd_guard", "probe", "vhd");
    let second = cwd_path_with("vhd_cwd_guard", "probe", "vhd");
    assert_ne!(
        first.to_path_buf(),
        second.to_path_buf(),
        "two working-directory fixtures share a path"
    );
    assert_eq!(
        first.parent(),
        Some(std::env::current_dir().unwrap().as_path()),
        "the fixture is not in the working directory"
    );
    drop(second);

    let planted = first.to_path_buf();
    let unwound = std::panic::catch_unwind(move || {
        let guard = first;
        std::fs::write(&*guard, b"planted").unwrap();
        assert!(guard.exists());
        panic!("a builder panicked after planting the fixture");
    });
    assert!(unwound.is_err(), "the probe did not panic");
    assert!(
        !planted.exists(),
        "{} was left behind by a panicking test",
        planted.display()
    );
}

// ---------------------------------------------------------------------------
// A failed allocation keeps the trailing footer (#54)
// ---------------------------------------------------------------------------

/// A file device that refuses chosen writes, optionally after letting
/// part of the buffer land -- a short write, which is what ENOSPC part
/// way through a large write looks like.
struct FailingWrites {
    inner: fs_core::FileDevice,
    /// `(offset, len)` of a write to refuse, and how many of its leading
    /// bytes still reach the file first.
    refuse: Box<dyn Fn(u64, usize) -> Option<usize> + Send + Sync>,
}

impl fs_core::BlockRead for FailingWrites {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> fs_core::Result<()> {
        self.inner.read_at(offset, buf)
    }
    fn size_bytes(&self) -> u64 {
        fs_core::BlockRead::size_bytes(&self.inner)
    }
}

impl fs_core::BlockDevice for FailingWrites {
    fn write_at(&self, offset: u64, buf: &[u8]) -> fs_core::Result<()> {
        if let Some(landed) = (self.refuse)(offset, buf.len()) {
            if landed > 0 {
                fs_core::BlockDevice::write_at(&self.inner, offset, &buf[..landed])?;
            }
            return Err(fs_core::Error::Custom("no space left on device".into()));
        }
        fs_core::BlockDevice::write_at(&self.inner, offset, buf)
    }
    fn flush(&self) -> fs_core::Result<()> {
        fs_core::BlockDevice::flush(&self.inner)
    }
    fn is_writable(&self) -> bool {
        true
    }
    /// FORWARDED, BECAUSE THE DEFAULT WOULD REFUSE. This double exists
    /// to fail a chosen *write*; a `set_len` left to the trait default
    /// returns `Err(ReadOnly)` and the allocation never reaches the
    /// write the case is about, so every injected failure would be
    /// reported at the wrong step.
    fn set_len(&self, new_len: u64) -> fs_core::Result<()> {
        fs_core::BlockDevice::set_len(&self.inner, new_len)
    }
    fn can_grow(&self) -> bool {
        fs_core::BlockDevice::can_grow(&self.inner)
    }
}

/// The first allocation lands exactly on the trailing footer, and the
/// footer used to be rewritten only as the last step: a write that
/// failed anywhere after the zeroing began left a file with no footer,
/// and before open learned to fall back to the offset-0 mirror, a file
/// this reader refused to open at all (#54).
#[test]
fn a_first_allocation_that_fails_part_way_leaves_an_image_that_opens() {
    let block_start = SPARSE_FIXTURE_END_OF_DATA;
    type Refusal = Box<dyn Fn(u64, usize) -> Option<usize> + Send + Sync>;
    let cases: [(&str, Refusal); 2] = [
        (
            "a short write while zeroing the new block",
            Box::new(move |off, len| (off == block_start && len > 512).then_some(len - 512)),
        ),
        (
            "the BAT entry write",
            Box::new(|_, len| (len == 4).then_some(0)),
        ),
    ];
    for (what, refuse) in cases {
        let path = tmp_path("alloc_fails_keeps_footer");
        build_dynamic_vhd_all_sparse(&path);
        {
            let dev = FailingWrites {
                inner: fs_core::FileDevice::open_rw(&path).unwrap(),
                refuse,
            };
            let r = VhdReader::open_rw_on_device(Arc::new(dev)).unwrap();
            assert!(
                r.write_at(0, &[0xAB; 16]).is_err(),
                "{what}: the injected failure did not reach the caller"
            );
        }
        // The trailing copy, not just "it opens": open now falls back to
        // the offset-0 mirror, which would hide a footer this lost.
        let tail = read_tail(&path, FOOTER_SIZE);
        assert_eq!(
            &tail[..8],
            FOOTER_COOKIE,
            "{what}: the file no longer ends in a footer (len {})",
            std::fs::metadata(&*path).unwrap().len()
        );
        let r = VhdReader::open(&path)
            .unwrap_or_else(|e| panic!("{what}: the image no longer opens: {e:?}"));
        let mut buf = [0xFFu8; 16];
        r.read_at(0, &mut buf).unwrap();
        assert_eq!(
            buf, [0u8; 16],
            "{what}: an unpublished block became readable"
        );
    }
}

/// A short write of the footer's new copy is written again, whole.
///
/// The copy extends the file, and a write that lands part of it -- ENOSPC
/// mid-sector, say -- left the file ending at 7268 bytes: mid-sector, with
/// no footer at its end. A block device cannot be truncated, so the repair
/// is one more complete write over the same range, which here succeeds.
#[test]
fn a_short_write_of_the_new_footer_is_written_again_whole() {
    let path = tmp_path("alloc_short_footer");
    build_dynamic_vhd_all_sparse(&path);
    let footer_at = SPARSE_FIXTURE_END_OF_DATA + SPARSE_FIXTURE_BLOCK_TOTAL;
    let shorted = std::sync::atomic::AtomicBool::new(false);
    {
        let dev = FailingWrites {
            inner: fs_core::FileDevice::open_rw(&path).unwrap(),
            refuse: Box::new(move |off, len| {
                (off == footer_at
                    && len == FOOTER_SIZE
                    && !shorted.swap(true, std::sync::atomic::Ordering::SeqCst))
                .then_some(100)
            }),
        };
        let r = VhdReader::open_rw_on_device(Arc::new(dev)).unwrap();
        r.write_at(0, &[0xAB; 16])
            .expect("the retried footer lets the write finish");
    }
    assert_eq!(
        std::fs::metadata(&*path).unwrap().len(),
        file_len_after_allocations(1),
        "the file ends mid-sector"
    );
    assert_eq!(&read_tail(&path, FOOTER_SIZE)[..8], FOOTER_COOKIE);
    let r = VhdReader::open(&path).unwrap();
    let mut buf = [0u8; 16];
    r.read_at(0, &mut buf).unwrap();
    assert_eq!(buf, [0xAB; 16]);
}

/// A fixed image has only its trailing footer, and a partial failed write
/// of the new saved_state footer is written again whole.
#[test]
fn a_failed_fixed_saved_state_write_is_repaired_and_opens() {
    let path = tmp_path("set_fixed_fail");
    {
        let r = VhdReader::create_fixed(&path, 1 << 20).unwrap();
        r.flush_writes().unwrap();
    }
    let footer_at = std::fs::metadata(&*path).unwrap().len() - FOOTER_SIZE as u64;
    let shorted = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = Arc::clone(&shorted);
    {
        let dev = FailingWrites {
            inner: fs_core::FileDevice::open_rw(&path).unwrap(),
            refuse: Box::new(move |off, len| {
                (off == footer_at
                    && len == FOOTER_SIZE
                    && !flag.swap(true, std::sync::atomic::Ordering::SeqCst))
                .then_some(100)
            }),
        };
        let mut r = VhdReader::open_rw_on_device(Arc::new(dev)).unwrap();
        r.set_saved_state(true)
            .expect("the retried footer write finishes on a fixed image");
    }
    assert!(shorted.load(std::sync::atomic::Ordering::SeqCst));
    let r = VhdReader::open(&path).expect("the repaired fixed image opens");
    assert_eq!(r.footer_bytes()[84], 1);
}

/// A dynamic image's two footer copies survive a persistent failure on
/// either slot: the copy not being written is a valid footer the reader
/// opens from, and the guest bytes are untouched.
#[test]
fn a_failed_dynamic_saved_state_write_leaves_one_valid_footer_to_open() {
    for fail_at_zero in [false, true] {
        let path = tmp_path(if fail_at_zero {
            "set_dynamic_mirror_fail"
        } else {
            "set_dynamic_tail_fail"
        });
        build_dynamic_vhd_all_sparse(&path);
        let footer_at = std::fs::metadata(&*path).unwrap().len() - FOOTER_SIZE as u64;
        let failing = if fail_at_zero { 0 } else { footer_at };
        {
            let dev = FailingWrites {
                inner: fs_core::FileDevice::open_rw(&path).unwrap(),
                refuse: Box::new(move |off, len| {
                    (off == failing && len == FOOTER_SIZE).then_some(100)
                }),
            };
            let mut r = VhdReader::open_rw_on_device(Arc::new(dev)).unwrap();
            assert!(
                r.set_saved_state(true).is_err(),
                "a persistent footer write failure did not reach the caller"
            );
        }
        let r = VhdReader::open(&path).unwrap_or_else(|e| {
            panic!("fail at zero {fail_at_zero}: image no longer opens: {e:?}")
        });
        assert_eq!(
            r.footer_bytes()[84],
            u8::from(fail_at_zero),
            "fail at zero {fail_at_zero}: the surviving copy is not the expected one"
        );
    }
}

/// The one allocation `bat_entry_for` refuses outright: a block at host
/// offset `2^41 - 512` would need the BAT's "absent" value. The refusal
/// came after the block range -- which begins at the footer -- had been
/// zeroed, so a refused write destroyed the image (#54). A sparse 2 TiB
/// file; unix only, where `set_len` does not allocate it.
#[cfg(unix)]
#[test]
fn an_allocation_refused_by_its_bat_entry_does_not_touch_the_image() {
    let path = tmp_path("alloc_refused_keeps_footer");
    let end_of_data = (1u64 << 41) - 512;
    build_dynamic_vhd_all_sparse_ending_at(&path, end_of_data);
    let before = std::fs::metadata(&*path).unwrap().len();
    {
        let r = VhdReader::open_rw(&path).unwrap();
        let err = r
            .write_at(0, &[0xAB; 16])
            .expect_err("the sentinel offset is refused");
        assert!(format!("{err:?}").contains("absent"), "got {err:?}");
    }
    assert_eq!(
        std::fs::metadata(&*path).unwrap().len(),
        before,
        "a refused allocation changed the file's length"
    );
    VhdReader::open(&path).expect("a refused write must leave the image openable");
}

// ---------------------------------------------------------------------------
// An allocation asks for the room before it writes (#99)
// ---------------------------------------------------------------------------

/// Records every `set_len`, and every `write_at` that was outside the
/// device when it was issued, before forwarding both.
///
/// The second list is what makes this more than a call counter: the
/// contract is not "`set_len` was called" but "no write ever ran off the
/// end", and only the device can say whether a given write was inside
/// it at the moment it arrived.
struct RecordsGrowth {
    inner: fs_core::FileDevice,
    set_lens: std::sync::Mutex<Vec<u64>>,
    writes_past_the_end: std::sync::Mutex<Vec<(u64, usize, u64)>>,
}

impl fs_core::BlockRead for RecordsGrowth {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> fs_core::Result<()> {
        self.inner.read_at(offset, buf)
    }
    fn size_bytes(&self) -> u64 {
        fs_core::BlockRead::size_bytes(&self.inner)
    }
}

impl fs_core::BlockDevice for RecordsGrowth {
    fn write_at(&self, offset: u64, buf: &[u8]) -> fs_core::Result<()> {
        let size = fs_core::BlockRead::size_bytes(&self.inner);
        if offset + buf.len() as u64 > size {
            self.writes_past_the_end
                .lock()
                .unwrap()
                .push((offset, buf.len(), size));
        }
        fs_core::BlockDevice::write_at(&self.inner, offset, buf)
    }
    fn flush(&self) -> fs_core::Result<()> {
        fs_core::BlockDevice::flush(&self.inner)
    }
    fn is_writable(&self) -> bool {
        fs_core::BlockDevice::is_writable(&self.inner)
    }
    fn set_len(&self, new_len: u64) -> fs_core::Result<()> {
        self.set_lens.lock().unwrap().push(new_len);
        fs_core::BlockDevice::set_len(&self.inner, new_len)
    }
    fn can_grow(&self) -> bool {
        fs_core::BlockDevice::can_grow(&self.inner)
    }
}

/// ONE GROW PER ALLOCATION, AND IT REACHES THE END OF THE NEW FOOTER.
///
/// The length asked for is not the end of the write that prompted it.
/// An allocation begins at the old trailing footer and the write that
/// used to extend the file -- the footer's new copy -- lands a whole
/// block further on, so the refusal this replaces reported a *gap*:
/// `OutOfBounds { offset: 7168, len: 512, size: 3072 }`. Growing to the
/// end of that write alone would leave the block between the two
/// unreachable, and every read of it short.
///
/// So the number is pinned, not merely the call: block start + bitmap +
/// block + footer, which is what `file_len_after_allocations` already
/// says the file must end up being.
#[test]
fn an_allocation_grows_the_device_once_to_the_end_of_the_new_footer() {
    let path = tmp_path("alloc_grows_to_footer_end");
    build_dynamic_vhd_all_sparse(&path);

    let dev = Arc::new(RecordsGrowth {
        inner: fs_core::FileDevice::open_rw(&path).unwrap(),
        set_lens: std::sync::Mutex::new(Vec::new()),
        writes_past_the_end: std::sync::Mutex::new(Vec::new()),
    });
    let r = VhdReader::open_rw_on_device(dev.clone()).unwrap();
    r.write_at(0, &[0xAB; 16]).unwrap();
    r.flush_writes().unwrap();

    assert_eq!(
        *dev.set_lens.lock().unwrap(),
        vec![file_len_after_allocations(1)],
        "one allocation must ask for the room once, up to the new footer's end"
    );
    assert!(
        dev.writes_past_the_end.lock().unwrap().is_empty(),
        "an allocation still wrote past the device's end: {:?}",
        dev.writes_past_the_end.lock().unwrap()
    );

    // A second write into the block just allocated needs no more room.
    r.write_at(32, &[0xCD; 16]).unwrap();
    assert_eq!(
        dev.set_lens.lock().unwrap().len(),
        1,
        "writing inside an allocated block asked the device to grow again"
    );
}

/// A device that will not grow gets a refusal, not a half-written image.
///
/// `can_grow` is `false` and `set_len` refuses -- a block device node, a
/// fixed-length slice -- and the allocation is the first thing in the
/// function, before the footer is rewritten and before anything is
/// zeroed. So the file must come back byte-identical, which is a
/// stronger statement than "it still opens".
#[test]
fn an_allocation_onto_a_device_that_cannot_grow_leaves_the_image_untouched() {
    struct NeverGrows(fs_core::FileDevice);
    impl fs_core::BlockRead for NeverGrows {
        fn read_at(&self, offset: u64, buf: &mut [u8]) -> fs_core::Result<()> {
            self.0.read_at(offset, buf)
        }
        fn size_bytes(&self) -> u64 {
            fs_core::BlockRead::size_bytes(&self.0)
        }
    }
    impl fs_core::BlockDevice for NeverGrows {
        fn write_at(&self, offset: u64, buf: &[u8]) -> fs_core::Result<()> {
            fs_core::BlockDevice::write_at(&self.0, offset, buf)
        }
        fn flush(&self) -> fs_core::Result<()> {
            fs_core::BlockDevice::flush(&self.0)
        }
        fn is_writable(&self) -> bool {
            true
        }
        // `set_len` and `can_grow` are left to the trait defaults on
        // purpose: `Err(ReadOnly)` and `false` are exactly what a
        // fixed-length writable device answers.
    }

    let path = tmp_path("alloc_on_a_fixed_length_device");
    build_dynamic_vhd_all_sparse(&path);
    let before = snapshot(&path);
    {
        let dev = Arc::new(NeverGrows(fs_core::FileDevice::open_rw(&path).unwrap()));
        let r = VhdReader::open_rw_on_device(dev).unwrap();
        let err = r
            .write_at(0, &[0xAB; 16])
            .expect_err("a device that cannot grow cannot take a new block");
        assert!(
            matches!(err, img_vhd::Error::ReadOnly(_)),
            "a refused grow must surface as the device's refusal, got {err:?}"
        );
    }
    assert_eq!(
        first_difference(&path, &before),
        None,
        "an allocation that could not get its room still changed the image"
    );
    VhdReader::open(&path).expect("the image must still open");
}

// ---------------------------------------------------------------------------
// Resizing

/// Growing a fixed image keeps every guest byte, leaves the new range
/// zero, and keeps the footer's original size, timestamp and unique id.
#[test]
fn resize_grows_a_fixed_image_and_preserves_guest_bytes_and_footer_identity() {
    let path = tmp_path("resize_fixed");
    let created = VhdReader::create_fixed(&path, 16 * 1024).unwrap();
    let old_size = created.virtual_size();
    drop(created);

    let r = VhdReader::open_rw(&path).unwrap();
    let first = vec![0xA5u8; 1024];
    let last = vec![0x5Au8; 512];
    r.write_at(0, &first).unwrap();
    r.write_at(old_size - 512, &last).unwrap();
    r.flush_writes().unwrap();
    let original_size = r.footer().original_size;
    let unique_id = r.footer().unique_id;
    let timestamp = r.footer_bytes()[24..28].to_vec();
    drop(r);

    let wanted = old_size + 1024 * 1024;
    let r = VhdReader::resize(&path, wanted).unwrap();
    let new_size = r.virtual_size();
    assert!(
        new_size >= wanted,
        "resized to {new_size}, asked for {wanted}"
    );
    assert!(new_size > old_size);
    assert_eq!(r.disk_type(), DiskType::Fixed);
    assert_eq!(r.footer().original_size, original_size);
    assert_eq!(r.footer().current_size, new_size);
    assert_eq!(r.footer().unique_id, unique_id);
    assert_eq!(&r.footer_bytes()[24..28], &timestamp[..]);

    let mut got = vec![0u8; first.len()];
    r.read_at(0, &mut got).unwrap();
    assert_eq!(got, first, "the first guest bytes changed");
    let mut got = vec![0u8; last.len()];
    r.read_at(old_size - 512, &mut got).unwrap();
    assert_eq!(got, last, "the old last guest sector changed");
    let mut fresh = vec![0xCCu8; 1024];
    r.read_at(old_size, &mut fresh).unwrap();
    assert!(fresh.iter().all(|&b| b == 0), "the new range is not zero");

    let written = vec![0x77u8; 512];
    r.write_at(new_size - 512, &written).unwrap();
    r.flush_writes().unwrap();
    drop(r);

    let r = VhdReader::open_rw(&path).unwrap();
    assert_eq!(r.virtual_size(), new_size);
    let mut got = vec![0u8; 512];
    r.read_at(new_size - 512, &mut got).unwrap();
    assert_eq!(got, written, "a write in the new range did not round-trip");
}

/// Growing a dynamic image keeps its allocated blocks and bitmaps, makes
/// the new range read zero, and keeps original size, timestamp and id.
#[test]
fn resize_grows_a_dynamic_image_and_preserves_allocated_blocks_and_bat() {
    let path = tmp_path("resize_dynamic");
    let created = VhdReader::create_dynamic(&path, 16 * 1024, 4096).unwrap();
    let old_size = created.virtual_size();
    drop(created);

    let r = VhdReader::open_rw(&path).unwrap();
    let first = vec![0x11u8; 512];
    let last = vec![0x22u8; 512];
    r.write_at(0, &first).unwrap();
    r.write_at(old_size - 512, &last).unwrap();
    r.flush_writes().unwrap();
    let original_size = r.footer().original_size;
    let unique_id = r.footer().unique_id;
    let timestamp = r.footer_bytes()[24..28].to_vec();
    drop(r);

    let wanted = old_size + 8 * 1024;
    let r = VhdReader::resize(&path, wanted).unwrap();
    let new_size = r.virtual_size();
    assert!(
        new_size >= wanted,
        "resized to {new_size}, asked for {wanted}"
    );
    assert!(new_size > old_size);
    assert_eq!(r.disk_type(), DiskType::Dynamic);
    assert_eq!(r.footer().original_size, original_size);
    assert_eq!(r.footer().current_size, new_size);
    assert_eq!(r.footer().unique_id, unique_id);
    assert_eq!(&r.footer_bytes()[24..28], &timestamp[..]);

    let mut got = vec![0u8; 512];
    r.read_at(0, &mut got).unwrap();
    assert_eq!(got, first, "the first allocated block changed");
    let mut got = vec![0u8; 512];
    r.read_at(old_size - 512, &mut got).unwrap();
    assert_eq!(got, last, "the old last allocated sector changed");
    let mut fresh = vec![0xCCu8; 1024];
    r.read_at(old_size, &mut fresh).unwrap();
    assert!(fresh.iter().all(|&b| b == 0), "the new range is not zero");

    let written = vec![0x33u8; 512];
    r.write_at(new_size - 512, &written).unwrap();
    r.flush_writes().unwrap();
    drop(r);

    let r = VhdReader::open_rw(&path).unwrap();
    assert_eq!(r.virtual_size(), new_size);
    let mut got = vec![0u8; 512];
    r.read_at(new_size - 512, &mut got).unwrap();
    assert_eq!(got, written, "a write in the new range did not round-trip");
}

/// Shrinking is refused before anything is changed, for fixed and dynamic
/// images, as are zero and non-sector sizes.
#[test]
fn resize_refuses_shrinking_and_invalid_sizes_without_changing_the_image() {
    for dynamic in [false, true] {
        let name = if dynamic { "dynamic" } else { "fixed" };
        let path = tmp_path(&format!("resize_refused_{name}"));
        let created = if dynamic {
            VhdReader::create_dynamic(&path, 16 * 1024, 4096).unwrap()
        } else {
            VhdReader::create_fixed(&path, 16 * 1024).unwrap()
        };
        let old_size = created.virtual_size();
        drop(created);
        let before = snapshot(&path);

        for bad in [0, 1000, old_size - 512] {
            let err = VhdReader::resize(&path, bad)
                .err()
                .unwrap_or_else(|| panic!("{name}: resize to {bad} was accepted"));
            assert!(matches!(err, img_vhd::Error::Corrupt(_)), "{name}: {err:?}");
            assert_eq!(
                first_difference(&path, &before),
                None,
                "{name}: a refused resize to {bad} changed the image"
            );
        }
        VhdReader::open(&path).expect("the image still opens");
    }
}
