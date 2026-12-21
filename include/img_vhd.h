/*
 * rust-img-vhd C ABI — opens a VHD (Microsoft Virtual Hard Disk) and
 * returns a generic FsCoreDevice handle. Once opened, all further
 * interaction goes through fs_core.h's device API.
 *
 * Link with libimg_vhd.a and include this header alongside fs_core.h.
 *
 * `chore staticlib` builds that library and copies both headers beside
 * it; `chore artifact` prints the absolute path of the directory
 * holding them. That contract lives in chores.yml, which is not
 * anywhere a C consumer would look, so it is repeated here.
 *
 * MIT license. (c) 2026 Antimatter Studios.
 */

#ifndef AM_IMG_VHD_H
#define AM_IMG_VHD_H

#include "fs_core.h"

#ifdef __cplusplus
extern "C" {
#endif

/*
 * Open `path` (NUL-terminated UTF-8) as a VHD image, read-only. Returns
 * a generic device handle; free via `fs_core_device_close`.
 *
 * On failure returns NULL and `fs_core_last_error_message()` has detail.
 *
 * Currently supported variants:
 *   - Fixed VHD (footer at end of file, plain pass-through)
 *   - Dynamic VHD (BAT + sparse blocks + per-sector bitmap)
 *   - Differencing VHD (parent-VHD chain, fall-through reads)
 */
FsCoreDevice *vhd_open(const char *path);

/*
 * Open `path` read-write as a VHD image. Fixed, dynamic and differencing
 * VHDs accept writes; on a differencing handle `fs_core_device_write_at`
 * marks only the written sectors in the child's bitmap, and every other
 * sector still reads through to its parent.
 *
 * On failure returns NULL.
 */
FsCoreDevice *vhd_open_rw(const char *path);

/*
 * Create a fresh fixed-VHD at `path` of at least `virtual_size_bytes`
 * bytes and return a RW device handle. `virtual_size_bytes` must be a
 * positive multiple of 512. The size is rounded up to the nearest one
 * the footer's CHS geometry describes exactly, as qemu-img does, so the
 * disk may be slightly larger than requested; fs_core_device_size_bytes on the handle gives
 * the size created.
 *
 * On failure returns NULL.
 */
FsCoreDevice *vhd_create_fixed(const char *path, uint64_t virtual_size_bytes);

/*
 * Create a fresh dynamic-VHD at `path` of at least `virtual_size_bytes`
 * bytes with `block_size`-byte blocks, and return a RW device handle.
 *
 * `virtual_size_bytes` must be a positive multiple of 512 and is rounded
 * up to the size the footer's CHS geometry describes exactly, as qemu-img
 * does. `block_size` must be a power of two of at least 512 bytes, and
 * the block table it needs must not exceed the format's 64 MiB bound.
 * `fs_core_device_size_bytes` on the handle gives the size created.
 *
 * On failure returns NULL and `fs_core_last_error_message()` has detail;
 * a refused create does not create or truncate the file.
 */
FsCoreDevice *vhd_create_dynamic(const char *path, uint64_t virtual_size_bytes, uint32_t block_size);

/*
 * Stack a VHD reader on top of an existing FsCoreDevice handle (for
 * example, a callback-backed device wrapping an FSKit
 * FSBlockDeviceResource, or a slice reader). On success the returned
 * handle owns the input device; the caller must NOT call
 * fs_core_device_close on `inner` afterwards. On failure the input is
 * freed automatically and the function returns NULL.
 *
 * Differencing images are rejected here because parent resolution
 * needs a real path.
 */
FsCoreDevice *vhd_open_on_device(FsCoreDevice *inner);

/*
 * Read-write variant of vhd_open_on_device. The input device must
 * report writable; otherwise this returns NULL, the input is freed, and
 * `fs_core_last_error_message()` says the backing device is not
 * writable. Like every constructor here it returns a pointer, so no
 * FS_CORE_* code is available for this failure.
 */
FsCoreDevice *vhd_open_rw_on_device(FsCoreDevice *inner);

#ifdef __cplusplus
} /* extern "C" */
#endif

#endif /* AM_IMG_VHD_H */
