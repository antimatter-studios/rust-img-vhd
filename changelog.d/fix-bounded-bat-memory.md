### Fixed
- Opening a dynamic or differencing image no longer holds its whole block table in memory, which took twice the table's size: a 2 TiB disk in 128 KiB blocks, with a 64 MiB table, now opens in under 16 MiB instead of 130 to 195 MiB. The table is checked a mebibyte at a time and looked up through a cache of at most 4 MiB, and the same images are refused for the same reasons.
- A block table that changes underneath an open image is now refused: a part of it read again must be the part that was checked when the image was opened.
