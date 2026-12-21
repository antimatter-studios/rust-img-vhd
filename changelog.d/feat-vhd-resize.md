### Added

- **`VhdReader::resize` grows a fixed or dynamic VHD** (#186). `current_size` and the footer's CHS geometry move to the new virtual size with valid checksums on the trailing footer and the offset-0 mirror, while `original_size`, `unique_id`, timestamp and every existing guest byte are preserved; a dynamic image keeps its BAT entries, allocated blocks and bitmaps. Shrinking and differencing images are refused before anything is written.
- **`img.vhd IMAGE resize SIZE` grows an image** (#186). It reports the new `virtual_size`, rounds up to a whole CHS geometry as `create` does, and refuses zero, non-sector and shrinking sizes, leaving the image untouched.
