### Changed

- **Breaking:** Upgraded to rust-fs-core 0.7.1. Rust callers that pass block devices or use the salvage traits must use rust-fs-core 0.7. The VHD C API continues to use the core device handles.
