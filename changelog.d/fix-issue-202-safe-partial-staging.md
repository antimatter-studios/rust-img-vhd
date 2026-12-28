### Fixed

- `img.vhd read -o` stages through a private temporary file in the output
  directory and atomically replaces the destination, so a pre-existing
  `<output>.partial` symlink is not followed or clobbered.
- `img.vhd read -o` refuses an output path that aliases the source image.
