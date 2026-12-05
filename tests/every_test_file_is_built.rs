//! Every `tests/*.rs` is compiled into a test program.
//!
//! `Cargo.toml` sets `autotests = false`, so cargo builds only the targets
//! it names. A new file under `tests/` that is neither a `mod` of
//! `tests/main.rs` nor a `[[test]]` target of its own would compile into
//! nothing and its tests would never run, with every suite still green.

use std::collections::BTreeSet;
use std::path::Path;

#[test]
fn every_test_file_is_a_module_of_main_or_a_target_of_its_own() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let manifest: toml::Table = std::fs::read_to_string(root.join("Cargo.toml"))
        .unwrap()
        .parse()
        .expect("Cargo.toml parses as TOML");
    let targets: BTreeSet<String> = manifest
        .get("test")
        .and_then(toml::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|t| t.get("path").and_then(toml::Value::as_str))
        .map(str::to_string)
        .collect();
    assert!(
        targets.contains("tests/main.rs"),
        "Cargo.toml names no tests/main.rs target: {targets:?}"
    );

    let main = std::fs::read_to_string(root.join("tests/main.rs")).unwrap();
    let modules: BTreeSet<String> = main
        .lines()
        .filter_map(|l| l.trim().strip_prefix("mod "))
        .filter_map(|l| l.strip_suffix(';'))
        .map(|m| format!("tests/{m}.rs"))
        .collect();
    // CONTROL: the scan must see this file's own module line.
    assert!(
        modules.contains("tests/every_test_file_is_built.rs"),
        "the scan of tests/main.rs found {modules:?}"
    );

    let mut unbuilt = Vec::new();
    for entry in std::fs::read_dir(root.join("tests")).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().and_then(|e| e.to_str()) != Some("rs") {
            continue;
        }
        let name = format!("tests/{}", path.file_name().unwrap().to_string_lossy());
        if !targets.contains(&name) && !modules.contains(&name) {
            unbuilt.push(name);
        }
    }
    unbuilt.sort();
    assert!(
        unbuilt.is_empty(),
        "these files are in no test program: {unbuilt:?}; add `mod <name>;` to \
         tests/main.rs, or a [[test]] entry to Cargo.toml saying why it needs \
         its own process"
    );
}
