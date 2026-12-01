//! Opening an image with a large block table costs a bounded amount of
//! memory, whatever the table's size.
//!
//! The counting allocator below sees every allocation in this binary, so
//! the binary holds one test: a second one running beside it would be
//! counted with it.

mod common;

use fs_core::test_support::FileVolume;
use fs_core::{BlockDevice, BlockRead, FileDevice};
use img_vhd::VhdReader;
use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

struct Counting;

static HELD: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

fn add(bytes: usize) {
    let held = HELD.fetch_add(bytes, Ordering::SeqCst) + bytes;
    PEAK.fetch_max(held, Ordering::SeqCst);
}

// SAFETY: every call is the system allocator's, with a count beside it.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        add(layout.size());
        System.alloc(layout)
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        add(layout.size());
        System.alloc_zeroed(layout)
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        HELD.fetch_sub(layout.size(), Ordering::SeqCst);
        System.dealloc(ptr, layout)
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// The device under a reader, remembering the longest read it was asked
/// for.
struct Longest {
    inner: Arc<FileDevice>,
    longest: AtomicUsize,
}

impl BlockRead for Longest {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> fs_core::Result<()> {
        self.longest.fetch_max(buf.len(), Ordering::SeqCst);
        self.inner.read_at(offset, buf)
    }
    fn size_bytes(&self) -> u64 {
        self.inner.size_bytes()
    }
}

impl BlockDevice for Longest {}

const MIB: usize = 1 << 20;
/// The most an open and the reads after it may hold. The whole 32 MiB
/// table, as raw bytes and again decoded, was held before.
const BOUND: usize = 16 * MIB;
/// Where `create_dynamic` puts the table.
const TABLE: u64 = 1536;

/// Open the image on `file`, read a sector at each of `at`, and return
/// the sectors, having held no more than [`BOUND`] and asked the device
/// for no more than a mebibyte at once.
fn open_and_read(file: Arc<FileDevice>, at: &[u64]) -> Result<Vec<[u8; 512]>, String> {
    let device = Arc::new(Longest {
        inner: file,
        longest: AtomicUsize::new(0),
    });
    let mut sectors = vec![[0u8; 512]; at.len()];
    let before = HELD.load(Ordering::SeqCst);
    PEAK.store(before, Ordering::SeqCst);
    let outcome = VhdReader::open_on_device(device.clone()).and_then(|reader| {
        for (&offset, sector) in at.iter().zip(&mut sectors) {
            reader.read_at(offset, sector)?;
        }
        Ok(())
    });
    let peak = PEAK.load(Ordering::SeqCst) - before;
    assert!(peak <= BOUND, "held {peak} bytes");
    let longest = device.longest.load(Ordering::SeqCst);
    assert!(longest <= MIB, "one read of {longest} bytes");
    outcome.map(|()| sectors).map_err(|e| e.to_string())
}

#[test]
fn a_large_table_is_opened_and_read_in_bounded_memory() {
    // 4 GiB in 512-byte blocks: some eight million entries, 32 MiB of
    // table, every one unallocated.
    let dir = std::env::temp_dir().join(format!("vhd-bounded-bat-{}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("a directory for the image");
    let path = dir.join("sparse.vhd");
    let created = VhdReader::create_dynamic(&path, 4 << 30, 512).expect("create the image");
    let virtual_size = created.virtual_size();
    let entries = u64::from(created.dynamic_header().unwrap().max_table_entries);
    let footer = *created.footer_bytes();
    drop(created);
    assert!(entries * 4 >= 32 * MIB as u64);

    let last = virtual_size - 512;
    let sparse = Arc::new(FileDevice::open(&path).expect("open the image"));
    let sectors = open_and_read(sparse, &[0, virtual_size / 2, last]).expect("a sound image");
    assert_eq!(sectors, vec![[0u8; 512]; 3]);

    // The same disk with every block allocated, listed from the end of the
    // file backwards, so that no walk finds them in file order. A block is
    // its bitmap sector and its data sector.
    let first = (TABLE + entries * 4).div_ceil(512);
    let end = (first + entries * 2) * 512;
    let full = FileVolume::new("vhd-bounded-full", end + 512);
    let header = common::read_region(&path, 512, 1024);
    full.write(0, &footer);
    full.write(512, &header);
    full.write(end, &footer);
    let sector_of = |block: u64| (first + (entries - 1 - block) * 2) as u32;
    let mut chunk = Vec::with_capacity(MIB);
    for block in 0..entries {
        chunk.extend_from_slice(&sector_of(block).to_be_bytes());
        if chunk.len() == MIB || block + 1 == entries {
            full.write(TABLE + (block + 1) * 4 - chunk.len() as u64, &chunk);
            chunk.clear();
        }
    }
    drop(chunk);
    let blocks = [0, entries / 2, virtual_size / 512 - 1];
    for &block in &blocks {
        let at = u64::from(sector_of(block)) * 512;
        full.write(at, &[0x80]);
        full.write(at + 512, &[(block % 251) as u8 + 1; 512]);
    }
    let offsets: Vec<u64> = blocks.iter().map(|b| b * 512).collect();
    let sectors = open_and_read(full.read_only(), &offsets).expect("a sound image");
    for (&block, sector) in blocks.iter().zip(&sectors) {
        assert_eq!(sector, &[(block % 251) as u8 + 1; 512], "block {block}");
    }

    // One block named twice, by entries at the two ends of the table.
    full.write(TABLE, &sector_of(entries - 1).to_be_bytes());
    let err = open_and_read(full.read_only(), &[]).expect_err("two entries name one block");
    assert!(
        err.contains("two BAT entries name overlapping blocks"),
        "{err}"
    );

    std::fs::remove_dir_all(&dir).expect("remove the image");
}
