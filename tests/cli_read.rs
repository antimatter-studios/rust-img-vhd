//! `img.vhd read -o FILE` stages into a private, unpredictable temporary
//! file beside FILE and refuses an output that would overwrite the image it
//! is reading.
//!
//! The old staging name was a predictable `FILE.partial`: a pre-existing
//! symlink there was followed and its target truncated. The regression test
//! leaves such a symlink beside the output and checks that its sentinel
//! target is untouched while the image is still written.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use crate::common::{first_difference, read_region, snapshot};

const TOOL: &str = env!("CARGO_BIN_EXE_rust-img-vhd");

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("img-vhd-read-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn img(args: &[&str]) -> Command {
    let mut cmd = Command::new(TOOL);
    cmd.arg("img").args(args);
    cmd
}

fn create_dynamic(vhd: &Path, size: &str) {
    let made = img(&[vhd.to_str().unwrap(), "create", size])
        .output()
        .unwrap();
    assert!(
        made.status.success(),
        "{}",
        String::from_utf8_lossy(&made.stderr)
    );
}

fn write_guest(vhd: &Path, offset: &str, bytes: &[u8]) {
    let mut child = img(&[vhd.to_str().unwrap(), "write", "--offset", offset])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(bytes).unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "write at {offset}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn read_output(vhd: &Path, dest: &Path) -> Output {
    img(&[vhd.to_str().unwrap(), "read", "-o", dest.to_str().unwrap()])
        .output()
        .unwrap()
}

fn assert_raw_contains(dest: &Path, offset: u64, expected: &[u8]) {
    assert_eq!(
        read_region(dest, offset, expected.len()),
        expected,
        "{} does not carry the guest bytes at {offset}",
        dest.display()
    );
}

#[test]
fn read_writes_the_output_and_replaces_an_existing_file() {
    let dir = scratch("normal");
    let vhd = dir.join("disk.vhd");
    let dest = dir.join("disk.raw");
    create_dynamic(&vhd, "4M");
    let payload = b"the guest bytes";
    write_guest(&vhd, "4096", payload);

    // A pre-existing destination is replaced, as `read -o` has always done.
    std::fs::write(&dest, b"stale contents").unwrap();
    let out = read_output(&vhd, &dest);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let expected_len = img_vhd::VhdReader::open(&vhd).unwrap().virtual_size();
    assert_eq!(
        std::fs::metadata(&dest).unwrap().len(),
        expected_len,
        "read -o did not write the whole virtual disk"
    );
    assert_raw_contains(&dest, 4096, payload);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A stale symlink at the old predictable `FILE.partial` path is neither
/// followed nor moved over `FILE`.
#[cfg(unix)]
#[test]
fn read_ignores_a_stale_partial_symlink() {
    use std::os::unix::fs::symlink;

    let dir = scratch("stale-partial");
    let vhd = dir.join("disk.vhd");
    let dest = dir.join("disk.raw");
    let sentinel = dir.join("sentinel.txt");
    let stale = dir.join("disk.raw.partial");
    create_dynamic(&vhd, "4M");
    let payload = b"still written";
    write_guest(&vhd, "512", payload);

    let sentinel_bytes = b"do not touch this sentinel";
    std::fs::write(&sentinel, sentinel_bytes).unwrap();
    symlink(&sentinel, &stale).unwrap();

    let out = read_output(&vhd, &dest);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        read_region(&sentinel, 0, sentinel_bytes.len()),
        sentinel_bytes,
        "the stale .partial symlink's target was clobbered"
    );
    assert_eq!(
        std::fs::metadata(&sentinel).unwrap().len(),
        sentinel_bytes.len() as u64,
        "the stale .partial symlink's target changed length"
    );
    assert!(
        std::fs::symlink_metadata(&stale)
            .unwrap()
            .file_type()
            .is_symlink(),
        "the stale .partial symlink was consumed"
    );
    assert_raw_contains(&dest, 512, payload);
    let _ = std::fs::remove_dir_all(&dir);
}

/// `read -o` refuses an output path that is the image itself, leaving the
/// image as it was.
#[test]
fn read_refuses_an_output_that_aliases_the_image() {
    let dir = scratch("alias");
    let vhd = dir.join("disk.vhd");
    create_dynamic(&vhd, "4M");
    write_guest(&vhd, "0", b"source image");
    let before = snapshot(&vhd);

    let spelled = dir.join(".").join("disk.vhd");
    let out = read_output(&vhd, &spelled);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(1),
        "an aliased output was accepted: {stderr}"
    );
    assert!(
        stderr.contains("is the image being read"),
        "refused, but not for aliasing the image: {stderr}"
    );
    assert!(
        first_difference(&vhd, &before).is_none(),
        "the refused aliased read changed the image"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

/// A symlink to the image is the same file as the image, so it is refused
/// too rather than replacing the link.
#[cfg(unix)]
#[test]
fn read_refuses_an_output_symlink_to_the_image() {
    use std::os::unix::fs::symlink;

    let dir = scratch("alias-symlink");
    let vhd = dir.join("disk.vhd");
    let link = dir.join("alias.raw");
    create_dynamic(&vhd, "4M");
    let before = snapshot(&vhd);
    symlink(&vhd, &link).unwrap();

    let out = read_output(&vhd, &link);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert_eq!(
        out.status.code(),
        Some(1),
        "an output symlink to the image was accepted: {stderr}"
    );
    assert!(
        stderr.contains("is the image being read"),
        "refused, but not for aliasing the image: {stderr}"
    );
    assert!(
        first_difference(&vhd, &before).is_none(),
        "the refused aliased read changed the image"
    );
    assert!(
        std::fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink(),
        "the refused read replaced the output symlink"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
