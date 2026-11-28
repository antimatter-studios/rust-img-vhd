### Added

- `img_vhd::salvage::VhdSalvage` reads a damaged VHD through rust-fs-core's salvage verbs: it uses either footer copy, the dynamic header on its own and every readable BAT entry, and reports the damage it finds.
- `VhdSalvage::virtual_disk` rebuilds the virtual disk as a read-only block source. Ranges whose contents cannot be known are listed and fail to read, so they are never mistaken for zeros.

### Changed

- The crate requires rust-fs-core 0.5.1.
