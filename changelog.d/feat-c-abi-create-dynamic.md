### Added

- **The C ABI creates dynamic VHD images (`vhd_create_dynamic`)** (#188). It takes the path, virtual size in bytes and block size, validates and rounds them as `VhdReader::create_dynamic` does, returns an `FsCoreDevice` handle and reports a refusal through `fs_core_last_error_message()` without creating or truncating the file.
