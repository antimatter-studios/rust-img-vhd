# Changelog

Notable changes to `rust-img-vhd` (published as `am-img-vhd` until its last version), newest first. This is a `0.x` crate, so the
**minor** is the compatibility boundary: a minor bump may break API, a patch
never does.


Changes not yet released are fragments in [`changelog.d/`](changelog.d/), one per
pull request; a release gathers them into a section here.

## [Unreleased]

## [0.10.0] — 2027-01-01

### Changed

- **Breaking:** Upgraded to rust-fs-core 0.8.1. Rust callers that pass block devices or use the salvage traits must use rust-fs-core 0.8. The VHD C API continues to use the core device handles.

### Fixed

- `img.vhd read -o` stages through a private temporary file in the output
  directory and atomically replaces the destination, so a pre-existing
  `<output>.partial` symlink is not followed or clobbered.
- `img.vhd read -o` refuses an output path that aliases the source image.

## [0.9.1] — 2026-12-23

### Fixed

- The release workflow builds its qemu validation with the `ffi` feature, as CI does. 0.9.0 was tagged but never published, because that build failed; 0.9.1 is its first release.

## [0.9.0] — 2026-12-22

### Added

- Releases carry the command-line tool for Windows, as `windows-x86_64` and `windows-arm64` zips.

- **The C ABI creates dynamic VHD images (`vhd_create_dynamic`)** (#188). It takes the path, virtual size in bytes and block size, validates and rounds them as `VhdReader::create_dynamic` does, returns an `FsCoreDevice` handle and reports a refusal through `fs_core_last_error_message()` without creating or truncating the file.

- **A differencing image is created by the library and the CLI.** `VhdReader::create_differencing` writes a valid child with its parent's unique id and file name and returns a writable reader, and `img.vhd create --type differencing --parent` creates one and reports it.

- Writing to differencing VHD images marks only the written sectors in each block bitmap, so every other sector still reads through to the parent.

- **`VhdReader::resize` grows a fixed or dynamic VHD** (#186). `current_size` and the footer's CHS geometry move to the new virtual size with valid checksums on the trailing footer and the offset-0 mirror, while `original_size`, `unique_id`, timestamp and every existing guest byte are preserved; a dynamic image keeps its BAT entries, allocated blocks and bitmaps. Shrinking and differencing images are refused before anything is written.
- **`img.vhd IMAGE resize SIZE` grows an image** (#186). It reports the new `virtual_size`, rounds up to a whole CHS geometry as `create` does, and refuses zero, non-sector and shrinking sizes, leaving the image untouched.

- **`VhdReader::set_saved_state` changes the footer's saved-state flag** (#187). It writes the updated footer with a recomputed checksum to the trailing slot and, for dynamic and differencing images, to the offset-0 mirror, preserving every other footer field, `unique_id` and all guest bytes. A fixed image writes no mirror over guest data, and a failed write leaves at least one valid footer so the image still opens; a read-only reader is refused before anything is written.
- **`img.vhd IMAGE set vhd.saved_state true|false` updates the flag** (#187). `vhd.saved_state` is the documented allowlist key: unknown keys and values other than `true` or `false` exit 2 and a read-only image exits 1, leaving the image untouched. `qemu-img` still reads the image and the same guest bytes, and `info` and `get` report the new value.

### Changed

- **The C ABI symbol check is rust-fs-core's, run in place** (#651). `chore staticlib` and CI call `../rust-fs-core/scripts/check-c-abi-symbols.sh`, so this repository keeps no copy of the script or its guard.

- **The C ABI is behind an `ffi` feature, off by default** (#176). `capi`
  and rust-fs-core's `ffi` module beneath it compile only with
  `features = ["ffi"]`, so a Rust crate that depends on this one no longer
  links a second copy of core's `fs_core_*` symbols. A consumer of the C
  ABI (the static library and `include/img_vhd.h`) must now ask for
  `ffi`; `chore staticlib` does.

### Fixed

- On Windows, `img.vhd write` refuses the image as its own input and says so; an image smaller than its virtual disk used to be written into itself.

## [0.8.0] — 2026-12-16

### Changed

- **Breaking:** Upgraded to rust-fs-core 0.7.1. Rust callers that pass block devices or use the salvage traits must use rust-fs-core 0.7. The VHD C API continues to use the core device handles.

## [0.7.0] — 2026-12-12

### Added

- `img_vhd::salvage::VhdSalvage` reads a damaged VHD through rust-fs-core's salvage verbs: it uses either footer copy, the dynamic header on its own and every readable BAT entry, and reports the damage it finds.
- `VhdSalvage::virtual_disk` rebuilds the virtual disk as a read-only block source. Ranges whose contents cannot be known are listed and fail to read, so they are never mistaken for zeros.

### Changed

- Builds against the published rust-fs-core 0.5.2 from crates.io instead of a git revision of it.
- **Pull requests run a quick CI profile and the merge queue runs the full
  pipeline.** A pull request runs unit tests on one runner, clippy, fmt,
  docs, the script guards and semver; the merge queue, pushes to main,
  manual dispatches and any other event run every leg as before, and ci-ok
  refuses a missing plan, a missing job and any unexpected skip (#155).

### Fixed

- Opening a dynamic or differencing image no longer holds its whole block table in memory, which took twice the table's size: a 2 TiB disk in 128 KiB blocks, with a 64 MiB table, now opens in under 16 MiB instead of 130 to 195 MiB. The table is checked a mebibyte at a time and looked up through a cache of at most 4 MiB, and the same images are refused for the same reasons.
- A block table that changes underneath an open image is now refused: a part of it read again must be the part that was checked when the image was opened.
- Piped writes are staged in a private temporary file before image writes begin. The command still refuses oversized input before it writes, and it streams the validated payload in fixed-size chunks. The staging volume needs free space for the pipe data.

## [0.6.1] — 2026-10-11

### Added

- **`docs/features.md`, a features page kept current by every pull request.**
  Each feature's state, the release it shipped in, its tracking issue and the
  test that checks it. The README's status checklist is a short summary
  pointing to it.

### Fixed

- **A checkout builds without rust-fs-core beside it.** `rust-fs-core` is a
  crates.io dependency again, at the version `Cargo.lock` records, in both
  `Cargo.toml` and `fuzz/Cargo.toml`. Building from a checkout or a release
  tag no longer fails with `failed to read ../rust-fs-core/Cargo.toml`. That
  build is the only way to get the tool on Windows. A `standalone` CI job
  builds the tool from a lone checkout on Linux and Windows. The README
  describes the build and the Windows `default-host` setting (#148).
- **A cold cache no longer fails a test tier on its line count.** The
  `test (release)` and `qemu-validation` jobs build their tests in a step
  before the budgeted one, so cargo's `Downloaded` and `Compiling` lines stay
  out of the budget. `tests/ci_profile.rs` refuses a budgeted `cargo test`
  that no earlier step builds (#143).

### Changed

- **The family's scripts run in place from rust-fs-core, and this repository
  keeps no copy.** `scripts/core.sh` and `scripts/tier.sh` are gone; CI and
  chores run `../rust-fs-core/scripts/NAME.sh` at the pinned version
  (rust-fs-core 0.3.2, #212).
- **A release's notes are its CHANGELOG section.** The release workflow
  takes the GitHub release's body from `scripts/core.sh release-notes` and
  refuses a tag the CHANGELOG does not describe, before anything is
  published (rust-fs-core#209). It depends on rust-fs-core 0.3.1.

## [0.6.0] — 2026-10-06

### Changed

- **Published as `rust-img-vhd`, the repository's name.** The crate was `am-img-vhd`
  until its last version, which stays on crates.io pointing here. A
  dependent changes one line in `Cargo.toml`; the import moves from `vhd` to `img_vhd`, and the C symbols are unchanged.
- **Depends on `rust-fs-core` 0.3.0**, the same library under its new name.

## [0.5.2] — 2026-10-06

### Renamed

- **The last version published as `am-img-vhd`.** The crate is renamed to
  `rust-img-vhd`, the repository's name; every later version is published under
  that name only, starting at 0.6.0. The description and the README say where
  the crate went. The import changes too: `use vhd::...` becomes `use img_vhd::...`.


### Changed

- **The release tarballs are packaged, attested and attached by
  rust-fs-core's `release-cli` workflow, not by a copy here** (#134).
  `release.yml`'s `package-cli` and `release-cli` jobs become one `cli` job
  calling `antimatter-studios/rust-fs-core/.github/workflows/release-cli.yml`
  at v0.2.23, pinned by commit SHA; `scripts/package-cli.sh` and its test
  are gone, and `ci.yml` and `chore package:cli` package through
  `scripts/core.sh package-cli`. What ships is declared in `Cargo.toml`'s
  `[package.metadata.package-cli]` and the tarball's layout is unchanged.
  The attestations now name the shared workflow, so a tarball is verified
  with `--signer-workflow
  antimatter-studios/rust-fs-core/.github/workflows/release-cli.yml`.
  am-fs-core moves to v0.2.23, the first release that carries it.

## [0.5.1] — 2026-09-30

### Fixed

- **The release packages the command-line tool on macOS.** 0.5.0's
  `darwin-arm64` leg failed in `scripts/package-cli.sh`: macOS's `/bin/bash`
  is 3.2, which ends a `$( )` at the first `)` of a bare `case` pattern, so
  the check for members outside the install-prefix layout did not parse and
  0.5.0 has no tarballs or GitHub release. Every pattern in that
  substitution now opens with `(`, which every bash parses. 0.5.0 is on
  crates.io; the library is unchanged.

## [0.5.0] — 2026-09-30

### Added

- **`img.vhd`, the command-line tool**, one multi-call binary named
  `rust-img-vhd` behind a new `cli` feature (clap, MIT/Apache-2.0), so the
  static library gains no dependency. `img.vhd <image> info`/`get [key]`
  reports the image as JSON (`--text` for people), and `read [--offset N]
  [--length N] [-o FILE]` streams the guest's raw bytes, the whole virtual
  disk when no range is given. `write --offset N` writes stdin into a fixed or
  dynamic image, refusing input that would run past the end before writing
  any of it; a differencing image answers `not implemented`. `create <size>
  [--type fixed|dynamic] [--block-size N] [--force]` makes a new image,
  rounded up to a whole CHS geometry as qemu-img rounds. `resize` and `set`
  answer `not implemented` (exit 3). `rust-img-vhd doctor` checks that the `img.vhd` on `PATH` is this
  one. `chore test:cli` tests the installed tool against `qemu-img`, and CI
  runs it on every pull request. Man pages (section 1, one per name and per
  subcommand) and zsh, bash and fish completions are generated by the binary
  itself (`rust-img-vhd generate man|completions SHARE`, with clap_mangen and
  clap_complete, MIT/Apache-2.0), so they cannot describe a flag it does not
  take.
- `VhdReader::footer_bytes` and `VhdReader::dynamic_header`, for the footer
  fields `Footer` does not decode (geometry, creator, timestamp) and the
  dynamic header of a dynamic or differencing image.

### Removed

- **`vhd_tool` is removed; `img.vhd` replaces it** *(BREAKING for `cargo
  install --bin vhd_tool`)*. `info` is `img.vhd <image> info`; the hex-dump
  `read <file> <offset> <len>` is `img.vhd <image> read --offset N --length N
  | xxd`; `create-fixed`/`create-dynamic` are `img.vhd <image> create <size>
  --type fixed|dynamic`; `write <file> <offset> <input>` is `img.vhd <image>
  write --offset N < input`. It was never in a release tarball or formula.

- Releases carry a build-provenance attestation: the published `.crate` is
  attached to the GitHub release for its tag, checked first against the
  crates.io checksum, and verifiable with `gh attestation verify` (see the
  README, "Verifying a release").
- Releases attach the command-line tool as a tarball per platform
  (`darwin-arm64`, `linux-x86_64`), laid out as an install prefix
  (`bin/rust-img-vhd`, `bin/img.vhd` linked to it, man pages and completions
  under `share/`, `share/rust-img-vhd/CAVEATS`, `LICENSE`) and attested with
  build provenance like the `.crate`. CI builds the tarball and checks its
  layout on every pull request.

## [0.4.0] — 2026-09-27

### Fixed

- **The public docs build, and CI runs rustdoc.** Nothing here built the docs,
  and `cargo build`, `cargo test` and `cargo clippy` all ignore intra-doc
  links, so a link to a private item or to something renamed away was
  invisible to every gate this repository has. Five errors on `main`, in three
  shapes:

  - `[layout_matches_the_published_specification]` in `src/format.rs` names a
    `#[test]` inside `mod tests` — there is nothing for rustdoc to point at, so
    it is named in prose instead. A link that resolves to nothing is worse than
    no link: it promises documentation that is not there.
  - a redundant explicit link target in `src/reader.rs`, where the shortcut
    already resolved.
  - `<file>`, `<offset>` and `<len>` in `src/bin/vhd_tool.rs`'s usage block,
    read as unclosed HTML tags because an indented block is still Markdown.
    Fenced as `text`, which is also what stops the placeholders being swallowed
    on the rendered page.

  The last three were behind the first two: rustdoc stops at the first
  failing pass, so the count grows as the earlier errors are fixed. The
  sibling `rust-img-qcow2` reached eight this way (qcow2#105) before anyone
  looked.

  The gate is in the `fmt` job with `RUSTDOCFLAGS: -D warnings` — rustdoc's
  default is to warn and carry on, which is how a page ships with its links
  dead and no failure anywhere. That job needed `../rust-fs-core` checked out
  for the first time, because `cargo doc` resolves the path dependency even
  though `cargo fmt` does not; its ref moves to v0.2.13 with the others.

- **`tests/qemu_validation.rs` no longer reports a green `0 passed` under the
  cross-validation suite's name.** The file opens with
  `#![cfg(feature = "qemu-validation")]` and `Cargo.toml` had no `[[test]]`
  entry for it, so `cargo test --all-targets` built it with the feature OFF,
  linked an empty binary, ran it, and printed `test result: ok. 0 passed` —
  under the name of the crate's only independent oracle. `0 passed` and
  `12 passed` read the same to anyone scanning, and an executed-test floor
  cannot tell them apart either: it sums the counts and a zero adds nothing.

  `required-features = ["qemu-validation"]` takes the target out of
  `--all-targets`, so the line disappears rather than being falsely green.

- **The cross-validation target is linted.** Because `--all-targets` compiled
  it with the feature off, `cargo clippy --all-targets -- -D warnings` saw an
  empty file: `-D warnings` was enforced on every other target in this crate
  and not on that one. The `qemu-validation` job lints it where it is built,
  which is the only place it is compiled with its bodies present.

- `include/vhd.h` and `vhd_open_rw_on_device`'s docs no longer promise
  `FS_CORE_READ_ONLY`. That function returns a pointer, and
  `fs_core.h`'s only error channel for a constructor is
  `fs_core_last_error_message()` (#69).

### Added

- **`tests/feature_gated_targets.rs`**, so a feature-gated test target added
  later cannot reintroduce this, and an assertion in `tests/ci_profile.rs` that
  the `qemu-validation` job still lints the target — the entry and the clippy
  step are one change, and with the entry alone nothing would look at the file.

- **The footer, dynamic header and BAT parsers are fuzzed, on two tiers.**
  A VHD footer is 512 bytes of almost entirely attacker-controlled
  geometry — cylinders, heads, sectors-per-track, `current_size`,
  `block_size` — multiplied together on the read path, and none of it had
  a fuzz target. `fuzz/` holds `image`, `footer` and `dynamic_header` and
  runs nightly on a bounded budget; `tests/fuzz_decoders.rs` is the gate,
  replaying and mutating the same corpus deterministically on the stable
  toolchain.

  The corpus is three images `qemu-img` wrote — dynamic, fixed, and
  dynamic with `force_size` — and
  `the_corpus_reads_back_what_qemu_img_wrote` requires this crate to
  return the pattern `qemu-img` put there, hole included. It also asserts
  the primary footer was believed rather than the mirror, which is a very
  different bug from a read returning the wrong bytes and would otherwise
  be invisible (#93).

- **`VhdReader::create_dynamic`, and `vhd_tool create-dynamic` and `write`.**
  The only image the crate could make was an empty fixed one, so the
  dynamic write path -- BAT allocation, bitmaps, the moving footer -- had
  been read back by nothing but this crate. `create_dynamic` lays out what
  `qemu-img create -f vpc` does, and the qemu cross-validation now reads a
  dynamic image made and written through `vhd_tool` byte for byte (#46).

### Changed

- **`Error` is `#[non_exhaustive]`.** *(#107 — BREAKING: a caller matching on it
  needs a wildcard arm.)* `Error::ReadOnly` gained a payload in #75 and that is
  already a break; adding the attribute in the same bump means the *next*
  variant is not. It is itself breaking, which is why it cannot wait — doing it
  later as a patch would repeat the problem it removes. The sibling
  `rust-img-vhdx` did the same for the same reason (rust-img-vhdx#63), after
  three variants were added across one minor line and each had to be corrected
  in the changelog afterwards.


- **`tests/changelog.rs`: the changelog's shape, checked rather than
  remembered.** *(#107)* Ported from `rust-img-vhdx`, where it was written for
  rust-img-vhdx#63 — a required public field added to a `pub struct` after a
  release, with the pending release on course to be a patch. Six assertions:
  the manifest version equals the newest released section, a released section
  carrying a breaking note bumped the **minor**, each `## [...]` section uses a
  `### Heading` at most once, every released section has a `[x.y.z]: <url>`
  definition, the marker scan reads a break however it is spelled, and the
  version parser reads a heading or skips it rather than guessing.

  It found four defects here on its first run, all fixed in this change:
  `[Unreleased]` carried `### Added` twice and `### Fixed` twice, `[0.2.0]`
  carried `### Added` twice, and there was no `[0.3.5]` link definition, with
  `[Unreleased]` still comparing `v0.3.4...HEAD`, so that heading rendered as
  literal brackets. Entry count is unchanged at 24 — the sections were merged,
  nothing was dropped.

  This repository's own spelling is what caught a hole in the guard: it read
  `body.contains("BREAKING")`, and `Error::ReadOnly` carries its cause is noted
  here as `(breaking: …)`. The scan is case-insensitive now
  (rust-img-vhdx#128), and without that fix it would have read this changelog
  as carrying no breaking change at all.

- **`fuzz/Cargo.toml` follows this crate's `am-fs-core` pin, and a test says
  so.** *(rust-img-qcow2#118)* The fuzz crate is a separate package with its own
  manifest and lockfile, so nothing about bumping the parent's dependency
  pointed at the child's: this one required `0.2.12` while the crate required
  `0.2.13`, and `fuzz.yml` already checked core out at `v0.2.13`.

  It was green throughout, which is the problem. `version = "0.2.12"` is a caret
  requirement that `0.2.13` satisfies, the `path` source is what cargo actually
  uses, and `cargo fuzz run` is not passed `--locked`, so the stale
  `fuzz/Cargo.lock` was rewritten in place on every run. The day core reaches
  `0.3.0` the parent resolves and the fuzz crate does not — and that surfaces
  in a nightly cron, naming a version requirement rather than the bump behind
  it.

  `the_fuzz_crate_requires_the_same_core_as_this_one` in
  `tests/fuzz_decoders.rs` compares the two manifests' `version` fields. It
  refuses a bare `path` dependency too, since one passes every other check in
  that file while saying nothing about which core it is for. Both failure modes
  were confirmed to fail before the fix went in.

  All four image crates had drifted, in three different ways.

- **`am-fs-core` moves to v0.2.13, and CI checks core out once instead of
  twice.** The pin was held at v0.2.12 — the first release with the
  `BlockDevice::set_len` an allocation calls before it grows the image (#99)
  — while `scripts/tier.sh` needed v0.2.13 for the output-budget wrapper,
  where a failing tier stopped reading its log aloud. Two lower bounds meant
  two checkouts of the same repository at two refs in every workflow. The
  higher pin satisfies both, so there is one again, and `FS_CORE_ROOT` points
  at the sibling the crate compiles against.

- **`Error::ReadOnly` carries its cause** (breaking: match `ReadOnly(_)`).
  One message used to cover three causes: the reader was opened
  read-only, the subtype has no write path (differencing), or the
  caller's backing device is not writable. A C caller of
  `vhd_open_rw_on_device` given a non-writable device was told the
  *image* might be an unimplemented subtype. The message now names the
  device (#69).
- **`create_fixed` rounds the size up to one its CHS geometry describes
  exactly**, as `qemu-img create -f vpc` does. The footer used to carry a
  `current_size` equal to the request next to a geometry the spec ladder
  rounds *down*, so a reader that sizes the disk from CHS (Virtual PC;
  qemu-img for some creator strings) lost up to a track at the tail. Below
  34,816 bytes the geometry had zero cylinders, so such a reader saw an
  empty disk. A 4 MiB request now creates 4,212,736 bytes (121/4/17), and
  anything up to 34,816 bytes creates 34,816 (1/4/17). The same applies to
  `vhd_create_fixed` and `vhd_tool create-fixed`. Check `virtual_size()`
  for the size created (#35, #36).

## [0.3.5] — 2026-09-06

### Fixed

- A new block is initialised in chunks rather than in one buffer. A
  dynamic VHD's block size comes from the footer, so allocating a
  buffer of that size to zero it is the image deciding how much memory
  this crate spends.

## [0.3.4] — 2026-09-04

### Changed

- **The VHD layout is written down once.** Footer and dynamic-header field
  offsets had been open-coded at each use, so a reader had to re-derive the
  layout at every site and a drifted copy would have gone unnoticed. There is
  now a single `format` module holding the offsets, the CHS geometry rules and
  the ones-complement checksum, with compile-time assertions tying the
  addressing ceilings together.

  **The fixtures were deliberately NOT rewritten to use it.** A test that
  builds its image from the same constants the parser reads cannot catch a
  wrong constant. Keeping the fixtures independent costs some duplication and
  buys a second opinion — measured by mutation, not assumed.

- **The sector-bitmap arithmetic has names**, and the question of which bound
  it is checked against is settled rather than restated differently at each
  site.

## [0.3.3] — 2026-08-29

### Fixed

- **The geometry is checked against something other than itself**, and the
  sparse allocator is locked, so two writers extending the same image cannot
  hand out the same block.

### Added

- `chore` tasks own this crate's build, and the code-review report is recorded
  in the repo.
- The github-guard hook set replaces the hand-rolled pre-commit hooks.

## [0.3.2] — 2026-06-21

### Changed

- The publish job clones its path-dependency siblings, pinned to a tag rather
  than tracking a branch, and publishing is gated on the disk-image validator
  cross-check. A release built from a floating dependency is not reproducible.

## [0.3.1] — 2026-06-09

### Changed

- Pinned toolchain moves from 1.94.1 to 1.95.0, in lockstep with the rest of
  the family. A straggler links two copies of `_rust_eh_personality` into any
  consumer that binds both.

## [0.3.0] — 2026-06-01

### Added

- Cross-validation against an external disk-image validator, so the images this
  crate writes are checked by something that did not write them.
- Unit tests for footer, dynamic header and geometry; fixed-VHD corruption and
  round-trip tests.

## [0.2.0] — 2026-05-12

### Added

- Device-backed reader and the dynamic-VHD write path.

- Release-on-tag pipeline using trusted publishing, and CI (test, fmt, clippy).

### Changed

- `am-fs-core` dependency moves to 0.2.

[Unreleased]: https://github.com/antimatter-studios/rust-img-vhd/compare/v0.10.0...HEAD
[0.10.0]: https://github.com/antimatter-studios/rust-img-vhd/compare/v0.9.1...v0.10.0
[0.9.1]: https://github.com/antimatter-studios/rust-img-vhd/compare/v0.9.0...v0.9.1
[0.9.0]: https://github.com/antimatter-studios/rust-img-vhd/compare/v0.8.0...v0.9.0
[0.8.0]: https://github.com/antimatter-studios/rust-img-vhd/compare/v0.7.0...v0.8.0
[0.7.0]: https://github.com/antimatter-studios/rust-img-vhd/compare/v0.6.1...v0.7.0
[0.6.1]: https://github.com/antimatter-studios/rust-img-vhd/compare/v0.6.0...v0.6.1
[0.6.0]: https://github.com/antimatter-studios/rust-img-vhd/compare/v0.5.2...v0.6.0
[0.5.2]: https://github.com/antimatter-studios/rust-img-vhd/compare/v0.5.1...v0.5.2
[0.5.1]: https://github.com/antimatter-studios/rust-img-vhd/compare/v0.5.0...v0.5.1
[0.5.0]: https://github.com/antimatter-studios/rust-img-vhd/compare/v0.4.0...v0.5.0
[0.4.0]: https://github.com/antimatter-studios/rust-img-vhd/compare/v0.3.5...v0.4.0
[0.3.5]: https://github.com/antimatter-studios/rust-img-vhd/compare/v0.3.4...v0.3.5
[0.3.4]: https://github.com/antimatter-studios/rust-img-vhd/compare/v0.3.3...v0.3.4
[0.3.3]: https://github.com/antimatter-studios/rust-img-vhd/compare/v0.3.2...v0.3.3
[0.3.2]: https://github.com/antimatter-studios/rust-img-vhd/compare/v0.3.1...v0.3.2
[0.3.1]: https://github.com/antimatter-studios/rust-img-vhd/compare/v0.3.0...v0.3.1
[0.3.0]: https://github.com/antimatter-studios/rust-img-vhd/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/antimatter-studios/rust-img-vhd/releases/tag/v0.2.0
