//! The block allocation table (BAT) of a dynamic or differencing image,
//! held a bounded piece at a time.
//!
//! `max_table_entries` is a `u32`, so a table can be 16 GiB, and a 2 TiB
//! disk in 128 KiB blocks needs a 64 MiB one. Open walks the table a
//! mebibyte at a time to validate it and keeps its first 4 MiB; a lookup
//! past what is kept reads the page it needs into that cache.
//!
//! ## The table that was validated is the table that is served
//!
//! Open checks every entry once. A page read again later is only served if
//! it still holds the bytes that were checked: open keeps a fingerprint of
//! each page, a write through this reader updates it, and a page that no
//! longer matches is refused. Eight bytes of fingerprint stand for 64 KiB
//! of table.

use crate::dynamic::BAT_UNALLOCATED;
use crate::error::{Error, Result};
use crate::format::SECTOR_SIZE;
use crate::reader::fs_core_to_vhd_error;
use fs_core::BlockDevice;
use std::collections::hash_map::RandomState;
use std::collections::BTreeSet;
use std::hash::BuildHasher;

const ENTRY_BYTES: usize = 4;
/// One page of the table: what a lookup that misses the cache reads.
const PAGE_BYTES: usize = 64 * 1024;
const PAGE_ENTRIES: usize = PAGE_BYTES / ENTRY_BYTES;
/// Pages kept between lookups: 4 MiB, a million entries, which is the
/// whole table of the largest disk at the usual 2 MiB block size.
const CACHE_PAGES: usize = 64;
/// What a walk over the whole table reads at a time.
const WALK_BYTES: usize = 16 * PAGE_BYTES;
/// Block starts the overlap check sorts at once, 8 MiB of them, when the
/// table does not already list its blocks in file order.
const SORT_ENTRIES: usize = 1 << 21;
/// Equal ranges the data area is divided into, to share the block starts
/// between sorts.
const BINS: u64 = 1 << 16;

const OVERLAP: &str = "two BAT entries name overlapping blocks";
const CHANGED: &str = "the block table changed after the image was opened";

/// What every allocated entry is checked against.
pub(crate) struct Rules {
    /// Host offset of the first byte past the image's leading metadata.
    pub data_start: u64,
    /// Host offset no block may run past.
    pub data_end: u64,
    /// Bytes one block owns: its sector bitmap and its data. A multiple of
    /// the sector size.
    pub block_total: u64,
    /// `[start, end)` of each parent locator payload, to be told which of
    /// them a block lands on.
    pub payloads: [Option<(u64, u64)>; 8],
}

/// What the walk at open learned about a table that passed it.
pub(crate) struct Summary {
    /// The entry naming the block furthest into the file.
    pub highest: Option<u32>,
    /// Which of [`Rules::payloads`] share a byte with a block.
    pub payload_hit: [bool; 8],
}

struct Page {
    index: usize,
    bytes: Vec<u8>,
}

pub(crate) struct Bat {
    table_offset: u64,
    entries: usize,
    hasher: RandomState,
    /// One per page of the table, over the bytes open validated.
    fingerprints: Vec<u64>,
    /// Most recently used first.
    cache: Vec<Page>,
    /// Entries whose write to the device failed. Each was unallocated, and
    /// is still read as unallocated whatever the device now holds there.
    unpublished: BTreeSet<usize>,
}

impl Bat {
    /// Walk the `entries`-long table at `table_offset`, refusing it if an
    /// entry names a block outside the data area or two entries' blocks
    /// overlap. The caller has checked that the table lies inside the
    /// device.
    pub fn open(
        dev: &dyn BlockDevice,
        table_offset: u64,
        entries: usize,
        rules: &Rules,
    ) -> Result<(Self, Summary)> {
        Self::open_sorting(dev, table_offset, entries, rules, SORT_ENTRIES)
    }

    fn open_sorting(
        dev: &dyn BlockDevice,
        table_offset: u64,
        entries: usize,
        rules: &Rules,
        sort_entries: usize,
    ) -> Result<(Self, Summary)> {
        let mut bat = Bat {
            table_offset,
            entries,
            hasher: RandomState::new(),
            fingerprints: Vec::with_capacity(entries.div_ceil(PAGE_ENTRIES)),
            cache: Vec::new(),
            unpublished: BTreeSet::new(),
        };

        // Sectors a block owns, and the range of sectors a valid entry can
        // start in, cut into at most `BINS` bins of `1 << shift` sectors.
        let block_sectors = rules.block_total / SECTOR_SIZE;
        let low = rules.data_start / SECTOR_SIZE;
        let high = (rules.data_end / SECTOR_SIZE).min(u64::from(BAT_UNALLOCATED));
        let span = high.saturating_sub(low) + 1;
        let mut shift = 0;
        while (span - 1) >> shift >= BINS {
            shift += 1;
        }
        let mut bins = vec![0u32; (((span - 1) >> shift) + 1) as usize];

        let mut highest: Option<u32> = None;
        let mut payload_hit = [false; 8];
        // Whether each block so far starts at or past the end of the one
        // listed before it, which on its own rules out any overlap.
        let mut in_file_order = true;
        let mut free_from = 0u64;

        walk(dev, table_offset, entries, |page| {
            if bat.cache.len() < CACHE_PAGES {
                bat.cache.push(Page {
                    index: bat.fingerprints.len(),
                    bytes: page.to_vec(),
                });
            }
            bat.fingerprints.push(bat.hasher.hash_one(page));
            for entry in decode(page) {
                if entry == BAT_UNALLOCATED {
                    continue;
                }
                let block_off = u64::from(entry) * SECTOR_SIZE;
                if block_off < rules.data_start {
                    return Err(Error::Corrupt(
                        "BAT entry names a block inside the image's own metadata",
                    ));
                }
                let block_end = block_off
                    .checked_add(rules.block_total)
                    .ok_or(Error::Corrupt("BAT entry's block extent overflows"))?;
                if block_end > rules.data_end {
                    return Err(Error::Corrupt(
                        "BAT entry names a block running into the trailing footer or past it",
                    ));
                }
                in_file_order &= u64::from(entry) >= free_from;
                free_from = u64::from(entry) + block_sectors;
                highest = highest.max(Some(entry));
                bins[((u64::from(entry) - low) >> shift) as usize] += 1;
                for (hit, payload) in payload_hit.iter_mut().zip(&rules.payloads) {
                    if let Some((start, end)) = *payload {
                        *hit |= block_off < end && start < block_end;
                    }
                }
            }
            Ok(())
        })?;

        if !in_file_order {
            bat.refuse_overlaps(dev, &bins, low, shift, block_sectors, sort_entries)?;
        }

        Ok((
            bat,
            Summary {
                highest,
                payload_hit,
            },
        ))
    }

    /// Two blocks sharing any byte is an aliased image: a write through one
    /// virtual block silently changes another, and one block's bitmap can
    /// be served as another's data. Each entry owns `block_sectors`, not
    /// one sector, so equal entries are only the extreme case: in order,
    /// neighbours must be at least a whole block apart. Real writers, this
    /// crate's allocator included, pack blocks exactly that far apart.
    ///
    /// The starts are sorted a range of the file at a time: consecutive
    /// bins holding up to `sort_entries` of them, each such range costing
    /// one more walk over the table.
    fn refuse_overlaps(
        &self,
        dev: &dyn BlockDevice,
        bins: &[u32],
        low: u64,
        shift: u32,
        block_sectors: u64,
        sort_entries: usize,
    ) -> Result<()> {
        // A bin holding more starts than blocks fit in it settles the
        // question, and bounds what any one bin can ask to have sorted.
        let fit = (1u64 << shift).div_ceil(block_sectors);
        if bins.iter().any(|&count| u64::from(count) > fit) {
            return Err(Error::Corrupt(OVERLAP));
        }

        let mut starts: Vec<u32> = Vec::new();
        let mut previous: Option<u32> = None;
        let mut next = 0;
        while next < bins.len() {
            let first = next;
            let mut count = 0usize;
            while next < bins.len()
                && (next == first || count + bins[next] as usize <= sort_entries)
            {
                count += bins[next] as usize;
                next += 1;
            }
            if count == 0 {
                continue;
            }
            let from = low + ((first as u64) << shift);
            let to = low + ((next as u64) << shift);

            starts.clear();
            starts.reserve_exact(count);
            let mut page_index = 0;
            walk(dev, self.table_offset, self.entries, |page| {
                self.verify(page_index, page)?;
                page_index += 1;
                starts.extend(
                    decode(page)
                        .filter(|&e| e != BAT_UNALLOCATED && (from..to).contains(&u64::from(e))),
                );
                Ok(())
            })?;
            starts.sort_unstable();
            for &start in &starts {
                if previous.is_some_and(|p| u64::from(start - p) < block_sectors) {
                    return Err(Error::Corrupt(OVERLAP));
                }
                previous = Some(start);
            }
        }
        Ok(())
    }

    fn verify(&self, page_index: usize, page: &[u8]) -> Result<()> {
        if self.fingerprints.get(page_index) != Some(&self.hasher.hash_one(page)) {
            return Err(Error::Corrupt(CHANGED));
        }
        Ok(())
    }

    /// Bring the page holding entry `index` to the front of the cache.
    fn page(&mut self, dev: &dyn BlockDevice, index: usize) -> Result<&mut Page> {
        if index >= self.entries {
            return Err(Error::Corrupt("block_idx past BAT"));
        }
        let wanted = index / PAGE_ENTRIES;
        match self.cache.iter().position(|p| p.index == wanted) {
            Some(at) => self.cache[..=at].rotate_right(1),
            None => {
                let first = wanted * PAGE_ENTRIES;
                let held = PAGE_ENTRIES.min(self.entries - first);
                // The least recently used page's buffer is the new one's.
                let mut bytes = match self.cache.len() {
                    CACHE_PAGES => self.cache.pop().map(|p| p.bytes).unwrap_or_default(),
                    _ => Vec::new(),
                };
                bytes.resize(held * ENTRY_BYTES, 0);
                dev.read_at(self.table_offset + (first * ENTRY_BYTES) as u64, &mut bytes)
                    .map_err(fs_core_to_vhd_error)?;
                for &failed in self.unpublished.range(first..first + held) {
                    put(&mut bytes, failed - first, BAT_UNALLOCATED);
                }
                self.verify(wanted, &bytes)?;
                self.cache.insert(
                    0,
                    Page {
                        index: wanted,
                        bytes,
                    },
                );
            }
        }
        Ok(&mut self.cache[0])
    }

    /// Entry `index`: the sector its block starts at, or
    /// [`BAT_UNALLOCATED`].
    pub fn entry(&mut self, dev: &dyn BlockDevice, index: usize) -> Result<u32> {
        let page = self.page(dev, index)?;
        Ok(get(&page.bytes, index % PAGE_ENTRIES))
    }

    /// Give the unallocated entry `index` the value `value`. `write` puts
    /// the bytes at the host offset it is handed and makes them durable;
    /// the entry changes here only if it reports success.
    pub fn publish(
        &mut self,
        dev: &dyn BlockDevice,
        index: usize,
        value: u32,
        write: impl FnOnce(u64, &[u8]) -> Result<()>,
    ) -> Result<()> {
        // Read before the device changes, while it still matches.
        self.page(dev, index)?;
        let at = self.table_offset + (index * ENTRY_BYTES) as u64;
        if let Err(e) = write(at, &value.to_be_bytes()) {
            self.unpublished.insert(index);
            return Err(e);
        }
        self.unpublished.remove(&index);
        let page = &mut self.cache[0];
        put(&mut page.bytes, index % PAGE_ENTRIES, value);
        self.fingerprints[page.index] = self.hasher.hash_one(page.bytes.as_slice());
        Ok(())
    }
}

/// Hand `visit` the table's pages in order, read a mebibyte at a time.
fn walk(
    dev: &dyn BlockDevice,
    table_offset: u64,
    entries: usize,
    mut visit: impl FnMut(&[u8]) -> Result<()>,
) -> Result<()> {
    let len = entries as u64 * ENTRY_BYTES as u64;
    let mut buf = vec![0u8; len.min(WALK_BYTES as u64) as usize];
    let mut done = 0u64;
    while done < len {
        let n = (len - done).min(buf.len() as u64) as usize;
        dev.read_at(table_offset + done, &mut buf[..n])
            .map_err(fs_core_to_vhd_error)?;
        for page in buf[..n].chunks(PAGE_BYTES) {
            visit(page)?;
        }
        done += n as u64;
    }
    Ok(())
}

fn decode(page: &[u8]) -> impl Iterator<Item = u32> + '_ {
    page.chunks_exact(ENTRY_BYTES)
        .map(|e| u32::from_be_bytes([e[0], e[1], e[2], e[3]]))
}

fn get(page: &[u8], index: usize) -> u32 {
    let at = index * ENTRY_BYTES;
    u32::from_be_bytes([page[at], page[at + 1], page[at + 2], page[at + 3]])
}

fn put(page: &mut [u8], index: usize, value: u32) {
    let at = index * ENTRY_BYTES;
    page[at..at + ENTRY_BYTES].copy_from_slice(&value.to_be_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;
    use fs_core::test_support::{FileVolume, ImageDevice};
    use fs_core::{BlockDevice, FileDevice};
    use std::sync::Arc;

    /// A test's disk image: a sparse file beside the test executable (a
    /// disk-backed directory, never tmpfs), removed when the last handle on it
    /// closes. rust-fs-core's `FileVolume` owns the file; this keeps the one
    /// writer the fixtures write through.
    struct Scratch {
        volume: FileVolume,
        writer: ImageDevice,
    }

    impl Scratch {
        /// A zero-filled image of `len` bytes.
        fn new(len: u64) -> Self {
            let root = std::env::current_exe()
                .expect("locate the test executable")
                .parent()
                .expect("the test executable has a parent directory")
                .to_owned();
            let volume = FileVolume::new_sparse(&root, len).expect("create the test image");
            let writer = volume.open_device().expect("open the test image to write");
            Self { volume, writer }
        }

        /// Writes `bytes` at `offset`.
        fn write(&self, offset: u64, bytes: &[u8]) {
            self.writer
                .write_at(offset, bytes)
                .expect("write the test image");
        }

        /// The image, read through a handle of its own.
        fn read_only(&self) -> Arc<FileDevice> {
            Arc::new(FileDevice::open(self.volume.path()).expect("open the test image to read"))
        }
    }

    const TABLE: u64 = 4096;

    /// A volume holding only a table, and the rules for 8-sector blocks in
    /// a data area long enough for every entry the tests write.
    fn table(entries: &[u32]) -> (Scratch, Rules) {
        let image = Scratch::new(TABLE + (entries.len() * 4) as u64);
        let bytes: Vec<u8> = entries.iter().flat_map(|e| e.to_be_bytes()).collect();
        image.write(TABLE, &bytes);
        let rules = Rules {
            data_start: 8 * SECTOR_SIZE,
            data_end: (1 << 30) * SECTOR_SIZE,
            block_total: 8 * SECTOR_SIZE,
            payloads: [None; 8],
        };
        (image, rules)
    }

    /// A volume holding a table of `entries` unallocated entries.
    fn unallocated(entries: usize) -> Scratch {
        let image = Scratch::new(TABLE + (entries * 4) as u64);
        let chunk = [0xFFu8; 4096];
        for at in (0..entries * 4).step_by(chunk.len()) {
            let n = chunk.len().min(entries * 4 - at);
            image.write(TABLE + at as u64, &chunk[..n]);
        }
        image
    }

    fn open(entries: &[u32], sort_entries: usize) -> Result<Option<u32>> {
        let (image, rules) = table(entries);
        let dev = image.read_only();
        Bat::open_sorting(&*dev, TABLE, entries.len(), &rules, sort_entries)
            .map(|(_, summary)| summary.highest)
    }

    /// The verdict does not depend on how many sorts the starts are shared
    /// between: whatever the limit, it is the one a single sort of the
    /// whole table gives.
    #[test]
    fn overlaps_are_found_however_the_sorts_are_divided() {
        // 3,000 blocks, listed out of file order, spread over many bins.
        let packed: Vec<u32> = (0..3000u32)
            .map(|i| 8 + (i * 1237 % 3000) * 300_000)
            .collect();
        for limit in [1, 7, 500, SORT_ENTRIES] {
            assert_eq!(
                open(&packed, limit).unwrap(),
                Some(8 + 2999 * 300_000),
                "limit {limit}"
            );
        }
        // One entry moved to within a block of another: the same sector,
        // one sector short of a block after it, and the same before it.
        for (victim, target, delta) in [(10, 2000, 0i64), (2999, 0, 7), (1500, 17, -7)] {
            let mut bad = packed.clone();
            bad[victim] = (i64::from(bad[target]) + delta).max(8) as u32;
            for limit in [1, 7, 500, SORT_ENTRIES] {
                let err = open(&bad, limit).unwrap_err().to_string();
                assert!(
                    err.contains(OVERLAP),
                    "{victim} on {target}{delta:+}, limit {limit}: {err}"
                );
            }
        }
        // Exactly a block apart is two neighbours.
        let neighbours = [16, 8, 32, 24];
        assert_eq!(open(&neighbours, 1).unwrap(), Some(32));
    }

    /// More starts in one bin than blocks can fit is refused without
    /// sorting them.
    #[test]
    fn a_crowded_bin_is_refused() {
        let crowded = vec![64u32; 5000];
        let err = open(&crowded, 1).unwrap_err().to_string();
        assert!(err.contains(OVERLAP), "{err}");
    }

    /// Lookups past the cache's size read pages again, and a page that is
    /// no longer what open validated is refused.
    #[test]
    fn a_page_that_changed_after_open_is_refused() {
        let entries = (CACHE_PAGES + 2) * PAGE_ENTRIES + 3;
        let image = unallocated(entries);
        let rules = table(&[]).1;
        let dev = image.read_only();
        let (mut bat, _) = Bat::open(&*dev, TABLE, entries, &rules).unwrap();

        for page in 0..CACHE_PAGES + 3 {
            let index = (page * PAGE_ENTRIES).min(entries - 1);
            assert_eq!(bat.entry(&*dev, index).unwrap(), BAT_UNALLOCATED);
        }
        assert_eq!(bat.cache.len(), CACHE_PAGES);

        // Page 0 has been evicted. An entry open never saw appears in it.
        image.write(TABLE, &8u32.to_be_bytes());
        let err = bat.entry(&*dev, 1).unwrap_err().to_string();
        assert!(err.contains(CHANGED), "{err}");
        let err = bat.entry(&*dev, entries).unwrap_err().to_string();
        assert!(err.contains("block_idx past BAT"), "{err}");
    }

    /// An entry whose write failed stays unallocated after its page is read
    /// again, even though the device took the bytes.
    #[test]
    fn a_failed_write_stays_unallocated_across_an_eviction() {
        let entries = (CACHE_PAGES + 1) * PAGE_ENTRIES;
        let image = unallocated(entries);
        let rules = table(&[]).1;
        let dev = image.read_only();
        let (mut bat, _) = Bat::open(&*dev, TABLE, entries, &rules).unwrap();

        let failed = bat.publish(&*dev, 5, 8, |at, bytes| {
            image.write(at, bytes);
            Err(Error::Corrupt("the flush failed"))
        });
        assert!(failed.is_err());
        bat.publish(&*dev, 6, 16, |at, bytes| {
            image.write(at, bytes);
            Ok(())
        })
        .unwrap();

        for page in 1..=CACHE_PAGES {
            bat.entry(&*dev, page * PAGE_ENTRIES).unwrap();
        }
        assert!(bat.cache.iter().all(|p| p.index != 0), "page 0 was evicted");
        assert_eq!(bat.entry(&*dev, 5).unwrap(), BAT_UNALLOCATED);
        assert_eq!(bat.entry(&*dev, 6).unwrap(), 16);
    }
}
