//! The library constructor for a differencing child: its on-disk layout,
//! the reader it returns, its refusals, and what a read and a write do.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use img_vhd::dynamic::{BAT_UNALLOCATED, DYN_HEADER_SIZE};
use img_vhd::footer::{Footer, FOOTER_SIZE};
use img_vhd::{DiskType, VhdReader};

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("vhd-diff-create-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn make_parent(dir: &Path, size: u64) -> (PathBuf, VhdReader) {
    let path = dir.join("parent.vhd");
    let parent = VhdReader::create_fixed(&path, size).unwrap();
    let pattern: Vec<u8> = (0..size as usize).map(|i| (i % 251) as u8).collect();
    parent.write_at(0, &pattern).unwrap();
    parent.flush_writes().unwrap();
    (path, parent)
}

#[test]
fn create_differencing_writes_a_valid_child_and_returns_rw_reader() {
    let dir = scratch("layout");
    let (parent_path, parent) = make_parent(&dir, 64 * 1024);
    let size = parent.virtual_size();
    let child_path = dir.join("child.vhd");
    let block_size = 4096u32;

    let child =
        VhdReader::create_differencing(&child_path, &parent_path, size, block_size).unwrap();
    assert_eq!(child.disk_type(), DiskType::Differencing);
    assert!(child.writable(), "the returned child is writable");
    assert_eq!(child.virtual_size(), size);
    assert_eq!(child.block_size(), block_size);
    let header = child
        .dynamic_header()
        .expect("a differencing child has a dynamic header");
    assert_eq!(header.parent_name, "parent.vhd");
    assert_eq!(header.parent_unique_id, parent.footer().unique_id);
    assert!(header
        .parent_locators
        .iter()
        .all(|l| l.platform_code == [0; 4]));

    // Both footer copies are differencing footers with valid checksums.
    let mut file = File::open(&child_path).unwrap();
    let len = file.metadata().unwrap().len();
    let mut tail = [0u8; FOOTER_SIZE];
    file.seek(SeekFrom::Start(len - FOOTER_SIZE as u64))
        .unwrap();
    file.read_exact(&mut tail).unwrap();
    let mut mirror = [0u8; FOOTER_SIZE];
    file.seek(SeekFrom::Start(0)).unwrap();
    file.read_exact(&mut mirror).unwrap();
    assert_eq!(tail, mirror, "the offset-0 mirror is the trailing footer");
    let footer = Footer::parse(&tail).expect("valid footer checksum");
    assert_eq!(footer.disk_type, DiskType::Differencing);
    assert_eq!(footer.data_offset, 512);
    assert_eq!(footer.current_size, size);

    // The dynamic header parses with a valid checksum, and every BAT
    // entry is unallocated.
    let mut hbytes = [0u8; DYN_HEADER_SIZE];
    file.seek(SeekFrom::Start(footer.data_offset)).unwrap();
    file.read_exact(&mut hbytes).unwrap();
    let parsed = img_vhd::dynamic::DynamicHeader::parse(&hbytes).unwrap();
    assert_eq!(parsed.parent_name, "parent.vhd");
    let entries = parsed.max_table_entries as usize;
    let mut table = vec![0u8; entries * 4];
    file.seek(SeekFrom::Start(parsed.table_offset)).unwrap();
    file.read_exact(&mut table).unwrap();
    assert!(
        table
            .chunks_exact(4)
            .all(|e| u32::from_be_bytes([e[0], e[1], e[2], e[3]]) == BAT_UNALLOCATED),
        "every BAT entry of a fresh differencing child is unallocated"
    );

    drop(child);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_created_child_reads_through_and_marks_only_what_is_written() {
    let dir = scratch("rw");
    let (parent_path, parent) = make_parent(&dir, 64 * 1024);
    let size = parent.virtual_size();
    let child_path = dir.join("child.vhd");
    let child = VhdReader::create_differencing(&child_path, &parent_path, size, 4096).unwrap();

    let mut before = vec![0u8; 4096];
    parent.read_at(0, &mut before).unwrap();
    let mut got = vec![0u8; 4096];
    child.read_at(0, &mut got).unwrap();
    assert_eq!(got, before, "unmarked sectors read through to the parent");

    child.write_at(512, &[0xCD; 512]).unwrap();
    child.flush_writes().unwrap();
    let mut sector = [0u8; 512];
    child.read_at(512, &mut sector).unwrap();
    assert_eq!(sector, [0xCD; 512], "the written sector is the child's");
    let mut next = [0xCD; 512];
    child.read_at(1024, &mut next).unwrap();
    assert_eq!(
        &next[..],
        &before[1024..1536],
        "the next sector still reads the parent"
    );

    // A fresh handle reads the same bytes.
    drop(child);
    let reopened = VhdReader::open_rw(&child_path).unwrap();
    let mut sector = [0u8; 512];
    reopened.read_at(512, &mut sector).unwrap();
    assert_eq!(sector, [0xCD; 512]);
    let mut next = [0xCD; 512];
    reopened.read_at(1024, &mut next).unwrap();
    assert_eq!(&next[..], &before[1024..1536]);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn create_differencing_refuses_bad_arguments_without_leaving_a_file() {
    let dir = scratch("refuse");
    let (parent_path, _parent) = make_parent(&dir, 64 * 1024);
    let child_path = dir.join("child.vhd");

    for (what, path, parent, size, block) in [
        (
            "missing parent",
            &child_path,
            dir.join("missing.vhd"),
            64 * 1024,
            4096u32,
        ),
        ("zero size", &child_path, parent_path.clone(), 0, 4096),
        (
            "unaligned size",
            &child_path,
            parent_path.clone(),
            64 * 1024 + 1,
            4096,
        ),
        (
            "block size not a power of two",
            &child_path,
            parent_path.clone(),
            64 * 1024,
            3000,
        ),
        (
            "block size below a sector",
            &child_path,
            parent_path.clone(),
            64 * 1024,
            256,
        ),
        (
            "mismatched parent size",
            &child_path,
            parent_path.clone(),
            128 * 1024,
            4096,
        ),
    ] {
        match VhdReader::create_differencing(path, &parent, size, block) {
            Err(_) => {}
            Ok(_) => panic!("{what}: was accepted"),
        }
        assert!(
            !path.exists(),
            "{what}: a refused create left a file behind"
        );
    }

    let not_vhd = dir.join("not.vhd");
    std::fs::write(&not_vhd, b"not a vhd").unwrap();
    assert!(VhdReader::create_differencing(&child_path, &not_vhd, 64 * 1024, 4096).is_err());
    assert!(
        !child_path.exists(),
        "an invalid parent left a child file behind"
    );

    let _ = std::fs::remove_dir_all(&dir);
}
