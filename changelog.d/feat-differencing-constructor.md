### Added

- **A differencing image is created by the library and the CLI.** `VhdReader::create_differencing` writes a valid child with its parent's unique id and file name and returns a writable reader, and `img.vhd create --type differencing --parent` creates one and reports it.
