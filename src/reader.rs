//! VHD read+write path. Handles fixed, dynamic, and differencing variants.
//!
//! For dynamic and differencing disks, reads walk the BAT to find each
//! block's host offset, then consult the per-block sector bitmap to
//! decide whether each sector contains data, reads as zero (dynamic),
//! or defers to the parent (differencing).
//!
//! Implements [`fs_core::BlockRead`] and [`fs_core::BlockDevice`] so a
//! `VhdReader` can be handed directly to a partition probe, a
//! filesystem driver, or any other consumer of those traits — and
//! exposed as a generic `fs_core::ffi::FsCoreDevice` handle through
//! the C ABI the `ffi` feature builds.
//!
//! ## Backing storage
//!
//! The reader is generic over [`fs_core::BlockDevice`]. Open from a path
//! via [`VhdReader::open`] / [`VhdReader::open_rw`] (the file is wrapped
//! in a [`fs_core::FileDevice`] internally), or hand in any other
//! `BlockDevice` via [`VhdReader::open_on_device`] /
//! [`VhdReader::open_rw_on_device`]. The on-device variants are how the
//! VHD layer stacks on top of an FSKit-supplied block resource, a slice
//! reader, or any other host-managed device.
//!
//! Differencing parents are always opened path-relative — the on-device
//! entry points reject differencing images that reference a parent.

use crate::bat::{Bat, Rules};
use crate::dynamic::{resize_dynamic_header, DynamicHeader, BAT_UNALLOCATED, DYN_HEADER_SIZE};
use crate::error::{Error, Result};
use crate::footer::{DiskType, Footer, FOOTER_COOKIE, FOOTER_SIZE};
use crate::footer_build::{
    build_differencing_footer, build_dynamic_footer, build_fixed_footer, resize_footer,
    size_with_exact_geometry,
};
use fs_core::{BlockDevice, FileDevice};
use std::fs::OpenOptions;
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use crate::format::SECTOR_SIZE;

/// Maximum differencing-chain depth. A pathological chain (or cycle)
/// is rejected rather than blowing the stack.
const MAX_PARENT_DEPTH: u32 = 16;

pub struct VhdReader {
    /// Backing block device. All host-offset reads/writes go through here.
    /// `Arc<dyn BlockDevice>` because `BlockDevice` is `Send + Sync` and
    /// the reader may live behind an `Arc` itself (FFI handles).
    dev: Arc<dyn BlockDevice>,
    /// Whether the backing device was opened RW. Fixed, dynamic and
    /// differencing writes all have a path, so this is the only gate
    /// `write_at` applies before dispatching to one.
    writable: bool,
    footer: Footer,
    /// `None` for fixed disks. For dynamic and differencing, the
    /// parsed dynamic header.
    dynamic: Option<DynamicHeader>,
    /// `None` for fixed disks. For dynamic/differencing, the BAT: a
    /// bounded cache of its pages, whatever `max_table_entries` is (see
    /// [`crate::bat`]).
    ///
    /// This is the write lock for sparse images, not merely a container
    /// lock, and [`VhdReader::write_sparse`] holds it across one whole
    /// block's write rather than just around the entry read. See that
    /// function for what breaks otherwise.
    bat: Mutex<Option<Bat>>,
    /// Cached size of one block bitmap in bytes (sector-padded).
    bitmap_size: u64,
    /// Differencing parent, if any. Always opened read-only — writes
    /// only land in the leaf VHD's data area.
    parent: Option<Box<VhdReader>>,
    /// Virtual disk size (`current_size` from the footer).
    virtual_size: u64,
    /// For dynamic VHDs: host offset where the trailing footer currently
    /// sits — equivalently, the offset where the next block's bitmap
    /// will be placed. `None` for fixed disks.
    ///
    /// Only ever read or advanced from
    /// [`VhdReader::allocate_block_locked`], which runs with `bat`
    /// already held — so the two fields describe one consistent
    /// allocation state and there is no second lock order to get wrong.
    /// It stays a separate `Mutex` only because `&self` methods need to
    /// mutate it.
    next_alloc_off: Mutex<Option<u64>>,
    /// Cached complete footer bytes (the same value mirrored at offset 0
    /// and at the file tail for dynamic/differencing). Used to rewrite
    /// the trailing footer after appending a new block.
    footer_bytes: [u8; FOOTER_SIZE],
    /// Whether the trailing footer was unreadable and the footer came
    /// from the mirror at offset 0 instead.
    footer_from_mirror: bool,
}

/// The largest block table [`VhdReader::create_dynamic`] makes: 2^24
/// entries, a 64 MiB table, which is the format's 2 TiB at 128 KiB
/// blocks, or any smaller disk at a smaller block.
const MAX_CREATE_BAT_ENTRIES: u32 = 1 << 24;

impl VhdReader {
    /// Open `path` read-only and parse footer + (dynamic/differencing)
    /// header + BAT + parent chain.
    pub fn open<P: AsRef<Path>>(path: P) -> Result<Self> {
        let p = path.as_ref();
        let dev = FileDevice::open(p).map_err(fs_core_to_vhd_error)?;
        Self::open_inner(
            Arc::new(dev),
            false,
            MAX_PARENT_DEPTH,
            Some(p.to_path_buf()),
        )
    }

    /// Open `path` read-write. Whether [`BlockDevice::write_at`] actually
    /// succeeds further depends on the subtype — fixed and dynamic VHDs
    /// have a write path, as differencing does now.
    pub fn open_rw<P: AsRef<Path>>(path: P) -> Result<Self> {
        let p = path.as_ref();
        let dev = FileDevice::open_rw(p).map_err(fs_core_to_vhd_error)?;
        Self::open_inner(Arc::new(dev), true, MAX_PARENT_DEPTH, Some(p.to_path_buf()))
    }

    /// Open read-only on top of an arbitrary [`BlockDevice`]. The
    /// on-device path has no filesystem context, so a differencing image
    /// that references a parent is rejected with [`Error::Unsupported`]
    /// — parent resolution requires the path-based entry points.
    pub fn open_on_device(dev: Arc<dyn BlockDevice>) -> Result<Self> {
        Self::open_inner(dev, false, MAX_PARENT_DEPTH, None)
    }

    /// Open read-write on top of an arbitrary [`BlockDevice`]. The
    /// device must report `is_writable()`; otherwise the call returns
    /// [`Error::ReadOnly`] naming the device as the cause.
    pub fn open_rw_on_device(dev: Arc<dyn BlockDevice>) -> Result<Self> {
        if !dev.is_writable() {
            return Err(Error::ReadOnly("backing device is not writable"));
        }
        Self::open_inner(dev, true, MAX_PARENT_DEPTH, None)
    }

    fn open_inner(
        dev: Arc<dyn BlockDevice>,
        writable: bool,
        depth_remaining: u32,
        owning_path: Option<PathBuf>,
    ) -> Result<Self> {
        if depth_remaining == 0 {
            return Err(Error::ParentTooDeep);
        }

        let dev_size = dev.size_bytes();
        if dev_size < FOOTER_SIZE as u64 {
            return Err(Error::Corrupt("device shorter than 512 bytes"));
        }

        // Footer at end of file/device.
        let mut footer_bytes = [0u8; FOOTER_SIZE];
        dev.read_at(dev_size - FOOTER_SIZE as u64, &mut footer_bytes)
            .map_err(fs_core_to_vhd_error)?;
        // Whether the last sector still starts with the footer cookie:
        // a footer damaged in place rather than truncated away, so that
        // sector is known to be the footer's and never data.
        let tail_has_cookie = footer_bytes.starts_with(FOOTER_COOKIE);
        let (footer, footer_bytes, footer_from_mirror) = match Footer::parse(&footer_bytes) {
            Ok(footer) => (footer, footer_bytes, false),
            // A dynamic or differencing image keeps a copy of its footer
            // at offset 0, and that copy is what survives a truncated
            // copy or a failed write at the tail. Fall back to it only
            // when the tail does not parse, and only when the copy
            // describes a sparse image: a fixed image has no mirror, and
            // its first sector is guest data. If the fallback fails too,
            // report why the TAIL failed -- that is the footer the image
            // was supposed to have.
            Err(tail_err) => {
                if dev_size < 2 * FOOTER_SIZE as u64 {
                    return Err(tail_err);
                }
                let mut mirror_bytes = [0u8; FOOTER_SIZE];
                if dev.read_at(0, &mut mirror_bytes).is_err() {
                    return Err(tail_err);
                }
                match Footer::parse(&mirror_bytes) {
                    Ok(mirror)
                        if matches!(
                            mirror.disk_type,
                            DiskType::Dynamic | DiskType::Differencing
                        ) =>
                    {
                        (mirror, mirror_bytes, true)
                    }
                    _ => return Err(tail_err),
                }
            }
        };

        let virtual_size = footer.current_size;

        let (dynamic, bat, bitmap_size, parent, next_alloc_off) = match footer.disk_type {
            DiskType::Fixed => (None, None, 0, None, None),
            DiskType::Dynamic | DiskType::Differencing => {
                if footer.data_offset == u64::MAX {
                    return Err(Error::Corrupt(
                        "dynamic/differencing footer has data_offset = 0xFFFF...",
                    ));
                }
                // A BAT entry is a sector index, so every block in a
                // sparse image has to sit on a sector boundary — and the
                // allocator places blocks relative to the device's tail.
                // A device whose length is not a multiple of 512 puts
                // that tail off-grid, and then the entry written for the
                // first allocated block names the sector BELOW the data,
                // silently, because the division truncates. Measured on
                // a 3073-byte image built from the all-sparse fixture:
                //
                //     write_at -> Ok(())
                //     bat[0]=5 -> host 2560   (the block is at 2561)
                //     reopen read -> Ok(())  buf=[00 x 16]
                //
                // Sixteen bytes written, no error, and nothing can ever
                // read them back.
                //
                // Refusing is the honest answer rather than rounding the
                // tail down: the footer was found at `dev_size - 512`,
                // so an unaligned length means the image's own layout is
                // already off-grid and the bytes between the last block
                // and the footer belong to nothing.
                if !dev_size.is_multiple_of(SECTOR_SIZE) {
                    return Err(Error::Corrupt(
                        "sparse image length is not a multiple of 512, so its blocks cannot sit on sector boundaries",
                    ));
                }
                let mut hdr_bytes = [0u8; DYN_HEADER_SIZE];
                dev.read_at(footer.data_offset, &mut hdr_bytes)
                    .map_err(fs_core_to_vhd_error)?;
                let dyn_hdr = DynamicHeader::parse(&hdr_bytes)?;

                // BAT.
                //
                // `max_table_entries` comes straight off disk: a u32, so a
                // table of up to 16 GiB. It is never held whole (see
                // `crate::bat`), and it is bounded by the image's own
                // arithmetic before a byte of it is read: it must describe
                // at least the declared virtual size, and it cannot be
                // larger than the file it lives in.
                let bat_entries = dyn_hdr.max_table_entries as usize;
                let bat_bytes_len = (bat_entries as u64)
                    .checked_mul(4)
                    .ok_or(Error::Corrupt("BAT size overflows"))?;

                let block_size = dyn_hdr.block_size as u64;
                if block_size == 0 {
                    return Err(Error::Corrupt("dynamic header declares block_size 0"));
                }
                let blocks_needed = virtual_size.div_ceil(block_size);
                if (bat_entries as u64) < blocks_needed {
                    return Err(Error::Corrupt(
                        "BAT is too small to describe the declared virtual size",
                    ));
                }

                let table_end = dyn_hdr
                    .table_offset
                    .checked_add(bat_bytes_len)
                    .ok_or(Error::Corrupt("BAT extent overflows"))?;
                if table_end > dev_size {
                    return Err(Error::Corrupt("BAT extends past the end of the image"));
                }

                let bitmap_size = dyn_hdr.bitmap_size_bytes();

                // The table's SIZE was bounded above; its CONTENTS were
                // not, and an entry is a sector index the image chose.
                // `read_sparse` multiplied it by 512 and read a sector
                // bitmap from wherever it landed, so an entry of 0 made
                // the footer mirror the bitmap and the bytes after it the
                // block's data — and the read succeeded. Measured on the
                // standard fixture with entry 0 zeroed, a read at virtual
                // offset 1024 came back as the image's own BAT:
                //
                //     Ok(())  buf=[00, 00, 00, 00, ff, ff, ff, ff, ...]
                //
                // where the block really holds 00 01 02 03 04 05 06 07.
                //
                // So the table is walked once, here, where the numbers that
                // bound it have all just been computed. An image whose
                // table cannot be believed is refused before a caller
                // holds a reader for it, rather than one block at a time
                // on the read path.
                let metadata_end = [
                    FOOTER_SIZE as u64,
                    footer
                        .data_offset
                        .checked_add(DYN_HEADER_SIZE as u64)
                        .ok_or(Error::Corrupt("dynamic header extent overflows"))?,
                    table_end,
                ]
                .into_iter()
                .max()
                .expect("the array is not empty");
                let data_start = metadata_end.div_ceil(SECTOR_SIZE) * SECTOR_SIZE;
                let block_total = bitmap_size
                    .checked_add(dyn_hdr.block_size as u64)
                    .ok_or(Error::Corrupt("block extent overflows"))?;

                // The data area ends where the trailing footer begins,
                // not at the end of the file. `dev_size` was the first
                // bound written here and it is a footer too generous: a
                // block ending at exactly `dev_size` has the footer as
                // its last sector, so a read of that sector returns
                // `conectix` and the rest of the footer as the guest's
                // file data — which is the defect this walk exists to
                // stop, arriving through the check meant to stop it.
                //
                // This is the same number the allocator uses for the
                // tail, computed once and shared rather than written
                // twice with a footer between the two spellings.
                //
                // Unless the footer came from the mirror. Then the last
                // sector is either a damaged footer or -- when the file
                // was truncated by its footer -- the end of the last
                // block. A tail that still carries the cookie is the
                // footer's sector, so the bound stays. Otherwise the two
                // cannot be told apart by the bytes, and the data area
                // runs to `dev_size`: a writer never puts a block over its
                // own footer, and damage in place does not move the BAT,
                // so a block reaching `dev_size` means the file was cut
                // there (or the image was already corrupt). The tail goes
                // after whichever is further out, the last block or the
                // damaged footer's sector.
                let next_alloc = dev_size.saturating_sub(FOOTER_SIZE as u64);
                let data_end = if footer_from_mirror && !tail_has_cookie {
                    dev_size
                } else {
                    next_alloc
                };

                // Each parent locator payload of a differencing image, to be
                // told during the walk whether a block lands on it. One with
                // an extent that overflows is refused below.
                let mut payloads = [None; 8];
                if footer.disk_type == DiskType::Differencing {
                    for (payload, loc) in payloads.iter_mut().zip(&dyn_hdr.parent_locators) {
                        if loc.platform_code != [0; 4] && loc.platform_data_length != 0 {
                            let start = loc.platform_data_offset;
                            *payload = start
                                .checked_add(u64::from(loc.platform_data_length))
                                .map(|end| (start, end));
                        }
                    }
                }
                // Every entry inside the data area, and no two blocks
                // sharing a byte.
                let (bat, walked) = Bat::open(
                    &*dev,
                    dyn_hdr.table_offset,
                    bat_entries,
                    &Rules {
                        data_start,
                        data_end,
                        block_total,
                        payloads,
                    },
                )?;
                let next_alloc = match walked.highest {
                    Some(last) if footer_from_mirror => {
                        next_alloc.max((last as u64) * SECTOR_SIZE + block_total)
                    }
                    _ => next_alloc,
                };

                // A differencing image's parent-locator payloads are
                // metadata too, but they sit wherever the writer put them
                // rather than below `data_start`, so they cannot join
                // `metadata_end` -- a legal locator late in the file would
                // push the floor past every block. Each payload is checked
                // as an extent instead: it must not share a byte with the
                // footer mirror, the dynamic header, the BAT, any block,
                // or the trailing footer. Otherwise a guest read is served
                // locator bytes and a guest write destroys the structure
                // other tools use to find the parent.
                //
                // The extent is `platform_data_length` bytes. The spec
                // gives `platform_data_space` in sectors and some writers
                // store bytes there, so trusting it would refuse real
                // images; the length is unambiguous.
                if footer.disk_type == DiskType::Differencing {
                    let dyn_header_end = footer.data_offset + DYN_HEADER_SIZE as u64;
                    for (loc, &on_a_block) in
                        dyn_hdr.parent_locators.iter().zip(&walked.payload_hit)
                    {
                        if loc.platform_code == [0; 4] || loc.platform_data_length == 0 {
                            continue;
                        }
                        let start = loc.platform_data_offset;
                        let end = start
                            .checked_add(loc.platform_data_length as u64)
                            .ok_or(Error::Corrupt("parent locator extent overflows"))?;
                        let overlaps = |from: u64, to: u64| start < to && from < end;
                        if end > data_end
                            || overlaps(0, FOOTER_SIZE as u64)
                            || overlaps(footer.data_offset, dyn_header_end)
                            || overlaps(dyn_hdr.table_offset, table_end)
                        {
                            return Err(Error::Corrupt(
                                "parent locator payload overlaps the image's metadata",
                            ));
                        }
                        if on_a_block {
                            return Err(Error::Corrupt(
                                "parent locator payload overlaps a data block",
                            ));
                        }
                    }
                }

                let parent = if footer.disk_type == DiskType::Differencing {
                    let child_path = owning_path.as_deref().ok_or(Error::Unsupported(
                        "differencing VHD opened on a raw device; parent resolution needs a path",
                    ))?;
                    Some(Box::new(open_parent(
                        child_path,
                        &dyn_hdr,
                        depth_remaining,
                    )?))
                } else {
                    None
                };

                // The trailing footer sits at dev_size - 512, so
                // `next_alloc` (computed above, where the BAT walk needs
                // the same number) is where the next block goes: future
                // allocations land at that offset and push the footer
                // forward, assuming the device was sized to "end of data
                // + footer" — the canonical layout.

                (
                    Some(dyn_hdr),
                    Some(bat),
                    bitmap_size,
                    parent,
                    Some(next_alloc),
                )
            }
        };

        Ok(Self {
            dev,
            writable,
            footer,
            dynamic,
            bat: Mutex::new(bat),
            bitmap_size,
            parent,
            virtual_size,
            next_alloc_off: Mutex::new(next_alloc_off),
            footer_bytes,
            footer_from_mirror,
        })
    }

    /// Whether this image's trailing footer was damaged and it was opened
    /// from the footer mirror at offset 0 instead. A caller can tell a
    /// healthy image from a recovered one with this; the bytes served are
    /// the same either way.
    pub fn footer_recovered_from_mirror(&self) -> bool {
        self.footer_from_mirror
    }

    /// Create a fresh fixed-VHD at `path` with the given virtual size,
    /// then return a RW handle ready for `write_at`.
    ///
    /// File layout written:
    ///   `[virtual_size_bytes of sparse zero][512-byte fixed footer]`
    ///
    /// `virtual_size_bytes` must be sector-aligned (a multiple of 512);
    /// otherwise [`Error::Corrupt`] is returned.
    ///
    /// The image is created at
    /// [`crate::footer_build::size_with_exact_geometry`]
    /// of the request: rounded up, as qemu-img does, so the footer's CHS
    /// geometry and `current_size` describe the same disk. Check
    /// [`VhdReader::virtual_size`] on the result for the size created.
    ///
    /// ABOVE THE CHS CEILING THE TWO CANNOT AGREE, and that is kept rather
    /// than refused. A request larger than `65535 * 16 * 255` sectors
    /// (about 127.5 GiB) is created at exactly its own size with the geometry
    /// saturated at 65535/16/255, so `current_size` is the only field that
    /// describes the disk and a reader that sizes it from CHS sees at most
    /// the ceiling. It is what `qemu-img create -f vpc -o subformat=fixed`
    /// writes (measured at 200 GiB: CHS 65535/16/255, `current_size`
    /// 214,748,364,800, `qemu-img info` reports 200 GiB). Refusing would
    /// cap fixed images far below the format's own size limit. The data area is
    /// allocated via [`std::fs::File::set_len`], which leaves the
    /// region sparse on filesystems that support it (APFS, ext4, NTFS,
    /// XFS, ZFS) — no explicit zero-fill is performed.
    pub fn create_fixed<P: AsRef<Path>>(path: P, virtual_size_bytes: u64) -> Result<Self> {
        if virtual_size_bytes == 0 || !virtual_size_bytes.is_multiple_of(SECTOR_SIZE) {
            return Err(Error::Corrupt(
                "create_fixed: virtual_size must be a positive multiple of 512",
            ));
        }

        // Create + truncate + RW.
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(path.as_ref())?;

        let virtual_size_bytes = size_with_exact_geometry(virtual_size_bytes);
        let total_len = virtual_size_bytes
            .checked_add(FOOTER_SIZE as u64)
            .ok_or(Error::Corrupt("create_fixed: size overflow"))?;
        file.set_len(total_len)?;

        // Write the footer at the trailing 512-byte slot.
        let footer_bytes = build_fixed_footer(virtual_size_bytes);
        file.seek(SeekFrom::Start(virtual_size_bytes))?;
        file.write_all(&footer_bytes)?;
        file.sync_data()?;
        // Drop our handle and re-open via the standard open path so the
        // returned reader walks the same code as any other fixed VHD.
        drop(file);

        Self::open_rw(path.as_ref())
    }

    /// Create a fresh, empty dynamic VHD at `path` with `block_size`-byte
    /// blocks, and open it read-write.
    ///
    /// The layout is the one `qemu-img create -f vpc` writes: a copy of the
    /// footer at 0, the dynamic header at 512, the BAT at 1536 with every
    /// entry unallocated, and the footer after the BAT. Nothing past that
    /// is allocated; `write_at` allocates blocks as it reaches them.
    ///
    /// `virtual_size_bytes` is rounded up as [`VhdReader::create_fixed`]
    /// rounds it. `block_size` must be a power of two of at least 512
    /// bytes; 2 MiB is the format's usual choice.
    pub fn create_dynamic<P: AsRef<Path>>(
        path: P,
        virtual_size_bytes: u64,
        block_size: u32,
    ) -> Result<Self> {
        if virtual_size_bytes == 0 || !virtual_size_bytes.is_multiple_of(SECTOR_SIZE) {
            return Err(Error::Corrupt(
                "create_dynamic: virtual_size must be a positive multiple of 512",
            ));
        }
        if !block_size.is_power_of_two() || u64::from(block_size) < SECTOR_SIZE {
            return Err(Error::Corrupt(
                "create_dynamic: block_size must be a power of two of at least 512",
            ));
        }
        let virtual_size_bytes = size_with_exact_geometry(virtual_size_bytes);
        let entries = u32::try_from(virtual_size_bytes.div_ceil(u64::from(block_size)))
            .map_err(|_| Error::Corrupt("create_dynamic: more blocks than a BAT can index"))?;
        // EVERY OPEN OF THE IMAGE WALKS THE WHOLE BAT, this one included,
        // and other tools hold it in memory, so its size is bounded here,
        // before a file exists. A 1 TiB disk in 512-byte blocks would be
        // an 8 GiB table.
        if entries > MAX_CREATE_BAT_ENTRIES {
            return Err(Error::Corrupt(
                "create_dynamic: the block table would exceed 64 MiB; use a larger block size",
            ));
        }

        const HEADER_OFFSET: u64 = SECTOR_SIZE;
        let table_offset = HEADER_OFFSET + DYN_HEADER_SIZE as u64;
        let table_len = (u64::from(entries) * 4).div_ceil(SECTOR_SIZE) * SECTOR_SIZE;
        let footer_at = table_offset + table_len;

        let footer = build_dynamic_footer(virtual_size_bytes, HEADER_OFFSET);
        let header = crate::dynamic::build_dynamic_header(table_offset, entries, block_size);

        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(path.as_ref())?;
        file.set_len(footer_at + FOOTER_SIZE as u64)?;
        for (at, bytes) in [
            (0, &footer[..]),
            (HEADER_OFFSET, &header[..]),
            (footer_at, &footer[..]),
        ] {
            file.seek(SeekFrom::Start(at))?;
            file.write_all(bytes)?;
        }
        // Every entry unallocated, written a chunk at a time.
        let chunk = vec![0xFFu8; (1 << 20).min(table_len as usize)];
        file.seek(SeekFrom::Start(table_offset))?;
        let mut left = table_len;
        while left > 0 {
            let n = left.min(chunk.len() as u64) as usize;
            file.write_all(&chunk[..n])?;
            left -= n as u64;
        }
        file.sync_data()?;
        drop(file);

        Self::open_rw(path.as_ref())
    }

    /// Create a fresh, empty differencing VHD at `path` whose parent is
    /// `parent_path`, and open it read-write.
    ///
    /// The parent is opened read-only and must be a valid VHD of the same
    /// virtual size as the child (after the request is rounded up to a
    /// whole CHS geometry). Its file name is stored in the child's dynamic
    /// header as UTF-16BE and must fit the field's 512 bytes; the parent
    /// is resolved beside the child by that name, exactly as
    /// [`VhdReader::open`] resolves a differencing image's parent.
    ///
    /// The layout is a dynamic image's: a footer copy at offset 0, the
    /// dynamic header at 512 carrying the parent's `unique_id` and file
    /// name, the BAT at 1536 with every entry unallocated, and the
    /// trailing footer at the end. The footer has `disk_type =
    /// Differencing` and both footer and header carry valid checksums.
    /// The image is built beside `path` and renamed over it only when
    /// complete, so a refusal or failure leaves no half-created file
    /// behind.
    pub fn create_differencing<P: AsRef<Path>, Q: AsRef<Path>>(
        path: P,
        parent_path: Q,
        virtual_size_bytes: u64,
        block_size: u32,
    ) -> Result<Self> {
        let path = path.as_ref();
        let parent_path = parent_path.as_ref();
        if virtual_size_bytes == 0 || !virtual_size_bytes.is_multiple_of(SECTOR_SIZE) {
            return Err(Error::Corrupt(
                "create_differencing: virtual_size must be a positive multiple of 512",
            ));
        }
        if !block_size.is_power_of_two() || u64::from(block_size) < SECTOR_SIZE {
            return Err(Error::Corrupt(
                "create_differencing: block_size must be a power of two of at least 512",
            ));
        }
        let virtual_size_bytes = size_with_exact_geometry(virtual_size_bytes);
        let entries = u32::try_from(virtual_size_bytes.div_ceil(u64::from(block_size)))
            .map_err(|_| Error::Corrupt("create_differencing: more blocks than a BAT can index"))?;
        if entries > MAX_CREATE_BAT_ENTRIES {
            return Err(Error::Corrupt(
                "create_differencing: the block table would exceed 64 MiB; use a larger block size",
            ));
        }
        let parent_name =
            parent_path
                .file_name()
                .and_then(|n| n.to_str())
                .ok_or(Error::Corrupt(
                    "create_differencing: the parent path has no UTF-8 file name",
                ))?;
        parent_file_name(parent_name)?;
        if parent_name.encode_utf16().count() * 2
            > crate::format::dynamic_offsets::PARENT_UNICODE_NAME.len()
        {
            return Err(Error::Corrupt(
                "create_differencing: the parent's file name is longer than 512 UTF-16 bytes",
            ));
        }
        let parent = Self::open(parent_path)?;
        if parent.virtual_size() != virtual_size_bytes {
            return Err(Error::Custom(format!(
                "create_differencing: virtual_size {} does not match the parent's {}",
                virtual_size_bytes,
                parent.virtual_size()
            )));
        }
        let parent_id = parent.footer().unique_id;
        drop(parent);

        const HEADER_OFFSET: u64 = SECTOR_SIZE;
        let table_offset = HEADER_OFFSET + DYN_HEADER_SIZE as u64;
        let table_len = (u64::from(entries) * 4).div_ceil(SECTOR_SIZE) * SECTOR_SIZE;
        let footer_at = table_offset + table_len;
        let footer = build_differencing_footer(virtual_size_bytes, HEADER_OFFSET);
        let header = crate::dynamic::build_differencing_header(
            table_offset,
            entries,
            block_size,
            parent_id,
            parent_name,
        )?;

        let tmp = Self::temp_path(path, "create");
        let built = (|| -> Result<()> {
            let mut file = OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .open(&tmp)?;
            file.set_len(footer_at + FOOTER_SIZE as u64)?;
            for (at, bytes) in [
                (0, &footer[..]),
                (HEADER_OFFSET, &header[..]),
                (footer_at, &footer[..]),
            ] {
                file.seek(SeekFrom::Start(at))?;
                file.write_all(bytes)?;
            }
            let chunk = vec![0xFFu8; (1 << 20).min(table_len as usize)];
            file.seek(SeekFrom::Start(table_offset))?;
            let mut left = table_len;
            while left > 0 {
                let n = left.min(chunk.len() as u64) as usize;
                file.write_all(&chunk[..n])?;
                left -= n as u64;
            }
            file.sync_data()?;
            Ok(())
        })();
        if let Err(e) = built {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
        // Open the finished image beside the child's name before it takes
        // its place: a parent that does not resolve beside the child is
        // refused here, leaving no file and whatever was at `path` untouched.
        if let Err(e) = Self::open_rw(&tmp) {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
        if let Err(e) = std::fs::rename(&tmp, path) {
            let _ = std::fs::remove_file(&tmp);
            return Err(e.into());
        }
        Self::open_rw(path)
    }

    /// Grow the VHD at `path` to at least `virtual_size_bytes` and open
    /// it read-write.
    ///
    /// The size is validated as a positive multiple of 512 and rounded up
    /// as [`VhdReader::create_fixed`] and [`VhdReader::create_dynamic`]
    /// round it, so the footer's CHS geometry describes it exactly. The
    /// footer mirror (for dynamic images) and trailing footer are rewritten
    /// with valid checksums, `current_size` takes the new virtual size,
    /// and `original_size`, `unique_id`, timestamp and every existing
    /// guest byte are preserved.
    ///
    /// **Only growth is supported.** A request at or below the current
    /// virtual size is refused before anything is written, because
    /// shrinking could discard guest or allocated block bytes. A
    /// differencing image is also refused: its virtual size is bounded by
    /// its parent's. The new image is built beside `path` and renamed
    /// over it only after it is complete, so a failure leaves the
    /// original untouched and no temporary file behind.
    pub fn resize<P: AsRef<Path>>(path: P, virtual_size_bytes: u64) -> Result<Self> {
        let p = path.as_ref();
        if virtual_size_bytes == 0 || !virtual_size_bytes.is_multiple_of(SECTOR_SIZE) {
            return Err(Error::Corrupt(
                "resize: virtual_size must be a positive multiple of 512",
            ));
        }
        let src = Self::open(p)?;
        if src.disk_type() == DiskType::Differencing {
            return Err(Error::Unsupported(
                "resize: a differencing image's size is fixed by its parent",
            ));
        }
        let old_size = src.virtual_size();
        if virtual_size_bytes <= old_size {
            return Err(Error::Corrupt(
                "resize: shrinking is refused; a VHD only grows",
            ));
        }
        let new_size = size_with_exact_geometry(virtual_size_bytes);
        let tmp = Self::resize_temp_path(p);
        let built = (|| -> Result<()> {
            let mut out = OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .open(&tmp)?;
            let new_footer = resize_footer(&src.footer_bytes, new_size);
            match src.disk_type() {
                DiskType::Fixed => {
                    let total = new_size
                        .checked_add(FOOTER_SIZE as u64)
                        .ok_or(Error::Corrupt("resize: size overflow"))?;
                    out.set_len(total)?;
                    let mut buf = vec![0u8; 1 << 20];
                    let mut at = 0u64;
                    while at < old_size {
                        let n = ((old_size - at) as usize).min(buf.len());
                        src.read_at(at, &mut buf[..n])?;
                        out.seek(SeekFrom::Start(at))?;
                        out.write_all(&buf[..n])?;
                        at += n as u64;
                    }
                    out.seek(SeekFrom::Start(new_size))?;
                    out.write_all(&new_footer)?;
                }
                DiskType::Dynamic => {
                    let dyn_hdr = src.dynamic.as_ref().ok_or(Error::Corrupt(
                        "resize: dynamic image has no dynamic header",
                    ))?;
                    let block_size = dyn_hdr.block_size as u64;
                    let bitmap_size = src.bitmap_size;
                    let block_total = bitmap_size
                        .checked_add(block_size)
                        .ok_or(Error::Corrupt("resize: block extent overflows"))?;
                    let needed = u32::try_from(new_size.div_ceil(block_size))
                        .map_err(|_| Error::Corrupt("resize: more blocks than a BAT can index"))?;
                    let entries = needed.max(dyn_hdr.max_table_entries);
                    if entries > MAX_CREATE_BAT_ENTRIES {
                        return Err(Error::Corrupt(
                            "resize: the block table would exceed 64 MiB; use a larger block size",
                        ));
                    }
                    let data_offset = src.footer.data_offset;
                    if data_offset == u64::MAX {
                        return Err(Error::Corrupt("resize: dynamic image has no data_offset"));
                    }
                    let header_end = data_offset
                        .checked_add(DYN_HEADER_SIZE as u64)
                        .ok_or(Error::Corrupt("resize: dynamic header extent overflows"))?;
                    let table_offset = header_end.div_ceil(SECTOR_SIZE) * SECTOR_SIZE;
                    let table_len = (u64::from(entries) * 4).div_ceil(SECTOR_SIZE) * SECTOR_SIZE;
                    let data_start = table_offset
                        .checked_add(table_len)
                        .ok_or(Error::Corrupt("resize: BAT extent overflows"))?;

                    let mut hdr_bytes = [0u8; DYN_HEADER_SIZE];
                    src.dev_read(data_offset, &mut hdr_bytes)?;
                    let new_hdr = resize_dynamic_header(&hdr_bytes, table_offset, entries);

                    out.set_len(data_start)?;
                    out.seek(SeekFrom::Start(0))?;
                    out.write_all(&new_footer)?;
                    out.seek(SeekFrom::Start(data_offset))?;
                    out.write_all(&new_hdr)?;

                    let old_entries = dyn_hdr.max_table_entries as usize;
                    let old_table_offset = dyn_hdr.table_offset;
                    let mut block_cursor = data_start;
                    let mut next_entry = 0usize;
                    const ENTRIES_CHUNK: usize = 16384;
                    let mut entry_buf = vec![0u8; ENTRIES_CHUNK * 4];
                    let mut block_buf = vec![0u8; 1 << 20];
                    while next_entry < old_entries {
                        let count = (old_entries - next_entry).min(ENTRIES_CHUNK);
                        let bytes = count * 4;
                        src.dev_read(
                            old_table_offset + (next_entry as u64) * 4,
                            &mut entry_buf[..bytes],
                        )?;
                        for slot in entry_buf[..bytes].chunks_exact_mut(4) {
                            let entry = u32::from_be_bytes([slot[0], slot[1], slot[2], slot[3]]);
                            if entry == BAT_UNALLOCATED {
                                continue;
                            }
                            let old_block_off = u64::from(entry) * SECTOR_SIZE;
                            let new_entry = bat_entry_for(block_cursor)?;
                            let mut copied = 0u64;
                            while copied < block_total {
                                let n = ((block_total - copied) as usize).min(block_buf.len());
                                src.dev_read(old_block_off + copied, &mut block_buf[..n])?;
                                out.seek(SeekFrom::Start(block_cursor + copied))?;
                                out.write_all(&block_buf[..n])?;
                                copied += n as u64;
                            }
                            slot.copy_from_slice(&new_entry.to_be_bytes());
                            block_cursor = block_cursor
                                .checked_add(block_total)
                                .ok_or(Error::Corrupt("resize: block extent overflows"))?;
                        }
                        out.seek(SeekFrom::Start(table_offset + (next_entry as u64) * 4))?;
                        out.write_all(&entry_buf[..bytes])?;
                        next_entry += count;
                    }

                    let done_bytes = (next_entry as u64) * 4;
                    let fill =
                        vec![0xFFu8; table_len.saturating_sub(done_bytes).min(1 << 20) as usize];
                    out.seek(SeekFrom::Start(table_offset + done_bytes))?;
                    let mut left = table_len - done_bytes;
                    while left > 0 {
                        let n = left.min(fill.len() as u64) as usize;
                        out.write_all(&fill[..n])?;
                        left -= n as u64;
                    }
                    out.seek(SeekFrom::Start(block_cursor))?;
                    out.write_all(&new_footer)?;
                    out.set_len(block_cursor + FOOTER_SIZE as u64)?;
                }
                DiskType::Differencing => unreachable!("refused above"),
            }
            out.sync_all()?;
            Ok(())
        })();
        drop(src);
        if let Err(e) = built {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
        if let Err(e) = std::fs::rename(&tmp, p) {
            let _ = std::fs::remove_file(&tmp);
            return Err(e.into());
        }
        Self::open_rw(p)
    }

    fn temp_path(path: &Path, what: &str) -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let mut name = path
            .file_name()
            .map(|n| n.to_os_string())
            .unwrap_or_default();
        name.push(format!(".{what}-{}-{n}.tmp", std::process::id()));
        path.with_file_name(name)
    }

    fn resize_temp_path(path: &Path) -> PathBuf {
        Self::temp_path(path, "resize")
    }

    pub fn virtual_size(&self) -> u64 {
        self.virtual_size
    }

    pub fn disk_type(&self) -> DiskType {
        self.footer.disk_type
    }

    /// Block size for dynamic/differencing disks; 0 for fixed.
    pub fn block_size(&self) -> u32 {
        self.dynamic.as_ref().map(|d| d.block_size).unwrap_or(0)
    }

    pub fn has_parent(&self) -> bool {
        self.parent.is_some()
    }

    pub fn footer(&self) -> &Footer {
        &self.footer
    }

    /// The footer's 512 bytes as the image was opened from them: the
    /// trailing copy, or the mirror at offset 0 when the trailing one was
    /// damaged (see [`VhdReader::footer_recovered_from_mirror`]).
    ///
    /// The fields [`Footer`] does not decode — the CHS geometry, the
    /// creator, the timestamp, the saved-state flag — are read from here,
    /// at the offsets in [`crate::format::footer_offsets`].
    pub fn footer_bytes(&self) -> &[u8; FOOTER_SIZE] {
        &self.footer_bytes
    }

    /// Change `saved_state` in the footer, preserving every other footer
    /// field, `unique_id` and every guest byte.
    ///
    /// The updated footer, with a recomputed one's-complement checksum, is
    /// written to the trailing slot and — for a dynamic or differencing
    /// image — to the offset-0 mirror. A fixed image has no mirror and
    /// writes only its trailing footer, never over guest data. The two
    /// footer copies are written one after the other, so a failure leaves
    /// at least one valid copy for the reader's recovery; a fixed image's
    /// failed trailing write is attempted again and otherwise the old valid
    /// footer is restored. A reader opened read-only refuses with
    /// [`Error::ReadOnly`] before anything is written. Differencing images
    /// accept this footer change even though guest writes are refused.
    pub fn set_saved_state(&mut self, saved_state: bool) -> Result<()> {
        if !self.writable {
            return Err(Error::ReadOnly("reader was opened read-only"));
        }
        let old = self.footer_bytes;
        let mut new = old;
        new[crate::format::footer_offsets::SAVED_STATE] = u8::from(saved_state);
        let checksum = crate::footer::compute_checksum(&new);
        new[crate::format::footer_offsets::CHECKSUM].copy_from_slice(&checksum.to_be_bytes());

        let tail = self
            .dev
            .size_bytes()
            .checked_sub(FOOTER_SIZE as u64)
            .ok_or(Error::Corrupt("device is shorter than one footer"))?;
        if let Err(first) = self.dev_write(tail, &new) {
            if self.dev_write(tail, &new).is_err() {
                let _ = self.dev_write(tail, &old);
                return Err(first);
            }
        }
        if matches!(
            self.footer.disk_type,
            DiskType::Dynamic | DiskType::Differencing
        ) {
            if let Err(first) = self.dev_write(0, &new) {
                if self.dev_write(0, &new).is_err() {
                    let _ = self.dev_write(0, &old);
                    self.footer_bytes = new;
                    self.footer_from_mirror = false;
                    let _ = self.dev_flush();
                    return Err(first);
                }
            }
        }
        self.footer_bytes = new;
        self.footer_from_mirror = false;
        self.dev_flush()
    }

    /// The dynamic header of a dynamic or differencing image: block size,
    /// table size, and for a differencing image the parent's name and
    /// unique id. `None` for a fixed image, which has none.
    pub fn dynamic_header(&self) -> Option<&DynamicHeader> {
        self.dynamic.as_ref()
    }

    /// Read exactly `buf.len()` bytes starting at virtual `offset`.
    pub fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        let len = buf.len() as u64;
        if len == 0 {
            return Ok(());
        }
        let end = offset
            .checked_add(len)
            .ok_or(Error::Corrupt("offset+len overflow"))?;
        if end > self.virtual_size {
            return Err(Error::OutOfBounds {
                offset,
                len,
                size: self.virtual_size,
            });
        }

        match self.footer.disk_type {
            DiskType::Fixed => self.read_fixed(offset, buf),
            DiskType::Dynamic | DiskType::Differencing => self.read_sparse(offset, buf),
        }
    }

    fn read_fixed(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        // Fixed VHDs are 1:1: virtual offset == host offset.
        self.dev_read(offset, buf)
    }

    /// True only when the underlying device was opened RW. Fixed,
    /// dynamic and differencing images all have a write path.
    pub fn writable(&self) -> bool {
        self.writable
    }

    /// Write exactly `buf.len()` bytes starting at virtual `offset`.
    /// Supported on fixed, dynamic and differencing VHDs. A differencing
    /// child marks only the sectors written in its block bitmap, so every
    /// other sector still reads through to its parent.
    ///
    /// Safe to call from several threads on one shared reader — which
    /// is not a courtesy, it is forced: this type is `Sync`, this
    /// method takes `&self`, and the C ABI hands the reader out inside
    /// an `Arc`, so there is no way to hand a caller a single-writer
    /// handle even if we wanted to. On a dynamic image the internal
    /// bookkeeping (block allocation and the per-block sector bitmap)
    /// is serialised for that reason (see `write_sparse`). Two writes
    /// to *overlapping* byte
    /// ranges still race with each other for which bytes win, exactly
    /// as two writes to one file descriptor would — the guarantee here
    /// is that the image structure stays consistent and that no
    /// non-overlapping write is lost.
    pub fn write_at(&self, offset: u64, buf: &[u8]) -> Result<()> {
        if !self.writable {
            return Err(Error::ReadOnly("reader was opened read-only"));
        }
        let len = buf.len() as u64;
        if len == 0 {
            return Ok(());
        }
        let end = offset
            .checked_add(len)
            .ok_or(Error::Corrupt("offset+len overflow"))?;
        if end > self.virtual_size {
            return Err(Error::OutOfBounds {
                offset,
                len,
                size: self.virtual_size,
            });
        }

        match self.footer.disk_type {
            DiskType::Fixed => {
                // Fixed VHDs are 1:1: virtual offset == host offset.
                // The footer sits at host offset == virtual_size and is
                // implicitly off-limits because the bounds check above
                // rejects writes past virtual_size.
                self.dev_write(offset, buf)
            }
            DiskType::Dynamic | DiskType::Differencing => self.write_sparse(offset, buf),
        }
    }

    /// Sync the underlying device to stable storage. Read-only returns
    /// `Ok(())` so callers can flush opportunistically without checking
    /// mode first.
    pub fn flush_writes(&self) -> Result<()> {
        if !self.writable {
            return Ok(());
        }
        self.dev_flush()
    }

    // ------------------------------------------------------------------
    // Device adapters — central place to lift fs_core::Error into
    // crate::Error.
    // ------------------------------------------------------------------

    fn dev_read(&self, off: u64, buf: &mut [u8]) -> Result<()> {
        self.dev.read_at(off, buf).map_err(fs_core_to_vhd_error)
    }

    fn dev_write(&self, off: u64, buf: &[u8]) -> Result<()> {
        self.dev.write_at(off, buf).map_err(fs_core_to_vhd_error)
    }

    fn dev_flush(&self) -> Result<()> {
        self.dev.flush().map_err(fs_core_to_vhd_error)
    }

    /// Make the device long enough that a write ending at `end` lands.
    ///
    /// # WHY THIS EXISTS AT ALL
    ///
    /// `write_at` used to extend a `FileDevice` implicitly, and that is
    /// how this format allocated: write the new block past the old end,
    /// then record where it went. `rust-fs-core` withdrew that (#75), and
    /// correctly -- the file grew while `size_bytes()` went on reporting
    /// the length taken at open, so a caching device could hold bytes no
    /// bounded read could reach (rust-fs-core#70). `set_len` is the
    /// replacement: growth that says so, and moves the reported length
    /// with it.
    ///
    /// # IT ONLY EVER GROWS
    ///
    /// `BlockDevice::set_len` *sets*: a smaller `new_len` truncates,
    /// exactly as [`std::fs::File::set_len`] does. Nothing in this crate
    /// wants that -- an allocation appends -- so the current length is
    /// read first and a device already long enough is left alone. That
    /// also keeps a writable but fixed-length device (a block device
    /// node, a pre-sized image) working for every allocation that fits
    /// inside it, instead of failing on a `set_len` it never needed.
    fn dev_grow_to(&self, end: u64) -> Result<()> {
        if self.dev.size_bytes() >= end {
            return Ok(());
        }
        self.dev.set_len(end).map_err(fs_core_to_vhd_error)
    }

    /// Is the sector at `sector_in_block` present in this image?
    ///
    /// # The bit order is the format's, not an arbitrary choice
    ///
    /// A block's bitmap is **MSB-first**: sector 0 is bit 7 of byte 0,
    /// sector 7 is bit 0 of byte 0, sector 8 is bit 7 of byte 1. That
    /// is what `7 - (n % 8)` says, and it is the single fact the read
    /// and write paths have to agree on — they were open-coding it
    /// separately, with different bounds discipline, which reads like
    /// one of them is wrong.
    ///
    /// # Why there is no bounds check
    ///
    /// [`DynamicHeader::bitmap_size_bytes`] derives the bitmap from
    /// `block_size`: one bit per sector, rounded up to a whole sector.
    /// So a bitmap always covers every sector its block can hold, and
    /// an index past the end would mean a caller had asked about a
    /// sector outside the block — a bug here, not corrupt input.
    ///
    /// # Panics
    ///
    /// If `sector_in_block` is outside the block, which the above says
    /// cannot happen. Panicking beats returning `false`: a silent
    /// `false` reads as "this sector is a hole" and hands the caller
    /// zeroes for data that exists.
    fn bitmap_get(bitmap: &[u8], sector_in_block: u64) -> bool {
        let byte = (sector_in_block / 8) as usize;
        let bit = 7 - (sector_in_block % 8) as u8;
        (bitmap[byte] >> bit) & 1 == 1
    }

    /// Mark the sector at `sector_in_block` present.
    ///
    /// Same MSB-first ordering, same sizing argument, as
    /// [`Self::bitmap_get`].
    ///
    /// # Panics
    ///
    /// If `sector_in_block` is outside the block. The write path used
    /// to return `Error::Corrupt("bitmap index out of range")` here,
    /// which named the input as the fault; the input has nothing to do
    /// with it, since the bitmap's size comes from the block size and
    /// the sector comes from a caller's offset.
    fn bitmap_set(bitmap: &mut [u8], sector_in_block: u64) {
        let byte = (sector_in_block / 8) as usize;
        let bit = 7 - (sector_in_block % 8) as u8;
        bitmap[byte] |= 1 << bit;
    }

    fn read_sparse(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        let dyn_hdr = self
            .dynamic
            .as_ref()
            .ok_or(Error::Corrupt("sparse read but no dynamic header"))?;

        let block_size = dyn_hdr.block_size as u64;
        let block_mask = block_size - 1;
        let bitmap_size = self.bitmap_size;

        // Walk sector-by-sector. Each sector either: (a) lives in this
        // image's data area (bitmap bit set), (b) reads as zero (bitmap
        // bit clear, no parent), or (c) defers to the parent (bitmap
        // bit clear, parent present).
        let mut cursor = offset;
        let end = offset + buf.len() as u64;
        let mut written = 0usize;

        while cursor < end {
            let in_block = cursor & block_mask;
            let block_idx = (cursor / block_size) as usize;
            let bytes_remaining_in_block = block_size - in_block;
            let chunk_len = std::cmp::min(bytes_remaining_in_block, end - cursor) as usize;

            let bat_entry = self
                .bat
                .lock()
                .unwrap()
                .as_mut()
                .ok_or(Error::Corrupt("sparse read but no BAT"))?
                .entry(&*self.dev, block_idx)?;

            if bat_entry == BAT_UNALLOCATED {
                // No block on disk — defer entirely.
                let dst = &mut buf[written..written + chunk_len];
                self.read_block_unallocated(cursor, dst)?;
                cursor += chunk_len as u64;
                written += chunk_len;
                continue;
            }

            let block_host_off = bat_entry as u64 * SECTOR_SIZE;
            // Read the bitmap once for this block.
            let mut bitmap = vec![0u8; bitmap_size as usize];
            self.dev_read(block_host_off, &mut bitmap)?;

            // Within this block, walk RUNS of sectors that share a
            // bitmap bit: each run is one device read (or one deferral),
            // not one per sector. A fully-present 2 MiB block used to be
            // 4,096 reads of 512 bytes each.
            let mut block_cursor = in_block;
            let block_end = in_block + chunk_len as u64;
            while block_cursor < block_end {
                let sector_in_block = block_cursor / SECTOR_SIZE;
                let in_sector = block_cursor & (SECTOR_SIZE - 1);
                let bit_set = Self::bitmap_get(&bitmap, sector_in_block);
                let last_sector = (block_end - 1) / SECTOR_SIZE;
                let mut run_end_sector = sector_in_block + 1;
                while run_end_sector <= last_sector
                    && Self::bitmap_get(&bitmap, run_end_sector) == bit_set
                {
                    run_end_sector += 1;
                }
                let slice_len = std::cmp::min(
                    run_end_sector * SECTOR_SIZE - block_cursor,
                    block_end - block_cursor,
                ) as usize;

                let dst = &mut buf[written..written + slice_len];
                if bit_set {
                    // Sector lives at: bat_entry * 512 + bitmap_size +
                    // sector_in_block * 512 + in_sector
                    let host_off =
                        block_host_off + bitmap_size + sector_in_block * SECTOR_SIZE + in_sector;
                    self.dev_read(host_off, dst)?;
                } else {
                    // Defer or zero.
                    let virt = (block_idx as u64) * block_size + block_cursor;
                    self.read_block_unallocated(virt, dst)?;
                }

                block_cursor += slice_len as u64;
                written += slice_len;
            }

            cursor += chunk_len as u64;
        }

        Ok(())
    }

    /// Resolve an unallocated read: defer to parent if present, else
    /// fill with zeros.
    fn read_block_unallocated(&self, virt: u64, dst: &mut [u8]) -> Result<()> {
        match &self.parent {
            None => {
                dst.fill(0);
                Ok(())
            }
            Some(p) => {
                let psize = p.virtual_size();
                let len = dst.len() as u64;
                if virt >= psize {
                    dst.fill(0);
                    Ok(())
                } else if virt + len > psize {
                    let n = (psize - virt) as usize;
                    p.read_at(virt, &mut dst[..n])?;
                    dst[n..].fill(0);
                    Ok(())
                } else {
                    p.read_at(virt, dst)
                }
            }
        }
    }

    // ------------------------------------------------------------------
    // Dynamic write path
    // ------------------------------------------------------------------

    /// Write into a dynamic VHD. For each block in the affected range:
    ///   - If the BAT entry is unallocated, allocate a fresh block at
    ///     the file tail (bitmap precedes data), update the BAT, then
    ///     rewrite the trailing footer mirror.
    ///   - Splice the user's bytes into the block, mark the touched
    ///     sectors in the bitmap.
    ///
    /// Crash-safety order for a block that has to be allocated: the
    /// allocation lands first — zeroed block, then BAT entry, then
    /// footer mirror, with the detail on
    /// [`VhdReader::allocate_block_locked`] — and only then the
    /// caller's bytes and the bitmap bits that make them visible, with
    /// a `dev.flush()` between steps. A crash part-way leaves the BAT
    /// entry still unallocated, or the BAT updated with a stale footer
    /// mirror; both keep the image readable (the leaked tail bytes are
    /// recoverable by a disk-image checker, and on re-open the next
    /// allocation overwrites them).
    ///
    /// ## Concurrent writers
    ///
    /// `VhdReader` is `Sync`, `write_at` takes `&self`, and `capi.rs`
    /// hands the reader out inside an `Arc`, so this function has to
    /// work when two threads are inside it at once. It does, and the
    /// mechanism is blunt: `self.bat` is held for the whole of one
    /// block's write, so blocks are mutated one at a time image-wide.
    /// Sparse writes therefore serialise. They already `fsync` per
    /// block, so the lock is not what makes them slow, and one lock is
    /// the version of this that is obviously correct.
    fn write_sparse(&self, offset: u64, buf: &[u8]) -> Result<()> {
        let dyn_hdr = self
            .dynamic
            .as_ref()
            .ok_or(Error::Corrupt("sparse write but no dynamic header"))?;

        let block_size = dyn_hdr.block_size as u64;
        let block_mask = block_size - 1;
        let bitmap_size = self.bitmap_size;

        let mut cursor = offset;
        let end = offset + buf.len() as u64;
        let mut written = 0usize;

        while cursor < end {
            let in_block = cursor & block_mask;
            let block_idx = (cursor / block_size) as usize;
            let bytes_remaining_in_block = block_size - in_block;
            let chunk_len = std::cmp::min(bytes_remaining_in_block, end - cursor) as usize;

            // Everything below runs under one lock hold, because two
            // check-then-act sequences live in it and neither survives
            // another writer acting in the gap:
            //
            //   * "is this BAT entry unallocated, and if so allocate a
            //     block for it" — two threads writing into the same
            //     unallocated block would both read BAT_UNALLOCATED and
            //     both allocate. One BAT entry wins; the loser's block
            //     is orphaned in the file with the loser's payload
            //     inside it, and that write is silently lost.
            //   * "read the sector bitmap, set some bits, write it
            //     back" in set_bitmap_range — two threads writing
            //     different sectors of one block would read the same
            //     bitmap and the second write-back would drop the
            //     first's bits. The payload bytes land, but the bitmap
            //     says those sectors were never written, so they read
            //     back as zero.
            //
            // Releasing the lock between the read and the allocation —
            // which is what this used to do, in the name of not holding
            // it across device I/O — is exactly the gap the first of
            // those needs.
            let mut bat_guard = self.bat.lock().unwrap();
            let bat_entry = bat_guard
                .as_mut()
                .ok_or(Error::Corrupt("sparse write but no BAT"))?
                .entry(&*self.dev, block_idx)?;

            let block_host_off = if bat_entry == BAT_UNALLOCATED {
                self.allocate_block_locked(&mut bat_guard, block_idx)?
            } else {
                bat_entry as u64 * SECTOR_SIZE
            };

            // Before the payload lands, give the parts of any
            // partly-covered sector the contents a reader sees there
            // today — because the bitmap bits set below publish whole
            // sectors, not the byte range the caller asked for.
            self.define_partial_sectors(block_host_off, block_idx, in_block, chunk_len as u64)?;

            // Splice the user payload into the block at [in_block,
            // in_block + chunk_len).
            let src = &buf[written..written + chunk_len];
            let data_off = block_host_off + bitmap_size + in_block;
            self.dev_write(data_off, src)?;

            // Mark the touched sectors in the bitmap.
            self.set_bitmap_range(block_host_off, in_block, chunk_len as u64)?;
            self.dev_flush()?;
            drop(bat_guard);

            cursor += chunk_len as u64;
            written += chunk_len;
        }

        Ok(())
    }

    /// Allocate a fresh block at the device tail, point BAT entry
    /// `block_idx` at it, push the trailing footer mirror past it.
    /// Returns the host offset where the new block's bitmap starts.
    ///
    /// Callable only with the BAT lock already held; `bat_guard` is
    /// that lock. Taking it by `&mut` rather than re-locking inside is
    /// what makes it a compile-time fact that the caller's "this entry
    /// is unallocated" test and the allocation below cannot be
    /// separated by another writer — and it makes this the only code
    /// that touches `next_alloc_off`, so the tail needs no lock
    /// discipline of its own beyond "under `bat`".
    ///
    /// Crash-safety order:
    ///   0. Check the BAT can name the new block, then write the trailing
    ///      footer at the new tail, past the block.
    ///      → flush
    ///   1. Zero-init the new block's bitmap+data range on disk
    ///      (so a partial subsequent step can't expose old tail bytes).
    ///      → flush
    ///   2. Update the in-file BAT entry.
    ///      → flush
    ///
    /// Step 0 comes first because the first block's range starts on the
    /// old footer: with the footer rewritten last, any failure in between
    /// left a file ending in no footer (#54). Now the file ends in a valid
    /// footer at every instant.
    ///
    /// The tail is *read* before step 0 and *advanced* between steps 1
    /// and 2, and that placement is the whole of the failure handling —
    /// there is no rollback, because the commit point is the last
    /// moment the space is provably free rather than a guess made
    /// afterwards:
    ///
    ///   * Fail in step 0 or 1 and the tail never moved. All that is out
    ///     there is a range nothing references, in front of a footer,
    ///     and the next allocation reuses the same offset.
    ///   * Fail in step 2 and the tail has already moved.
    ///     From the moment the BAT write is issued the entry may be on
    ///     the device whatever the call returns, so the range has to be
    ///     treated as live and never handed out again. The block leaks;
    ///     a disk-image checker recovers it, and unlike aliasing it
    ///     costs no data.
    ///
    /// The version this replaces reserved the tail up front and, on a
    /// step-1 failure, "rolled back" by assigning the tail an absolute
    /// value — its own pre-advance offset. That is not an undo: it
    /// discards any reservation another thread made in between, and the
    /// next allocation then writes over a block already in use. Steps 2
    /// and 3 had no unwind at all and left the tail advanced past a
    /// block that was never published.
    fn allocate_block_locked(
        &self,
        bat_guard: &mut std::sync::MutexGuard<'_, Option<Bat>>,
        block_idx: usize,
    ) -> Result<u64> {
        let dyn_hdr = self
            .dynamic
            .as_ref()
            .ok_or(Error::Corrupt("allocate but no dynamic header"))?;
        let block_size = dyn_hdr.block_size as u64;
        let bitmap_size = self.bitmap_size;
        let block_total = bitmap_size + block_size;

        // Where the next block goes. Read, not reserved: nothing else
        // can allocate while the caller holds the BAT lock, so the
        // offset stays ours until we commit it below.
        let new_block_off = {
            let tail = self.next_alloc_off.lock().unwrap();
            tail.ok_or(Error::Corrupt("allocate but no tail offset (fixed?)"))?
        };

        // A VALID TRAILING FOOTER AT EVERY INSTANT (#54). The first
        // allocation's range begins exactly on the trailing footer, and
        // the footer used to be put back only as the last step, so every
        // failure in between -- a refused BAT entry, a short write while
        // zeroing, a failed BAT write -- left a file that ended in no
        // footer at all.
        //
        // So the entry is validated before anything is written, and the
        // footer's new copy is written and flushed PAST the block before
        // the old one is zeroed over. A failure after that leaves a longer
        // file with a good footer and an unreferenced range in front of
        // it: the leak the design already accepts below, without the
        // window in which the image had no footer.
        let bat_value = bat_entry_for(new_block_off)?;
        let new_footer_off = new_block_off + block_total;

        // MAKE ROOM FIRST: NOTHING BELOW EXTENDS THE FILE BY WRITING PAST
        // ITS END ANY MORE (#99).
        //
        // `rust-fs-core` 0.2.12 is where an allocation stops being an
        // implicit `ftruncate` hidden inside a write. `write_at` refuses
        // anything ending past `size_bytes()`, so the footer's new copy --
        // the first write below, and the one that used to do the growing --
        // comes back `OutOfBounds` on an unchanged image.
        //
        // THE LENGTH IS THE FOOTER'S END, NOT THE BLOCK'S, AND THE
        // DIFFERENCE IS NOT A ROUNDING. The refusal it replaces reported
        // `OutOfBounds { offset: 7168, len: 512, size: 3072 }`: the
        // allocation begins at 3072, which is the old end, and the write
        // that lands is 4096 bytes further on. Growing to the end of the
        // range being written would leave the whole block unreachable. The
        // file has to reach past everything this allocation touches, and
        // the trailing footer is the last of it.
        //
        // Doing it here rather than at each write also covers the zero-init
        // loop and the BAT entry below: both land under `new_footer_off`.
        let new_end = new_footer_off
            .checked_add(FOOTER_SIZE as u64)
            .ok_or(Error::Corrupt("allocation runs past the end of the device"))?;
        self.dev_grow_to(new_end)?;

        // A SHORT WRITE HERE IS THE ONE FAILURE THE ORDER CANNOT ABSORB. The
        // footer's new copy extends the file, and a write that lands part of
        // it leaves the file ending mid-sector with no footer at the end --
        // the state this reordering exists to prevent. A `BlockDevice`
        // cannot be truncated back, so the only repair it offers is one more
        // complete write over the same range; if that fails too, the error
        // is the first one (Greptile on #81).
        if let Err(first) = self.dev_write(new_footer_off, &self.footer_bytes) {
            self.dev_write(new_footer_off, &self.footer_bytes)
                .map_err(|_| first)?;
        }
        self.dev_flush()?;

        // Step 1: zero-init bitmap + data area at the new tail. The
        // device was grown above, so every write here is inside it --
        // `write_at` no longer extends anything, and on a device that
        // refused to grow this function has already returned that error.
        // IN CHUNKS, not in one buffer the size of a block.
        //
        // `block_size` comes from the dynamic header, which is checked
        // for being a power of two and at least a sector and has no
        // upper bound -- neither does either BAT bound, because a
        // larger block makes the table SMALLER. So 0x8000_0000 asks for
        // a 2 GiB buffer here before writing anything.
        //
        // A megabyte is small enough that a pathological block size
        // costs time rather than memory, and large enough that the loop
        // is not the cost. The bitmap plus data area is written whole
        // either way; only the buffer is bounded.
        const ZERO_CHUNK: usize = 1024 * 1024;
        let zeros = vec![0u8; ZERO_CHUNK.min(block_total as usize)];
        let mut written = 0u64;
        while written < block_total {
            let n = (block_total - written).min(zeros.len() as u64) as usize;
            self.dev_write(new_block_off + written, &zeros[..n])?;
            written += n as u64;
        }
        self.dev_flush()?;

        // Commit the tail before step 2 is even issued. The instant
        // the BAT write goes to the device we stop being able to prove
        // the entry did not land: a write that reports an error may
        // still have reached the platter, and a flush that fails leaves
        // it in exactly the same unknown state. So this is the last
        // moment at which the space is provably free.
        //
        // Committing here leaks a block if step 2 fails. Committing
        // after step 2 would instead hand the same host range out twice
        // whenever the entry landed and the call reported failure — the
        // second allocation zeroes a range the BAT already points at.
        // A leak is recoverable by a disk-image checker; aliasing is
        // silent data loss.
        {
            let mut tail = self.next_alloc_off.lock().unwrap();
            *tail = Some(new_block_off + block_total);
        }

        // Step 2: publish the new block in the on-disk BAT. The cached
        // entry changes, through the caller's guard, only once the write
        // and its flush have succeeded, so a failed step 2 leaves this
        // reader saying "unallocated" — which is the safe direction, since
        // the next write to this block allocates afresh at the
        // already-advanced tail and overwrites the entry rather than
        // sharing a range with it.
        bat_guard
            .as_mut()
            .ok_or(Error::Corrupt("allocate but no BAT"))?
            .publish(&*self.dev, block_idx, bat_value, |at, bytes| {
                self.dev_write(at, bytes)?;
                self.dev_flush()
            })?;

        // No step 3: the footer already sits at the new tail, written
        // before the zeroing above.
        Ok(new_block_off)
    }

    /// Give the untouched parts of a partly-written sector the contents
    /// a reader sees there today, so that setting the sector's bitmap
    /// bit does not publish bytes the caller never wrote.
    ///
    /// The unit the bitmap describes is a **sector**. A clear bit means
    /// "this sector reads as zero" — or, for a differencing child,
    /// "read it from the parent". It does *not* mean the corresponding
    /// bytes in the block's data area are zero: the format leaves them
    /// undefined and a writer is free to leave anything there. So a
    /// write that starts or ends mid-sector inside a block that already
    /// exists, over a sector whose bit was clear, used to flip the rest
    /// of that sector from "reads as zero" to "reads whatever was in
    /// the file". Measured on a fixture whose block 0 is allocated with
    /// an all-clear bitmap and a data area of `0xEE`, writing 16 bytes
    /// at offset 100 and reading `[0, 512)` back:
    ///
    /// ```text
    /// before write, read@0  = [00, 00, 00, 00, 00, 00, 00, 00]
    /// after  write, [0..8]  = [ee, ee, ee, ee, ee, ee, ee, ee]
    /// bytes published that the caller never wrote: 496
    /// ```
    ///
    /// Images this crate allocated itself were never exposed, because
    /// `allocate_block_locked` zeroes the whole range first. It bites on
    /// an image somebody else allocated — which `open_rw` and
    /// `open_rw_on_device` explicitly support.
    ///
    /// Only the first and last sector of a chunk can be partly covered;
    /// everything between them is overwritten in full, so what was there
    /// does not matter.
    ///
    /// The contents come from [`VhdReader::read_block_unallocated`],
    /// which is zeros for a dynamic image and the parent's bytes for a
    /// differencing child. For a differencing child this keeps "defer to
    /// parent" from becoming "return stale leaf bytes", which are
    /// plausible rather than obviously wrong.
    fn define_partial_sectors(
        &self,
        block_host_off: u64,
        block_idx: usize,
        in_block: u64,
        len: u64,
    ) -> Result<()> {
        let block_size = self
            .dynamic
            .as_ref()
            .ok_or(Error::Corrupt("sparse write but no dynamic header"))?
            .block_size as u64;
        let bitmap_size = self.bitmap_size;

        let mut bitmap = vec![0u8; bitmap_size as usize];
        self.dev_read(block_host_off, &mut bitmap)?;

        let first = in_block / SECTOR_SIZE;
        let last = (in_block + len - 1) / SECTOR_SIZE;

        // A single-sector write has one partly-covered sector, not two.
        let ends: &[u64] = if first == last {
            &[first]
        } else {
            &[first, last]
        };
        for &sector in ends {
            // Already published: its bytes are somebody's real data.
            if Self::bitmap_get(&bitmap, sector) {
                continue;
            }
            let sector_start = sector * SECTOR_SIZE;
            let head = in_block.saturating_sub(sector_start).min(SECTOR_SIZE);
            let covered_end = (in_block + len)
                .saturating_sub(sector_start)
                .min(SECTOR_SIZE);
            if head == 0 && covered_end == SECTOR_SIZE {
                continue; // the payload covers the whole sector
            }

            let mut sector_bytes = vec![0u8; SECTOR_SIZE as usize];
            let virt = (block_idx as u64) * block_size + sector_start;
            self.read_block_unallocated(virt, &mut sector_bytes)?;

            // Only the parts the payload will not cover, so the payload
            // write stays the one that publishes the rest.
            if head > 0 {
                self.dev_write(
                    block_host_off + bitmap_size + sector_start,
                    &sector_bytes[..head as usize],
                )?;
            }
            if covered_end < SECTOR_SIZE {
                self.dev_write(
                    block_host_off + bitmap_size + sector_start + covered_end,
                    &sector_bytes[covered_end as usize..],
                )?;
            }
        }
        Ok(())
    }

    /// Set the bitmap bits for sectors covered by virtual range
    /// `[in_block, in_block + len)` inside the block whose bitmap
    /// starts at `block_host_off`. Reads-modifies-writes the bitmap.
    fn set_bitmap_range(&self, block_host_off: u64, in_block: u64, len: u64) -> Result<()> {
        let bitmap_size = self.bitmap_size as usize;
        let mut bitmap = vec![0u8; bitmap_size];
        self.dev_read(block_host_off, &mut bitmap)?;

        let first_sector = in_block / SECTOR_SIZE;
        let last_byte = in_block + len; // exclusive
        let last_sector_inclusive = (last_byte - 1) / SECTOR_SIZE;

        for sector in first_sector..=last_sector_inclusive {
            Self::bitmap_set(&mut bitmap, sector);
        }

        self.dev_write(block_host_off, &bitmap)?;
        Ok(())
    }
}

/// The BAT entry that names the block at `host_off`.
///
/// A BAT entry is a **sector index**, so the division only tells the
/// truth when three things hold, and a bare `as u32` checks none of
/// them:
///
/// * `host_off` is sector-aligned. Otherwise the division truncates and
///   the entry names the sector below the block — a read shifted by up
///   to 511 bytes, with no error anywhere.
/// * The index fits a `u32`. VHD's addressing tops out near that limit,
///   and a host offset at or past 2 TiB wraps into a small index that
///   points back into the image's own metadata.
/// * The index is not `BAT_UNALLOCATED`. A block landing at host offset
///   `0x1FFF_FFFF_E00` produces exactly that value, and the entry then
///   publishes the block as *absent*: the data is written, the footer
///   is moved past it, and every later read of that block returns
///   zeros.
fn bat_entry_for(host_off: u64) -> Result<u32> {
    if !host_off.is_multiple_of(SECTOR_SIZE) {
        return Err(Error::Corrupt(
            "a block was placed at an offset that is not a sector boundary",
        ));
    }
    let entry = u32::try_from(host_off / SECTOR_SIZE).map_err(|_| {
        Error::Corrupt("a block was placed past the highest sector a BAT entry can name")
    })?;
    if entry == BAT_UNALLOCATED {
        return Err(Error::Corrupt(
            "a block was placed at the one sector the BAT reserves to mean \"absent\"",
        ));
    }
    Ok(entry)
}

/// Open the differencing parent VHD.
///
/// # It does not walk the parent locators
///
/// The header's W2ku/W2ru locators are read and deliberately ignored:
/// resolution is `parent_unicode_name` against the child's own
/// directory, so a parent that is not a sibling is not found.
///
/// This comment said the opposite — locators first, sibling lookup as a
/// fallback — while an inline comment a few lines down said what the
/// code really does. Of two contradicting comments the reader meets
/// this one first, and it described a function that does not exist.
fn open_parent(
    child_path: &Path,
    dyn_hdr: &DynamicHeader,
    depth_remaining: u32,
) -> Result<VhdReader> {
    // Locator platform codes (4 bytes ASCII):
    //   "W2ku" — Windows absolute UTF-16 path (preferred)
    //   "W2ru" — Windows relative UTF-16 path
    //   "MaCo" — Mac alias (rare)
    // For now: just use the parent_unicode_name + child's directory.
    // Locator-data resolution can land in a follow-up.
    let _ = dyn_hdr.parent_locators; // explicitly acknowledged

    let parent_name = parent_file_name(&dyn_hdr.parent_name)?;

    // `<child_dir>/<parent_name>`, and nowhere else.
    //
    // An empty parent component means the child was named without a
    // directory at all, so its siblings are in the working directory by
    // the same token the child was found there.
    let candidate: PathBuf = match child_path.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir.join(parent_name),
        _ => PathBuf::from(parent_name),
    };

    if candidate.exists() {
        let dev = FileDevice::open(&candidate).map_err(fs_core_to_vhd_error)?;
        let parent =
            VhdReader::open_inner(Arc::new(dev), false, depth_remaining - 1, Some(candidate))?;
        return check_parent_identity(parent, dyn_hdr);
    }

    Err(Error::ParentNotFound(format!(
        "no '{parent_name}' beside the child, at '{}'",
        candidate.display()
    )))
}

/// The parent's file name, or why this image's is not one.
///
/// `parent_unicode_name` is 512 bytes of UTF-16 chosen by whoever wrote
/// the image, and it used to be joined onto the child's directory and
/// used as it stood. Two ways out of that directory, and a third out of
/// the file system the child is on:
///
/// * `Path::join` with an absolute path **replaces** the base rather
///   than extending it, so a name of `/etc/shadow` was that exact path
///   and not a sibling of the child;
/// * `..` components were not refused, so a name could climb anywhere;
/// * a fallback resolved the name against the process's working
///   directory, which has nothing to do with where the child lives, so
///   the same image opened different files depending on where the
///   caller happened to be standing.
///
/// The reachable consequence is bounded but real: opening an image made
/// this process open, read and — on the differencing read path — return
/// the contents of any file the image named that parses as a VHD. A
/// sandboxed host is a backstop, not a reason for a library to hand it
/// an arbitrary path.
///
/// The format is on the side of the strict reading. The specification
/// calls this field the parent hard disk *filename*, and the path to a
/// parent that is not a sibling is what the parent locators are for —
/// which this crate does not follow yet, and which is where an
/// out-of-directory parent should arrive when it does.
///
/// Both separators are separators here. A Windows-written image spells
/// its paths with `\`, and refusing only `/` would let those through on
/// a Unix host as a single strange-looking file name.
fn parent_file_name(parent_name: &str) -> Result<&str> {
    if parent_name.is_empty() {
        return Err(Error::ParentNotFound(
            "differencing VHD has empty parent name".into(),
        ));
    }
    if parent_name.contains('\0') {
        return Err(Error::ParentNotFound(
            "the parent name has a NUL in it, so it is not a file name".into(),
        ));
    }
    if parent_name.contains('/') || parent_name.contains('\\') || parent_name.contains(':') {
        return Err(Error::ParentNotFound(format!(
            "the parent name '{parent_name}' is a path rather than a file name, and a \
             parent is looked for beside the child and nowhere else"
        )));
    }
    if parent_name == "." || parent_name == ".." {
        return Err(Error::ParentNotFound(format!(
            "the parent name '{parent_name}' names a directory rather than a file"
        )));
    }
    Ok(parent_name)
}

// ---------------------------------------------------------------------------
// fs_core::BlockRead / BlockDevice bridge
/// The parent a child found is the parent it named, or it is not its
/// parent.
///
/// A differencing image is a delta: the child holds only the sectors it
/// changed, and every other sector comes from the parent. Resolution was
/// purely by *name*, so any file at that path that happened to parse as
/// a VHD was accepted — and bolting a delta onto a different parent
/// produces a disk that is internally consistent, opens without
/// complaint, and is wrong. There is no checksum over the composite, so
/// nothing downstream detects it either.
///
/// Measured on a child declaring `parent_unique_id = 0x11...` and a
/// parent whose footer carries `0x22...`:
///
/// ```text
/// opened a child whose parent is not the one it names;
/// read Ok(())  first8=[bb, bb, bb, bb, bb, bb, bb, bb]
/// ```
///
/// The format is explicit that these two must match, and this crate
/// already parses both: `parent_unique_id` off the dynamic header, and
/// the parent's `unique_id` off its footer. They were read and never
/// compared.
///
/// `parent_timestamp` is deliberately not enforced. The spec allows a
/// parent modified after the child was created and readers commonly
/// proceed, so a mismatch there is a warning rather than a refusal —
/// and there is nowhere to report a warning yet.
fn check_parent_identity(parent: VhdReader, dyn_hdr: &DynamicHeader) -> Result<VhdReader> {
    if parent.footer().unique_id != dyn_hdr.parent_unique_id {
        return Err(Error::ParentNotFound(format!(
            "found a parent whose unique_id is {} where the child names {}",
            hex16(&parent.footer().unique_id),
            hex16(&dyn_hdr.parent_unique_id),
        )));
    }
    Ok(parent)
}

/// Sixteen bytes as hex, for an error a person reads.
fn hex16(id: &[u8; 16]) -> String {
    id.iter().map(|b| format!("{b:02x}")).collect()
}

// ---------------------------------------------------------------------------
// ---------------------------------------------------------------------------

impl fs_core::BlockRead for VhdReader {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> fs_core::Result<()> {
        VhdReader::read_at(self, offset, buf).map_err(vhd_to_fs_core_error)
    }
    fn size_bytes(&self) -> u64 {
        self.virtual_size()
    }
}

/// Fixed, dynamic and differencing VHDs opened RW all have a write path.
/// Every subtype delegates to [`VhdReader::write_at`].
impl fs_core::BlockDevice for VhdReader {
    fn write_at(&self, offset: u64, buf: &[u8]) -> fs_core::Result<()> {
        VhdReader::write_at(self, offset, buf).map_err(vhd_to_fs_core_error)
    }
    fn flush(&self) -> fs_core::Result<()> {
        VhdReader::flush_writes(self).map_err(vhd_to_fs_core_error)
    }
    fn is_writable(&self) -> bool {
        self.writable()
    }
}

fn vhd_to_fs_core_error(e: Error) -> fs_core::Error {
    match e {
        Error::Io(io) => fs_core::Error::Io(io),
        Error::OutOfBounds { offset, len, size } => {
            fs_core::Error::OutOfBounds { offset, len, size }
        }
        Error::ReadOnly(_) => fs_core::Error::ReadOnly,
        other => fs_core::Error::Custom(other.to_string()),
    }
}

pub(crate) fn fs_core_to_vhd_error(e: fs_core::Error) -> Error {
    match e {
        fs_core::Error::Io(io) => Error::Io(io),
        fs_core::Error::ShortRead { offset, want, got } => Error::Io(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            format!("short read at {offset}: wanted {want} got {got}"),
        )),
        fs_core::Error::ReadOnly => {
            Error::ReadOnly("backing device refused the write as read-only")
        }
        fs_core::Error::OutOfBounds { offset, len, size } => {
            Error::OutOfBounds { offset, len, size }
        }
        fs_core::Error::Custom(s) => Error::Custom(s),
    }
}

#[cfg(test)]
mod tests {
    /// A block table past 64 MiB is refused before any file is made.
    #[test]
    fn create_dynamic_refuses_a_block_table_past_64_mib() {
        let dir = std::env::temp_dir().join(format!("vhd-bat-cap-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("too-big.vhd");
        let over = (u64::from(MAX_CREATE_BAT_ENTRIES) + 1) * 4096;
        match VhdReader::create_dynamic(&path, over, 4096) {
            Err(Error::Corrupt(msg)) => assert!(msg.contains("64 MiB"), "{msg}"),
            Err(other) => panic!("refused for the wrong reason: {other}"),
            Ok(_) => panic!(
                "a {}-entry block table was created",
                MAX_CREATE_BAT_ENTRIES + 1
            ),
        }
        assert!(!path.exists(), "a refused create left a file behind");
        let _ = std::fs::remove_dir_all(&dir);
    }

    use super::*;
    use crate::dynamic::DynamicHeader;

    /// Sector 0 is the **top** bit of byte 0.
    ///
    /// The ordering is the format's and it is the one fact the read and
    /// write paths must agree on. Getting it backwards is invisible to
    /// a round trip through this crate — writer and reader would agree
    /// with each other and disagree with every other VHD tool — so it
    /// is asserted against literal bytes rather than against itself.
    #[test]
    fn the_bitmap_is_most_significant_bit_first() {
        let bitmap = [0b1000_0000u8, 0b0000_0001];
        assert!(
            VhdReader::bitmap_get(&bitmap, 0),
            "sector 0 is bit 7 of byte 0"
        );
        assert!(!VhdReader::bitmap_get(&bitmap, 1));
        assert!(!VhdReader::bitmap_get(&bitmap, 7));
        assert!(!VhdReader::bitmap_get(&bitmap, 8));
        assert!(
            VhdReader::bitmap_get(&bitmap, 15),
            "sector 15 is bit 0 of byte 1"
        );
    }

    /// Setting a sector makes it present, and disturbs nothing else.
    #[test]
    fn setting_a_sector_touches_only_that_sector() {
        let mut bitmap = [0u8; 2];
        VhdReader::bitmap_set(&mut bitmap, 3);
        assert_eq!(bitmap, [0b0001_0000, 0]);
        assert!(VhdReader::bitmap_get(&bitmap, 3));

        VhdReader::bitmap_set(&mut bitmap, 9);
        assert_eq!(bitmap, [0b0001_0000, 0b0100_0000]);

        // Idempotent — the write path marks ranges that may overlap
        // sectors already present.
        VhdReader::bitmap_set(&mut bitmap, 3);
        assert_eq!(bitmap, [0b0001_0000, 0b0100_0000]);

        for sector in 0..16u64 {
            assert_eq!(
                VhdReader::bitmap_get(&bitmap, sector),
                sector == 3 || sector == 9,
                "sector {sector}"
            );
        }
    }

    /// The three ways a bare `as u32` on `host_off / 512` lies.
    ///
    /// Each of these produced a number the write path published as a
    /// BAT entry, and none of them named the block that had just been
    /// written.
    #[test]
    fn a_bat_entry_is_only_computed_from_an_address_it_can_name() {
        // The ordinary case still works.
        assert_eq!(bat_entry_for(2048).unwrap(), 4);

        // Unaligned: the division would truncate to the sector below.
        let err = bat_entry_for(2561).unwrap_err();
        assert!(
            matches!(err, Error::Corrupt(m) if m.contains("sector boundary")),
            "got {err:?}"
        );

        // Past what a u32 sector index can address.
        let err = bat_entry_for((u32::MAX as u64 + 1) * SECTOR_SIZE).unwrap_err();
        assert!(
            matches!(err, Error::Corrupt(m) if m.contains("highest sector")),
            "got {err:?}"
        );

        // Exactly the sentinel: 0xFFFF_FFFF * 512 is a legal-looking
        // offset whose entry means "there is no block here".
        let sentinel_off = BAT_UNALLOCATED as u64 * SECTOR_SIZE;
        let err = bat_entry_for(sentinel_off).unwrap_err();
        assert!(
            matches!(err, Error::Corrupt(m) if m.contains("absent")),
            "got {err:?}"
        );
    }

    /// The invariant that lets both helpers index without checking.
    ///
    /// `bitmap_size_bytes` gives one bit per sector of the block,
    /// rounded up to a whole sector — so the last sector of any block
    /// always has a bit inside the bitmap, with room to spare. That is
    /// the argument the read side used to leave unstated and the write
    /// side used to guard against with an `Error::Corrupt`; it belongs
    /// here, where it can be checked.
    #[test]
    fn a_bitmap_always_covers_every_sector_of_its_block() {
        for block_size in [512u32, 4096, 0x0020_0000, 0x0080_0000] {
            let header = DynamicHeader {
                data_offset: 0,
                table_offset: 0,
                header_version: 0x0001_0000,
                max_table_entries: 1,
                block_size,
                parent_unique_id: [0; 16],
                parent_timestamp: 0,
                parent_name: String::new(),
                parent_locators: Default::default(),
            };
            let bitmap_bytes = header.bitmap_size_bytes();
            let sectors = u64::from(block_size) / SECTOR_SIZE;
            let last_byte_index = (sectors - 1) / 8;
            assert!(
                last_byte_index < bitmap_bytes,
                "block size {block_size}: last sector {} needs byte {last_byte_index}, \
                 bitmap is {bitmap_bytes} bytes",
                sectors - 1
            );
        }
    }
}
