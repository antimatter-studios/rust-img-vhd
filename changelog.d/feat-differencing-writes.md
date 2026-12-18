### Added

- Writing to differencing VHD images marks only the written sectors in each block bitmap, so every other sector still reads through to the parent.
