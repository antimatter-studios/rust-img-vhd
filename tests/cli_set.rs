//! `img.vhd set` changes supported footer fields through the CLI.
//!
//! It round-trips `vhd.saved_state` on fixed and dynamic images, updates
//! both footer copies of a dynamic image, preserves every other footer field
//! and the guest's bytes, and refuses unknown keys, bad values and a
//! read-only image without changing it.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use crate::common::{first_difference, read_region, read_tail, snapshot};

const TOOL: &str = env!("CARGO_BIN_EXE_rust-img-vhd");

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("img-vhd-set-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn img(args: &[&str]) -> Command {
    let mut cmd = Command::new(TOOL);
    cmd.arg("img").args(args);
    cmd
}

fn run(args: &[&str]) -> Output {
    img(args).output().unwrap()
}

fn create(path: &Path, kind: &str) {
    let out = run(&[path.to_str().unwrap(), "create", "8M", "--type", kind]);
    assert!(
        out.status.success(),
        "create {kind}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn write_guest(path: &Path, offset: u64, bytes: &[u8]) {
    let mut child = img(&[
        path.to_str().unwrap(),
        "write",
        "--offset",
        &offset.to_string(),
    ])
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

fn set(path: &Path, key: &str, value: &str) -> Output {
    img(&[path.to_str().unwrap(), "set", key, value])
        .output()
        .unwrap()
}

fn info(path: &Path) -> serde_json::Value {
    let out = run(&[path.to_str().unwrap(), "info"]);
    assert!(
        out.status.success(),
        "info: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("info prints JSON")
}

fn get(path: &Path, key: &str) -> String {
    let out = run(&[path.to_str().unwrap(), "get", key, "--text"]);
    assert!(
        out.status.success(),
        "get {key}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim_end().to_owned()
}

fn read_guest(path: &Path, offset: u64, length: u64) -> Vec<u8> {
    let out = run(&[
        path.to_str().unwrap(),
        "read",
        "--offset",
        &offset.to_string(),
        "--length",
        &length.to_string(),
    ]);
    assert!(
        out.status.success(),
        "read: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}

fn without_mutated(mut info: serde_json::Value) -> serde_json::Value {
    // saved_state is the field being changed; footer_recovered_from_mirror
    // describes which copy this open used, not a footer field.
    let vhd = info.get_mut("vhd").unwrap().as_object_mut().unwrap();
    vhd.remove("saved_state");
    vhd.remove("footer_recovered_from_mirror");
    info
}

fn assert_footer_only_changed(before: &[u8], after: &[u8], saved: u8) {
    assert_eq!(
        &before[..64],
        &after[..64],
        "footer fields before the checksum moved"
    );
    assert_eq!(&before[68..84], &after[68..84], "unique_id moved");
    assert_eq!(after[84], saved, "saved_state byte");
    assert_eq!(&before[85..], &after[85..], "reserved footer bytes moved");
    // The checksum covers the saved_state byte: it moves when that byte
    // changes, and returns when the byte returns.
    if before[84] == saved {
        assert_eq!(
            &before[64..68],
            &after[64..68],
            "checksum moved for an unchanged saved_state"
        );
    } else {
        assert_ne!(
            &before[64..68],
            &after[64..68],
            "checksum was not recomputed"
        );
    }
}

#[test]
fn set_saved_state_round_trips_on_fixed_and_dynamic_images() {
    for kind in ["fixed", "dynamic"] {
        let dir = scratch(kind);
        let path = dir.join(format!("{kind}.vhd"));
        create(&path, kind);
        write_guest(&path, 0, b"first-sector-guest");
        write_guest(&path, 4096, b"guest-bytes");

        let before = info(&path);
        let before_tail = read_tail(&path, 512);
        let before_first = read_region(&path, 0, 512);
        let len_before = std::fs::metadata(&path).unwrap().len();

        let out = set(&path, "vhd.saved_state", "true");
        assert!(
            out.status.success(),
            "{kind} set true: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(get(&path, "vhd.saved_state"), "true", "{kind}");
        assert_eq!(info(&path)["vhd"]["saved_state"], true, "{kind}");
        assert_eq!(
            without_mutated(info(&path)),
            without_mutated(before.clone()),
            "{kind}: another property changed"
        );

        let after_tail = read_tail(&path, 512);
        assert_footer_only_changed(&before_tail, &after_tail, 1);
        assert_eq!(
            std::fs::metadata(&path).unwrap().len(),
            len_before,
            "{kind}: set changed the file length"
        );
        assert_eq!(
            read_guest(&path, 0, 18),
            b"first-sector-guest",
            "{kind}: guest bytes at the start changed"
        );
        assert_eq!(
            read_guest(&path, 4096, 11),
            b"guest-bytes",
            "{kind}: guest bytes changed"
        );
        if kind == "fixed" {
            assert_eq!(
                read_region(&path, 0, 512),
                before_first,
                "fixed: offset 0 is guest data and must not be a mirror"
            );
        } else {
            assert_eq!(
                read_region(&path, 0, 512),
                after_tail,
                "dynamic: the offset-0 mirror does not match the trailing footer"
            );
        }

        let out = set(&path, "vhd.saved_state", "false");
        assert!(
            out.status.success(),
            "{kind} set false: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(get(&path, "vhd.saved_state"), "false", "{kind}");
        assert_eq!(info(&path)["vhd"]["saved_state"], false, "{kind}");
        let after_false = read_tail(&path, 512);
        assert_footer_only_changed(&before_tail, &after_false, 0);
        if kind == "fixed" {
            assert_eq!(
                read_region(&path, 0, 512),
                before_first,
                "fixed: offset 0 is still guest data"
            );
        } else {
            assert_eq!(
                read_region(&path, 0, 512),
                after_false,
                "dynamic: the mirror follows saved_state false"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn set_refuses_unknown_keys_and_bad_values_with_status_two_and_leaves_the_image() {
    let dir = scratch("refusal");
    let path = dir.join("disk.vhd");
    create(&path, "fixed");
    write_guest(&path, 4096, b"keep-me");
    let before = snapshot(&path);

    for (key, value) in [
        ("vhd.unique_id", "0"),
        ("vhd.saved_state", "yes"),
        ("vhd.saved_state", "1"),
        ("vhd.saved_state", "TRUE"),
        ("no.such.key", "true"),
    ] {
        let out = set(&path, key, value);
        assert_eq!(
            out.status.code(),
            Some(2),
            "{key}={value} exited {:?}: {}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.stdout.is_empty(), "{key}={value} printed on stdout");
        let err: serde_json::Value =
            serde_json::from_slice(&out.stderr).expect("a structured error");
        assert_eq!(err["code"], 2, "{key}={value}: {err}");
        assert!(
            first_difference(&path, &before).is_none(),
            "{key}={value} changed the image"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn set_refuses_a_read_only_image_with_status_one_and_leaves_it() {
    let dir = scratch("readonly");
    let path = dir.join("disk.vhd");
    create(&path, "fixed");
    write_guest(&path, 4096, b"keep-me");
    let before = snapshot(&path);
    set_read_only(&path, true);

    let out = set(&path, "vhd.saved_state", "true");
    set_read_only(&path, false);

    assert_eq!(
        out.status.code(),
        Some(1),
        "read-only set exited {:?}: {}",
        out.status.code(),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.stdout.is_empty(), "read-only set printed on stdout");
    let err: serde_json::Value = serde_json::from_slice(&out.stderr).expect("a structured error");
    assert_eq!(err["code"], 1, "{err}");
    assert!(
        first_difference(&path, &before).is_none(),
        "the refused set changed the read-only image"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
fn set_read_only(path: &Path, readonly: bool) {
    use std::os::unix::fs::PermissionsExt;
    let mode = if readonly { 0o444 } else { 0o644 };
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

#[cfg(not(unix))]
fn set_read_only(path: &Path, readonly: bool) {
    let mut permissions = std::fs::metadata(path).unwrap().permissions();
    permissions.set_readonly(readonly);
    std::fs::set_permissions(path, permissions).unwrap();
}
