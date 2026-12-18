### Changed

- **The C ABI symbol check is rust-fs-core's, run in place** (#651). `chore staticlib` and CI call `../rust-fs-core/scripts/check-c-abi-symbols.sh`, so this repository keeps no copy of the script or its guard.
