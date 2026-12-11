//! Shared test fixtures.
//!
//! The temp-path type, and the file helpers that keep a test's disk images
//! on disk. The *byte-level* fixtures deliberately stay in each test file,
//! writing literal offsets rather than importing `img_vhd::format` — see
//! that module's docs for why the second opinion is worth the repetition.
//!
//! # Disk images live on disk
//!
//! A test reads the structure it inspects, never the whole image: a footer
//! is the last 512 bytes, a header is its own 1 KiB. Comparing two images,
//! or an image with what it should hold, goes a mebibyte at a time. An
//! image read whole into a `Vec` is held for as long as the test runs, and
//! libtest runs many tests at once, so a few hundred MiB per test becomes
//! gigabytes per binary. `tests/scripts/test-images-stay-on-disk.sh`
//! refuses a whole-file read coming back.

#![allow(dead_code)] // each test binary uses a subset

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use fs_core::test_support::{FileVolume, ImageDevice};
use fs_core::{BlockDevice, BlockRead, FileDevice};

/// How much of an image a comparison or a generated file holds at once.
pub const CHUNK: usize = 1 << 20;

/// The `len` bytes at `offset` of the file at `path`: a structure to
/// inspect, never a whole image.
pub fn read_region(path: &Path, offset: u64, len: usize) -> Vec<u8> {
    let mut file = File::open(path).unwrap_or_else(|e| panic!("open {}: {e}", path.display()));
    file.seek(SeekFrom::Start(offset)).expect("seek the image");
    let mut buf = vec![0u8; len];
    file.read_exact(&mut buf)
        .unwrap_or_else(|e| panic!("read {len} bytes at {offset} of {}: {e}", path.display()));
    buf
}

/// The last `len` bytes of the file at `path`: a VHD's footer, for one.
pub fn read_tail(path: &Path, len: usize) -> Vec<u8> {
    let size = std::fs::metadata(path)
        .unwrap_or_else(|e| panic!("measure {}: {e}", path.display()))
        .len();
    assert!(
        size >= len as u64,
        "{} is {size} bytes, shorter than the {len} asked for",
        path.display()
    );
    read_region(path, size - len as u64, len)
}

/// Write `bytes` at `offset` of the existing file at `path`.
pub fn write_region(path: &Path, offset: u64, bytes: &[u8]) {
    let mut file = OpenOptions::new()
        .write(true)
        .open(path)
        .unwrap_or_else(|e| panic!("open {}: {e}", path.display()));
    file.seek(SeekFrom::Start(offset)).expect("seek the image");
    file.write_all(bytes)
        .unwrap_or_else(|e| panic!("write {} bytes at {offset}: {e}", bytes.len()));
}

/// Create the file at `path`, `len` bytes long, byte `i` being `byte(i)`,
/// written a mebibyte at a time.
pub fn write_generated(path: &Path, len: u64, byte: impl Fn(u64) -> u8) {
    let mut file = File::create(path).unwrap_or_else(|e| panic!("create {}: {e}", path.display()));
    let mut chunk = vec![0u8; CHUNK];
    let mut at = 0u64;
    while at < len {
        let want = CHUNK.min((len - at) as usize);
        for (i, b) in chunk[..want].iter_mut().enumerate() {
            *b = byte(at + i as u64);
        }
        file.write_all(&chunk[..want]).expect("write the image");
        at += want as u64;
    }
}

/// The first offset in `0..len` at which `read` disagrees with `expected`,
/// a mebibyte at a time. `read(at, buf)` fills `buf` with the bytes at
/// `at`: a file's, or a reader's virtual disk's.
pub fn first_mismatch(
    len: u64,
    mut read: impl FnMut(u64, &mut [u8]),
    expected: impl Fn(u64) -> u8,
) -> Option<u64> {
    let mut chunk = vec![0u8; CHUNK];
    let mut at = 0u64;
    while at < len {
        let want = CHUNK.min((len - at) as usize);
        read(at, &mut chunk[..want]);
        if let Some(i) = (0..want).find(|&i| chunk[i] != expected(at + i as u64)) {
            return Some(at + i as u64);
        }
        at += want as u64;
    }
    None
}

/// The first offset at which the files at `a` and `b` differ, a mebibyte
/// of each at a time; their common length when one is a prefix of the
/// other.
pub fn first_difference(a: &Path, b: &Path) -> Option<u64> {
    let open = |p: &Path| File::open(p).unwrap_or_else(|e| panic!("open {}: {e}", p.display()));
    let (mut left, mut right) = (open(a), open(b));
    let (la, lb) = (
        left.metadata().expect("measure a").len(),
        right.metadata().expect("measure b").len(),
    );
    let len = la.min(lb);
    let mut theirs = vec![0u8; CHUNK];
    let mut ours = vec![0u8; CHUNK];
    let mut at = 0u64;
    while at < len {
        let want = CHUNK.min((len - at) as usize);
        left.read_exact(&mut ours[..want]).expect("read a");
        right.read_exact(&mut theirs[..want]).expect("read b");
        if let Some(i) = (0..want).find(|&i| ours[i] != theirs[i]) {
            return Some(at + i as u64);
        }
        at += want as u64;
    }
    (la != lb).then_some(len)
}

/// A copy of the file at `path` beside it, made by the operating system
/// rather than through this process's memory, removed on drop: the
/// "before" of a before/after comparison.
pub fn snapshot(path: &Path) -> TempPath {
    let mut copy = path.as_os_str().to_owned();
    copy.push(".before");
    let copy = TempPath(PathBuf::from(copy));
    std::fs::copy(path, &*copy).unwrap_or_else(|e| panic!("copy {}: {e}", path.display()));
    copy
}

/// A temp-file path that removes its file on drop.
///
/// Written three times before this — twice as an RAII type and once, in
/// `synthetic.rs`, as a bare `PathBuf` with a `remove_file` call at the
/// end of each test. That third one leaked: a test that panics on an
/// assertion never reaches its last line, so every failing run left a
/// fixture behind in the temp directory. On CI that is invisible; on a
/// developer's machine it accumulates, and the images here are up to a
/// few MiB each.
///
/// `Drop` runs during unwinding, so this cleans up on the failing path
/// too — which is the only path that ever leaked.
pub struct TempPath(PathBuf);

impl std::ops::Deref for TempPath {
    type Target = Path;
    fn deref(&self) -> &Path {
        &self.0
    }
}

impl AsRef<Path> for TempPath {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempPath {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// A unique temp path: `<prefix>_<pid>_<n>_<name>.<ext>`.
///
/// The pid keeps two concurrent `cargo test` runs apart; the counter
/// keeps two tests in the same binary apart. Both are needed — cargo
/// runs test binaries in parallel *and* runs the tests inside one
/// binary on several threads.
pub fn tmp_path_with(prefix: &str, name: &str, ext: &str) -> TempPath {
    unique_path_in(std::env::temp_dir(), prefix, name, ext)
}

/// The same unique, self-removing path, in the process's working
/// directory instead of the temp directory.
///
/// For the one kind of test whose point is that a file sits somewhere
/// `tmp_path_with` is not. A fixed name there is shared by every
/// concurrent `cargo test` in the checkout, so one run's cleanup can
/// delete the other's fixture mid-test; and a bare `remove_file` at the
/// end of the test is skipped by a panic before it, leaving the file in
/// the repository.
pub fn cwd_path_with(prefix: &str, name: &str, ext: &str) -> TempPath {
    unique_path_in(
        std::env::current_dir().expect("the working directory is readable"),
        prefix,
        name,
        ext,
    )
}

fn unique_path_in(mut p: PathBuf, prefix: &str, name: &str, ext: &str) -> TempPath {
    use std::sync::atomic::{AtomicU32, Ordering};
    static N: AtomicU32 = AtomicU32::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    p.push(format!("{prefix}_{}_{n}_{name}.{ext}", std::process::id()));
    TempPath(p)
}

/// A test's disk image: a sparse file beside the test executable (a
/// disk-backed directory, never tmpfs), removed when the last handle on it
/// closes. rust-fs-core's `FileVolume` owns the file; this keeps the one
/// writer the fixtures write through.
pub struct Scratch {
    volume: FileVolume,
    writer: ImageDevice,
}

impl Scratch {
    /// A zero-filled image of `len` bytes.
    pub fn new(len: u64) -> Self {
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
    pub fn write(&self, offset: u64, bytes: &[u8]) {
        self.writer
            .write_at(offset, bytes)
            .expect("write the test image");
    }

    /// The `len` bytes at `offset`: a structure to inspect, never a whole
    /// image.
    pub fn read(&self, offset: u64, len: usize) -> Vec<u8> {
        let mut bytes = vec![0; len];
        self.writer
            .read_at(offset, &mut bytes)
            .expect("read the test image");
        bytes
    }

    /// The image, read through a handle of its own.
    pub fn read_only(&self) -> Arc<FileDevice> {
        Arc::new(FileDevice::open(self.volume.path()).expect("open the test image to read"))
    }
}
