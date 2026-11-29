//! Damage-tolerant, read-only salvage of a VHD image, over
//! [`fs_core::layers::SalvageAdapter`].
//!
//! [`VhdReader`](crate::VhdReader) refuses an image it cannot believe in
//! full. This module reads what survives of one:
//!
//! - either footer copy (the trailing one, and the mirror at offset 0 of a
//!   sparse image), preferring a copy whose checksum passes;
//! - the dynamic header, at the offset a footer names or at the
//!   conventional offset 512, even when both footers are lost;
//! - every entry of the block allocation table (BAT) that can be read.
//!
//! In the salvage vocabulary a candidate is a footer copy, the dynamic
//! header or an allocated BAT entry; the tree says which structure names
//! which; and [`VhdSalvage::virtual_disk`] is the rebuilt virtual disk, a
//! [`BlockRead`] that a filesystem salvage runs on unchanged. A range of it
//! whose contents cannot be known is listed as unknown and fails to read. It
//! never reads as zeros.
//!
//! VHD keeps one BAT and one block bitmap per block, with no checksum over
//! either, so neither can be rebuilt from a second copy. A differencing
//! image's parent is not opened: sectors that defer to it are unknown.
//!
//! The adapter holds format context only. Every verb reads the source it is
//! given and none can write it.

use std::collections::HashSet;
use std::ops::ControlFlow;

use fs_core::layers::{
    Candidate, CandidateKind, CandidateState, Capabilities, Damage, DamageKind, DamageReport,
    Extent, ExtentWalk, Feature, Integrity, Parent, ParentClaim, SalvageAdapter, SalvageError,
    ScanReport, Severity, Sink, Tree, TreeNode, WalkEnd, WalkExtent,
};
use fs_core::BlockRead;
use serde::{Deserialize, Serialize};

use crate::dynamic::{
    compute_checksum as header_checksum, BAT_UNALLOCATED, DYN_HEADER_COOKIE, DYN_HEADER_SIZE,
};
use crate::footer::{compute_checksum as footer_checksum, FOOTER_COOKIE, FOOTER_SIZE};
use crate::format::{disk_type_wire, dynamic_offsets, footer_offsets};
use crate::format::{read_u32, read_u64, SECTOR_SIZE};

const FOOTER: u64 = FOOTER_SIZE as u64;
const HEADER: u64 = DYN_HEADER_SIZE as u64;
const ENTRY: u64 = 4;
/// The most BAT entries read: a 64 MiB table, the bound
/// `VhdReader::create_dynamic` puts on a table it writes.
const MAX_ENTRIES: u64 = 1 << 24;
/// The largest block size believed. Writers use 2 MiB; the bound keeps a
/// hostile header from sizing a bitmap allocation.
const MAX_BLOCK_SIZE: u32 = 1 << 28;

/// Which copy of the footer a candidate is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FooterCopy {
    /// The footer at the end of the image.
    Tail,
    /// The copy a sparse image keeps at offset 0.
    Mirror,
}

/// What a candidate is, with the fields the other verbs need from it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "structure")]
pub enum VhdDetail {
    #[serde(rename_all = "camelCase")]
    Footer {
        copy: FooterCopy,
        /// Where the footer says the dynamic header is. `None` for a fixed
        /// image.
        header_offset: Option<u64>,
    },
    #[serde(rename_all = "camelCase")]
    DynamicHeader { table_offset: u64, entries: u64 },
    #[serde(rename_all = "camelCase")]
    BlockEntry {
        /// The virtual block the entry maps.
        index: u64,
        /// The sector the entry says the block starts at.
        sector: u32,
    },
}

/// The fields of a footer copy that carries the cookie.
#[derive(Clone, Copy, Debug)]
struct RawFooter {
    verified: bool,
    disk_type: u32,
    data_offset: u64,
    size: u64,
}

impl RawFooter {
    fn parse(bytes: &[u8]) -> Option<Self> {
        if &bytes[footer_offsets::COOKIE] != FOOTER_COOKIE {
            return None;
        }
        Some(Self {
            verified: read_u32(bytes, footer_offsets::CHECKSUM.start) == footer_checksum(bytes),
            disk_type: read_u32(bytes, footer_offsets::DISK_TYPE),
            data_offset: read_u64(bytes, footer_offsets::DATA_OFFSET),
            size: read_u64(bytes, footer_offsets::CURRENT_SIZE),
        })
    }

    fn is_sparse(&self) -> bool {
        matches!(
            self.disk_type,
            disk_type_wire::DYNAMIC | disk_type_wire::DIFFERENCING
        )
    }

    fn is_known(&self) -> bool {
        self.disk_type == disk_type_wire::FIXED || self.is_sparse()
    }
}

/// The fields of a dynamic header that carries the cookie.
#[derive(Clone, Copy, Debug)]
struct RawHeader {
    verified: bool,
    table_offset: u64,
    max_entries: u32,
    block_size: u32,
    has_parent: bool,
}

impl RawHeader {
    fn parse(bytes: &[u8]) -> Option<Self> {
        if &bytes[dynamic_offsets::COOKIE] != DYN_HEADER_COOKIE {
            return None;
        }
        Some(Self {
            verified: read_u32(bytes, dynamic_offsets::CHECKSUM.start) == header_checksum(bytes),
            table_offset: read_u64(bytes, dynamic_offsets::TABLE_OFFSET),
            max_entries: read_u32(bytes, dynamic_offsets::MAX_TABLE_ENTRIES),
            block_size: read_u32(bytes, dynamic_offsets::BLOCK_SIZE),
            has_parent: bytes[dynamic_offsets::PARENT_UNIQUE_ID]
                .iter()
                .any(|&b| b != 0),
        })
    }

    fn block_size_usable(&self) -> bool {
        self.block_size.is_power_of_two()
            && u64::from(self.block_size) >= SECTOR_SIZE
            && self.block_size <= MAX_BLOCK_SIZE
    }
}

/// The block map of a sparse image, as far as it can be believed.
#[derive(Clone, Debug)]
struct Sparse {
    header_offset: u64,
    table_offset: u64,
    /// Entries the header declares and the source has room for.
    entries: u64,
    block_size: u64,
    bitmap_size: u64,
    differencing: bool,
    /// The first byte past the image's leading metadata.
    data_start: u64,
    /// The first byte a data block may not reach.
    data_end: u64,
    /// Sectors named by entries whose blocks overlap another entry's.
    conflicting: HashSet<u32>,
}

impl Sparse {
    fn block_total(&self) -> u64 {
        self.bitmap_size + self.block_size
    }

    fn entry_extent(&self, index: u64) -> Extent {
        Extent::new(self.table_offset + index * ENTRY, ENTRY)
    }

    /// Whether the block at `sector` lies wholly in the data area.
    fn in_data_area(&self, sector: u32) -> bool {
        let base = u64::from(sector) * SECTOR_SIZE;
        base >= self.data_start && base.saturating_add(self.block_total()) <= self.data_end
    }
}

#[derive(Clone, Debug)]
enum Layout {
    Fixed { virtual_size: u64 },
    Sparse { virtual_size: u64, map: Sparse },
}

/// What one look at a source found: the layout, if any copy of it is usable,
/// and the damage seen on the way.
struct Probe {
    layout: Option<Layout>,
    findings: Vec<Damage>,
}

fn finding(
    kind: DamageKind,
    severity: Severity,
    location: Extent,
    structure: &str,
    detail: impl Into<String>,
) -> Damage {
    Damage {
        kind,
        severity,
        location,
        structure: structure.to_owned(),
        detail: detail.into(),
    }
}

/// Reads `N` bytes at `offset`, or `None` when the source fails the read.
fn read_array<const N: usize>(source: &dyn BlockRead, offset: u64) -> Option<[u8; N]> {
    let mut bytes = [0u8; N];
    source.read_at(offset, &mut bytes).ok()?;
    Some(bytes)
}

/// Calls `visit` with each of the first `entries` BAT entries, in order,
/// reading a sector at a time. An entry whose sector cannot be read is
/// visited as `None`.
fn for_each_entry(
    source: &dyn BlockRead,
    table_offset: u64,
    first: u64,
    entries: u64,
    mut visit: impl FnMut(u64, Option<u32>) -> ControlFlow<()>,
) {
    let mut buffer = [0u8; SECTOR_SIZE as usize];
    let mut index = first;
    while index < entries {
        let offset = table_offset + index * ENTRY;
        // To the end of the source's sector, so one bad sector costs only
        // the entries it holds.
        let to_sector_end = SECTOR_SIZE - offset % SECTOR_SIZE;
        let count = (to_sector_end / ENTRY).max(1).min(entries - index);
        let bytes = &mut buffer[..(count * ENTRY) as usize];
        let readable = source.read_at(offset, bytes).is_ok();
        for slot in 0..count {
            let value = readable.then(|| read_u32(bytes, (slot * ENTRY) as usize));
            if visit(index + slot, value).is_break() {
                return;
            }
        }
        index += count;
    }
}

/// One footer copy, read from the source.
enum FooterRead {
    Absent,
    Unreadable,
    NoCookie,
    Found(RawFooter),
}

fn read_footer(source: &dyn BlockRead, offset: Option<u64>) -> FooterRead {
    let Some(offset) = offset else {
        return FooterRead::Absent;
    };
    match read_array::<FOOTER_SIZE>(source, offset) {
        None => FooterRead::Unreadable,
        Some(bytes) => RawFooter::parse(&bytes).map_or(FooterRead::NoCookie, FooterRead::Found),
    }
}

/// Records what is wrong with one footer copy.
fn report_footer(
    copy: &FooterRead,
    location: Extent,
    name: &str,
    severity: Severity,
    findings: &mut Vec<Damage>,
) {
    let (kind, detail) = match copy {
        FooterRead::Absent => return,
        FooterRead::Unreadable => (DamageKind::Unreadable, "the footer cannot be read"),
        FooterRead::NoCookie => (DamageKind::Signature, "the footer cookie is wrong"),
        FooterRead::Found(footer) if !footer.verified => {
            (DamageKind::Checksum, "the footer checksum does not match")
        }
        FooterRead::Found(footer) if !footer.is_known() => (
            DamageKind::Malformed,
            "the disk type is not one VHD defines",
        ),
        FooterRead::Found(_) => return,
    };
    findings.push(finding(kind, severity, location, name, detail));
}

fn probe(source: &dyn BlockRead) -> Probe {
    let size = source.size_bytes();
    let mut findings = Vec::new();
    if size < FOOTER {
        findings.push(finding(
            DamageKind::Missing,
            Severity::Error,
            Extent::new(0, size),
            "footer",
            "the source is shorter than one footer",
        ));
        return Probe {
            layout: None,
            findings,
        };
    }

    let tail_offset = size - FOOTER;
    let tail = read_footer(source, Some(tail_offset));
    let mirror = read_footer(source, (tail_offset >= FOOTER).then_some(0));
    let usable = |copy: &FooterRead, verified: bool| match copy {
        FooterRead::Found(f) if f.is_known() && f.verified == verified => Some(*f),
        _ => None,
    };
    // A fixed image has no mirror: its first sector is guest data, so only a
    // sparse footer found there is a copy of this image's.
    let sparse_mirror = |verified| usable(&mirror, verified).filter(RawFooter::is_sparse);
    let footer = usable(&tail, true)
        .or_else(|| sparse_mirror(true))
        .or_else(|| usable(&tail, false))
        .or_else(|| sparse_mirror(false));

    let fixed = footer.is_some_and(|f| f.disk_type == disk_type_wire::FIXED);
    // A second usable copy makes the loss of one a warning.
    let severity = |other: &FooterRead| match other {
        FooterRead::Found(f) if f.verified && f.is_sparse() => Severity::Warning,
        _ => Severity::Error,
    };
    report_footer(
        &tail,
        Extent::new(tail_offset, FOOTER),
        "footer",
        severity(&mirror),
        &mut findings,
    );
    if !fixed {
        report_footer(
            &mirror,
            Extent::new(0, FOOTER),
            "footer mirror",
            severity(&tail),
            &mut findings,
        );
    }
    if let (FooterRead::Found(a), FooterRead::Found(b)) = (&tail, &mirror) {
        if !fixed
            && a.verified
            && b.verified
            && (a.disk_type, a.data_offset, a.size) != (b.disk_type, b.data_offset, b.size)
        {
            findings.push(finding(
                DamageKind::Mismatch,
                Severity::Warning,
                Extent::new(0, FOOTER),
                "footer mirror",
                "the two footer copies disagree",
            ));
        }
    }

    if let Some(f) = footer.filter(|_| fixed) {
        if f.size > tail_offset {
            findings.push(finding(
                DamageKind::Broken,
                Severity::Error,
                Extent::new(tail_offset, FOOTER),
                "fixed data",
                format!(
                    "the disk is {} bytes and the image holds {tail_offset}",
                    f.size
                ),
            ));
        }
        return Probe {
            layout: Some(Layout::Fixed {
                virtual_size: f.size,
            }),
            findings,
        };
    }

    let tail_has_cookie = matches!(tail, FooterRead::Found(_));
    let layout = probe_sparse(source, footer, tail_has_cookie, &mut findings);
    Probe { layout, findings }
}

fn probe_sparse(
    source: &dyn BlockRead,
    footer: Option<RawFooter>,
    tail_has_cookie: bool,
    findings: &mut Vec<Damage>,
) -> Option<Layout> {
    let size = source.size_bytes();
    // Where a footer says the header is, then where every writer puts it.
    let named = footer.map(|f| f.data_offset);
    let mut places = Vec::new();
    for offset in named.into_iter().chain([FOOTER]) {
        let fits = offset >= FOOTER && offset.checked_add(HEADER).is_some_and(|end| end <= size);
        if fits && !places.contains(&offset) {
            places.push(offset);
        }
    }

    let mut found = None;
    for &offset in &places {
        if let Some(bytes) = read_array::<DYN_HEADER_SIZE>(source, offset) {
            if let Some(header) = RawHeader::parse(&bytes) {
                found = Some((offset, header));
                break;
            }
        }
    }
    let Some((header_offset, header)) = found else {
        let offset = places.first().copied().unwrap_or(0);
        let location = Extent::new(offset, HEADER.min(size - offset));
        let unreadable =
            !places.is_empty() && read_array::<DYN_HEADER_SIZE>(source, offset).is_none();
        let (kind, detail) = if unreadable {
            (DamageKind::Unreadable, "the dynamic header cannot be read")
        } else {
            (
                DamageKind::Missing,
                "no dynamic header is where one should be",
            )
        };
        findings.push(finding(
            kind,
            Severity::Error,
            location,
            "dynamic header",
            detail,
        ));
        return None;
    };
    let location = Extent::new(header_offset, HEADER);
    let mut fail = |kind: DamageKind, detail: &str| {
        findings.push(finding(
            kind,
            Severity::Error,
            location,
            "dynamic header",
            detail,
        ));
    };
    if !header.verified {
        fail(DamageKind::Checksum, "the header checksum does not match");
    }
    if named.is_some_and(|named| named != header_offset) {
        fail(
            DamageKind::Mismatch,
            "the footer names another place for the header",
        );
    }
    if !header.block_size_usable() {
        fail(DamageKind::Malformed, "the block size cannot be used");
        return None;
    }
    // A table over the footer mirror or the header would give two structures
    // the same bytes.
    let table_offset = header.table_offset;
    let declared = u64::from(header.max_entries);
    let table_end = table_offset.saturating_add(declared * ENTRY);
    if table_offset < FOOTER
        || table_offset >= size
        || (table_offset < header_offset + HEADER && header_offset < table_end)
    {
        fail(
            DamageKind::Malformed,
            "the block allocation table offset cannot be used",
        );
        return None;
    }

    let tail_offset = size - FOOTER;
    // As in `VhdReader`: a tail that carries the cookie is the footer's
    // sector. Without it the file may have been cut at the footer.
    let data_end = if tail_has_cookie { tail_offset } else { size };
    let room = data_end.saturating_sub(table_offset) / ENTRY;
    let entries = declared.min(room).min(MAX_ENTRIES);
    if entries < declared {
        findings.push(finding(
            DamageKind::Broken,
            Severity::Error,
            Extent::new(table_offset, entries * ENTRY),
            "block allocation table",
            format!("{declared} entries are declared and {entries} can be read"),
        ));
    }

    let block_size = u64::from(header.block_size);
    let virtual_size = footer.map_or(declared * block_size, |f| f.size);
    if virtual_size.div_ceil(block_size) > declared {
        findings.push(finding(
            DamageKind::Malformed,
            Severity::Error,
            location,
            "dynamic header",
            "the table is too small for the virtual size",
        ));
    }
    let bitmap_size = (block_size / SECTOR_SIZE).div_ceil(8).div_ceil(SECTOR_SIZE) * SECTOR_SIZE;
    let data_start = (header_offset + HEADER)
        .max(table_offset.saturating_add(declared * ENTRY))
        .div_ceil(SECTOR_SIZE)
        * SECTOR_SIZE;
    let differencing = footer.map_or(header.has_parent, |f| {
        f.disk_type == disk_type_wire::DIFFERENCING
    });
    if differencing {
        findings.push(finding(
            DamageKind::Missing,
            Severity::Notice,
            location,
            "parent image",
            "sectors that defer to the parent are unknown",
        ));
    }
    let mut map = Sparse {
        header_offset,
        table_offset,
        entries,
        block_size,
        bitmap_size,
        differencing,
        data_start,
        data_end,
        conflicting: HashSet::new(),
    };
    probe_entries(source, &mut map, findings);
    Some(Layout::Sparse { virtual_size, map })
}

/// Checks every entry of the table, and records which blocks overlap.
fn probe_entries(source: &dyn BlockRead, map: &mut Sparse, findings: &mut Vec<Damage>) {
    let mut allocated: Vec<(u32, u64)> = Vec::new();
    let mut unreadable: Vec<Extent> = Vec::new();
    for_each_entry(source, map.table_offset, 0, map.entries, |index, value| {
        let at = map.entry_extent(index);
        match value {
            None => push_merged(&mut unreadable, at),
            Some(BAT_UNALLOCATED) => {}
            Some(sector) => {
                if !map.in_data_area(sector) {
                    findings.push(finding(
                        DamageKind::Broken,
                        Severity::Error,
                        at,
                        "block allocation table",
                        format!("entry {index} names sector {sector}, outside the data area"),
                    ));
                }
                allocated.push((sector, index));
            }
        }
        ControlFlow::Continue(())
    });
    for at in unreadable {
        findings.push(finding(
            DamageKind::Unreadable,
            Severity::Error,
            at,
            "block allocation table",
            "entries cannot be read",
        ));
    }
    allocated.sort_unstable();
    for pair in allocated.windows(2) {
        let (first, one) = pair[0];
        let (second, other) = pair[1];
        if u64::from(second - first) * SECTOR_SIZE < map.block_total() {
            map.conflicting.insert(first);
            map.conflicting.insert(second);
            findings.push(finding(
                DamageKind::Mismatch,
                Severity::Error,
                map.entry_extent(other),
                "block allocation table",
                format!("entries {one} and {other} name overlapping blocks"),
            ));
        }
    }
}

/// Appends `next` to `list`, joining it to the last range when it continues it.
fn push_merged(list: &mut Vec<Extent>, next: Extent) {
    if next.length == 0 {
        return;
    }
    if let Some(last) = list.last_mut() {
        if last.end() == Some(next.offset) {
            last.length += next.length;
            return;
        }
    }
    list.push(next);
}

/// The VHD salvage adapter. See the [module documentation](self).
#[derive(Clone, Debug)]
pub struct VhdSalvage {
    layout: Option<Layout>,
}

impl VhdSalvage {
    /// Reads the layout of `source`. A source with no usable layout still
    /// yields an adapter: its scans return whatever structures survive.
    pub fn new(source: &dyn BlockRead) -> Self {
        Self {
            layout: probe(source).layout,
        }
    }

    /// The size of the virtual disk, when a layout copy gives one.
    pub fn virtual_size(&self) -> Option<u64> {
        match self.layout {
            Some(Layout::Fixed { virtual_size } | Layout::Sparse { virtual_size, .. }) => {
                Some(virtual_size)
            }
            None => None,
        }
    }

    fn sparse(&self) -> Option<&Sparse> {
        match &self.layout {
            Some(Layout::Sparse { map, .. }) => Some(map),
            _ => None,
        }
    }

    /// Follows one block: its bitmap, then the sectors the bitmap marks
    /// present. `claimed` is the bytes of the block inside the virtual disk.
    fn walk_block(source: &dyn BlockRead, map: &Sparse, sector: u32, claimed: u64) -> ExtentWalk {
        let walk = |extents, end| ExtentWalk {
            extents,
            claimed,
            end,
        };
        let base = u64::from(sector) * SECTOR_SIZE;
        let data = base.saturating_add(map.bitmap_size);
        if base < map.data_start || data > map.data_end {
            return walk(Vec::new(), WalkEnd::OutOfRange);
        }
        let mut bitmap = vec![0u8; map.bitmap_size as usize];
        if source.read_at(base, &mut bitmap).is_err() {
            let at = Extent::new(base, map.bitmap_size);
            return walk(Vec::new(), WalkEnd::Unreadable(at));
        }
        let mut extents: Vec<WalkExtent> = Vec::new();
        let mut deferred = false;
        let mut cut = false;
        for index in 0..claimed.div_ceil(SECTOR_SIZE) {
            // Most significant bit first, as the format defines it.
            if bitmap[(index / 8) as usize] & (0x80 >> (index % 8)) == 0 {
                deferred |= map.differencing;
                continue;
            }
            let offset = index * SECTOR_SIZE;
            let from = data + offset;
            let wanted = SECTOR_SIZE.min(claimed - offset);
            let length = wanted.min(map.data_end.saturating_sub(from));
            if length > 0 {
                match extents.last_mut() {
                    Some(last) if last.end() == Some(offset) => last.source.length += length,
                    _ => extents.push(WalkExtent::stored(offset, Extent::new(from, length))),
                }
            }
            if length < wanted {
                cut = true;
                break;
            }
        }
        let end = if cut {
            WalkEnd::OutOfRange
        } else if deferred || map.conflicting.contains(&sector) {
            WalkEnd::Broken
        } else {
            WalkEnd::Complete
        };
        walk(extents, end)
    }

    /// Rebuilds the virtual disk over `source` from what survives of the
    /// block map.
    ///
    /// Fails with [`SalvageError::NoGeometry`] when no usable layout copy
    /// exists.
    pub fn virtual_disk<'a>(
        &self,
        source: &'a dyn BlockRead,
    ) -> Result<VirtualDisk<'a>, SalvageError> {
        let mut disk = VirtualDisk {
            source,
            size: 0,
            mapped: Vec::new(),
            unknown: Vec::new(),
        };
        match &self.layout {
            None => return Err(SalvageError::NoGeometry),
            Some(Layout::Fixed { virtual_size }) => {
                disk.size = *virtual_size;
                let held = (*virtual_size).min(source.size_bytes().saturating_sub(FOOTER));
                if held > 0 {
                    disk.mapped.push((0, Extent::new(0, held)));
                }
                push_merged(&mut disk.unknown, Extent::new(held, virtual_size - held));
            }
            Some(Layout::Sparse { virtual_size, map }) => {
                let size = *virtual_size;
                disk.size = size;
                let blocks = size.div_ceil(map.block_size).min(map.entries);
                for_each_entry(source, map.table_offset, 0, blocks, |index, value| {
                    let start = index * map.block_size;
                    let claimed = map.block_size.min(size - start);
                    disk.place(source, map, start, claimed, value);
                    ControlFlow::Continue(())
                });
                // Blocks the table cannot describe.
                let covered = blocks.saturating_mul(map.block_size).min(size);
                push_merged(&mut disk.unknown, Extent::new(covered, size - covered));
            }
        }
        Ok(disk)
    }
}

/// The virtual disk a salvage rebuilt: source bytes where the block map
/// names them, zeros where it says nothing is stored, and a read error where
/// neither is known.
pub struct VirtualDisk<'a> {
    source: &'a dyn BlockRead,
    size: u64,
    /// Virtual offsets held by source bytes, in virtual order.
    mapped: Vec<(u64, Extent)>,
    /// Virtual ranges whose contents are not known, in order and disjoint.
    unknown: Vec<Extent>,
}

impl VirtualDisk<'_> {
    /// The virtual ranges whose contents cannot be known, in order.
    pub fn unknown(&self) -> &[Extent] {
        &self.unknown
    }

    /// Adds the virtual block at `start`, `claimed` bytes long.
    fn place(
        &mut self,
        source: &dyn BlockRead,
        map: &Sparse,
        start: u64,
        claimed: u64,
        entry: Option<u32>,
    ) {
        let whole = Extent::new(start, claimed);
        let sector = match entry {
            // Unallocated: zeros, unless a parent holds the block.
            Some(BAT_UNALLOCATED) if !map.differencing => return,
            Some(BAT_UNALLOCATED) | None => return push_merged(&mut self.unknown, whole),
            Some(sector) => sector,
        };
        // Which of two overlapping blocks owns the bytes cannot be told.
        if map.conflicting.contains(&sector) {
            return push_merged(&mut self.unknown, whole);
        }
        let walk = VhdSalvage::walk_block(source, map, sector, claimed);
        // Gaps are zeros only where the bitmap was followed to the end and
        // no parent stands behind it.
        let gaps_known = walk.end == WalkEnd::Complete;
        let mut at = 0;
        for extent in &walk.extents {
            if !gaps_known {
                push_merged(
                    &mut self.unknown,
                    Extent::new(start + at, extent.offset - at),
                );
            }
            self.mapped.push((start + extent.offset, extent.source));
            at = extent.offset + extent.source.length;
        }
        if !gaps_known {
            push_merged(&mut self.unknown, Extent::new(start + at, claimed - at));
        }
    }
}

impl BlockRead for VirtualDisk<'_> {
    fn read_at(&self, offset: u64, output: &mut [u8]) -> fs_core::Result<()> {
        let length = output.len() as u64;
        let Some(end) = offset.checked_add(length).filter(|end| *end <= self.size) else {
            return Err(fs_core::Error::OutOfBounds {
                offset,
                len: length,
                size: self.size,
            });
        };
        if length == 0 {
            return Ok(());
        }
        let first = self
            .unknown
            .partition_point(|u| u.offset + u.length <= offset);
        if self.unknown.get(first).is_some_and(|u| u.offset < end) {
            return Err(fs_core::Error::Custom(format!(
                "VHD salvage: the contents of {length} bytes at {offset} are not known"
            )));
        }
        output.fill(0);
        let first = self
            .mapped
            .partition_point(|(at, held)| at + held.length <= offset);
        for (at, held) in &self.mapped[first..] {
            if *at >= end {
                break;
            }
            let from = offset.max(*at);
            let to = end.min(at + held.length);
            self.source.read_at(
                held.offset + (from - at),
                &mut output[(from - offset) as usize..(to - offset) as usize],
            )?;
        }
        Ok(())
    }

    fn size_bytes(&self) -> u64 {
        self.size
    }
}

impl SalvageAdapter for VhdSalvage {
    type Detail = VhdDetail;

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            // VHD records no deleted state, stores nothing encoded and does
            // not number its blocks by where they sit.
            missing: vec![
                Feature::DeletedCandidates,
                Feature::DeletedExtents,
                Feature::ClusterSteps,
                Feature::EncodedExtents,
                Feature::GeometryHypotheses,
            ],
        }
    }

    fn find_candidates(
        &self,
        source: &dyn BlockRead,
        range: Extent,
        sink: &mut dyn Sink<Candidate<VhdDetail>>,
    ) -> Result<ScanReport, SalvageError> {
        let size = source.size_bytes();
        let range_end = range
            .end()
            .filter(|end| *end <= size)
            .ok_or(SalvageError::Bounds)?;
        let mut scan = Scan {
            range,
            sink,
            report: ScanReport::default(),
        };
        let tail = size.checked_sub(FOOTER);
        let fixed = matches!(self.layout, Some(Layout::Fixed { .. }));

        // In order of record offset: the mirror, then the header and the
        // table in whichever order they sit, then the trailing footer.
        let mirror_exists = !fixed && tail.is_some_and(|tail| tail >= FOOTER);
        if mirror_exists && scan.footer(source, 0, FooterCopy::Mirror).is_break() {
            return Ok(scan.report);
        }
        if let Some(map) = self.sparse() {
            // The table never overlaps the header, so one comes wholly first.
            let header_first = map.header_offset < map.table_offset;
            if header_first && scan.header(source, map.header_offset).is_break() {
                return Ok(scan.report);
            }
            let first = range
                .offset
                .saturating_sub(map.table_offset)
                .div_ceil(ENTRY);
            let last = range_end
                .saturating_sub(map.table_offset)
                .div_ceil(ENTRY)
                .min(map.entries);
            let mut stopped = false;
            for_each_entry(source, map.table_offset, first, last, |index, value| {
                let flow = scan.entry(map, index, value);
                stopped = flow.is_break();
                flow
            });
            if stopped || (!header_first && scan.header(source, map.header_offset).is_break()) {
                return Ok(scan.report);
            }
        }
        if let Some(tail) = tail {
            let _ = scan.footer(source, tail, FooterCopy::Tail);
        }
        Ok(scan.report)
    }

    fn walk_extents(
        &self,
        source: &dyn BlockRead,
        candidate: &Candidate<VhdDetail>,
    ) -> Result<ExtentWalk, SalvageError> {
        if candidate.state == CandidateState::Deleted {
            return Err(SalvageError::Unsupported(Feature::DeletedExtents));
        }
        match candidate.detail {
            VhdDetail::Footer { .. } | VhdDetail::DynamicHeader { .. } => {
                let record = candidate.location;
                if record.end().is_none_or(|end| end > source.size_bytes()) {
                    return Err(SalvageError::Bounds);
                }
                Ok(ExtentWalk::contiguous(
                    vec![record],
                    record.length,
                    WalkEnd::Complete,
                ))
            }
            VhdDetail::BlockEntry { index, sector } => {
                let (Some(map), Some(virtual_size)) = (self.sparse(), self.virtual_size()) else {
                    return Err(SalvageError::NoGeometry);
                };
                // An entry past the virtual size still names a whole block.
                let left = index
                    .checked_mul(map.block_size)
                    .and_then(|start| virtual_size.checked_sub(start))
                    .filter(|left| *left > 0);
                let claimed = left.map_or(map.block_size, |left| left.min(map.block_size));
                Ok(Self::walk_block(source, map, sector, claimed))
            }
        }
    }

    fn rebuild_tree(
        &self,
        _source: &dyn BlockRead,
        candidates: &[Candidate<VhdDetail>],
    ) -> Result<Tree, SalvageError> {
        let nodes = candidates
            .iter()
            .map(|child| {
                let parents = match child.detail {
                    VhdDetail::Footer { .. } => vec![ParentClaim::live(Parent::Root)],
                    VhdDetail::DynamicHeader { .. } => candidates
                        .iter()
                        .filter(|parent| {
                            matches!(
                                parent.detail,
                                VhdDetail::Footer { header_offset: Some(at), .. }
                                    if at == child.location.offset
                            )
                        })
                        .map(|parent| ParentClaim::live(Parent::Candidate(parent.location.offset)))
                        .collect(),
                    VhdDetail::BlockEntry { index, .. } => candidates
                        .iter()
                        .filter(|parent| {
                            matches!(
                                parent.detail,
                                VhdDetail::DynamicHeader { table_offset, entries }
                                    if index < entries
                                        && table_offset.checked_add(index * ENTRY)
                                            == Some(child.location.offset)
                            )
                        })
                        .map(|parent| ParentClaim::live(Parent::Candidate(parent.location.offset)))
                        .collect(),
                };
                TreeNode {
                    candidate: child.location.offset,
                    parents,
                }
            })
            .collect();
        Ok(Tree { nodes })
    }

    fn report_damage(
        &self,
        source: &dyn BlockRead,
        sink: &mut dyn Sink<Damage>,
    ) -> Result<DamageReport, SalvageError> {
        let mut report = DamageReport::default();
        for found in probe(source).findings {
            report.reported += 1;
            if sink.accept(found).is_break() {
                report.stopped = true;
                break;
            }
        }
        Ok(report)
    }

    fn read_extent(
        &self,
        source: &dyn BlockRead,
        extent: Extent,
        offset: u64,
        output: &mut [u8],
    ) -> Result<usize, SalvageError> {
        if extent.end().is_none_or(|end| end > source.size_bytes()) || offset > extent.length {
            return Err(SalvageError::Bounds);
        }
        let count = (extent.length - offset).min(output.len() as u64) as usize;
        if count > 0 {
            source
                .read_at(extent.offset + offset, &mut output[..count])
                .map_err(SalvageError::Device)?;
        }
        Ok(count)
    }
}

/// One candidate scan: the range asked for, the sink and the report so far.
struct Scan<'a> {
    range: Extent,
    sink: &'a mut dyn Sink<Candidate<VhdDetail>>,
    report: ScanReport,
}

impl Scan<'_> {
    fn starts_inside(&self, offset: u64) -> bool {
        offset >= self.range.offset && offset - self.range.offset < self.range.length
    }

    /// Lists the part of an unreadable record that lies in the range.
    fn unreadable(&mut self, record: Extent) {
        let end = (record.offset + record.length).min(self.range.offset + self.range.length);
        push_merged(
            &mut self.report.unreadable,
            Extent::new(record.offset, end - record.offset),
        );
    }

    fn emit(
        &mut self,
        location: Extent,
        integrity: Integrity,
        name: String,
        size: u64,
        detail: VhdDetail,
    ) -> ControlFlow<()> {
        self.report.candidates += 1;
        let flow = self.sink.accept(Candidate {
            location,
            kind: CandidateKind::Structure,
            state: CandidateState::Live,
            integrity,
            name: Some(name),
            size: Some(size),
            detail,
        });
        if flow.is_break() {
            self.report.stopped_at = Some(location.offset + 1);
        }
        flow
    }

    fn footer(&mut self, source: &dyn BlockRead, offset: u64, copy: FooterCopy) -> ControlFlow<()> {
        if !self.starts_inside(offset) {
            return ControlFlow::Continue(());
        }
        let location = Extent::new(offset, FOOTER);
        let footer = match read_footer(source, Some(offset)) {
            FooterRead::Found(footer) => footer,
            FooterRead::Unreadable => {
                self.unreadable(location);
                return ControlFlow::Continue(());
            }
            FooterRead::Absent | FooterRead::NoCookie => return ControlFlow::Continue(()),
        };
        // Sector 0 of a fixed disk is guest data, whatever it looks like.
        if copy == FooterCopy::Mirror && !footer.is_sparse() {
            return ControlFlow::Continue(());
        }
        let name = match copy {
            FooterCopy::Tail => "footer",
            FooterCopy::Mirror => "footer mirror",
        };
        self.emit(
            location,
            checked(footer.verified),
            name.to_owned(),
            FOOTER,
            VhdDetail::Footer {
                copy,
                header_offset: footer.is_sparse().then_some(footer.data_offset),
            },
        )
    }

    fn header(&mut self, source: &dyn BlockRead, offset: u64) -> ControlFlow<()> {
        if !self.starts_inside(offset) {
            return ControlFlow::Continue(());
        }
        let location = Extent::new(offset, HEADER);
        let Some(bytes) = read_array::<DYN_HEADER_SIZE>(source, offset) else {
            self.unreadable(location);
            return ControlFlow::Continue(());
        };
        let Some(header) = RawHeader::parse(&bytes) else {
            return ControlFlow::Continue(());
        };
        self.emit(
            location,
            checked(header.verified),
            "dynamic header".to_owned(),
            HEADER,
            VhdDetail::DynamicHeader {
                table_offset: header.table_offset,
                entries: u64::from(header.max_entries),
            },
        )
    }

    fn entry(&mut self, map: &Sparse, index: u64, value: Option<u32>) -> ControlFlow<()> {
        let location = map.entry_extent(index);
        if !self.starts_inside(location.offset) {
            return ControlFlow::Continue(());
        }
        match value {
            None => {
                self.unreadable(location);
                ControlFlow::Continue(())
            }
            Some(BAT_UNALLOCATED) => ControlFlow::Continue(()),
            Some(sector) => {
                // The format has no check over an entry, so only one that
                // cannot be right is marked failed.
                let integrity = if map.in_data_area(sector) && !map.conflicting.contains(&sector) {
                    Integrity::Unchecked
                } else {
                    Integrity::Failed
                };
                self.emit(
                    location,
                    integrity,
                    format!("block {index}"),
                    map.block_size,
                    VhdDetail::BlockEntry { index, sector },
                )
            }
        }
    }
}

fn checked(verified: bool) -> Integrity {
    if verified {
        Integrity::Verified
    } else {
        Integrity::Failed
    }
}
