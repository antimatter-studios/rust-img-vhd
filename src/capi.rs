//! C ABI for the VHD reader. Returns a generic [`FsCoreDevice`] handle
//! so consumers route through the same opaque-handle convention every
//! sister crate uses.

#![allow(clippy::missing_safety_doc)]

use crate::VhdReader;
use fs_core::ffi::{set_last_error, FsCoreDevice};
use std::ffi::CStr;
use std::os::raw::c_char;
use std::panic::AssertUnwindSafe;
use std::path::Path;
use std::ptr;
use std::sync::Arc;

/// Open `path` (NUL-terminated UTF-8) as a VHD image and return a
/// generic device handle. On failure returns NULL; consult
/// `fs_core_last_error_message()` for detail.
///
/// Read-only — `fs_core_device_write_at` returns FS_CORE_READ_ONLY.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vhd_open(path: *const c_char) -> *mut FsCoreDevice {
    open_path(path, false, "vhd_open")
}

/// Open `path` (NUL-terminated UTF-8) read-write as a VHD image. Fixed,
/// dynamic and differencing VHDs accept writes; on a differencing handle
/// `fs_core_device_write_at` marks only the written sectors in the
/// child's bitmap, and every other sector still reads through to its
/// parent.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vhd_open_rw(path: *const c_char) -> *mut FsCoreDevice {
    open_path(path, true, "vhd_open_rw")
}

/// Create a fresh fixed-VHD at `path` of at least `virtual_size_bytes`
/// bytes and return a RW device handle. `virtual_size_bytes` must be a
/// positive multiple of 512. The size is rounded up to the nearest one
/// the footer's CHS geometry describes exactly, as qemu-img does, so the
/// created disk can be slightly larger than requested; the handle's
/// `fs_core_device_size_bytes` is the size created.
///
/// On failure returns NULL; consult `fs_core_last_error_message()`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vhd_create_fixed(
    path: *const c_char,
    virtual_size_bytes: u64,
) -> *mut FsCoreDevice {
    if path.is_null() {
        set_last_error("path is null");
        return ptr::null_mut();
    }
    let res = std::panic::catch_unwind(AssertUnwindSafe(|| {
        let cstr = unsafe { CStr::from_ptr(path) };
        let s = match cstr.to_str() {
            Ok(s) => s,
            Err(_) => {
                set_last_error("path is not valid UTF-8");
                return ptr::null_mut();
            }
        };
        match VhdReader::create_fixed(Path::new(s), virtual_size_bytes) {
            Ok(r) => FsCoreDevice::into_handle(Arc::new(r)),
            Err(e) => {
                set_last_error(e.to_string());
                ptr::null_mut()
            }
        }
    }));
    match res {
        Ok(p) => p,
        Err(panic) => {
            set_last_error(format!(
                "panic in vhd_create_fixed: {}",
                fs_core::ffi::panic_message(&panic)
            ));
            ptr::null_mut()
        }
    }
}

/// Create a fresh dynamic-VHD at `path` of at least
/// `virtual_size_bytes` bytes with `block_size`-byte blocks and return a
/// RW device handle. `virtual_size_bytes` must be a positive multiple of
/// 512 and is rounded up to the size the footer's CHS geometry describes
/// exactly, as qemu-img does. `block_size` must be a power of two of at
/// least 512 bytes, and the block table it needs must not exceed the
/// format's 64 MiB bound. The handle's `fs_core_device_size_bytes` is
/// the size created.
///
/// On failure returns NULL without creating or truncating the file;
/// consult `fs_core_last_error_message()`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vhd_create_dynamic(
    path: *const c_char,
    virtual_size_bytes: u64,
    block_size: u32,
) -> *mut FsCoreDevice {
    if path.is_null() {
        set_last_error("path is null");
        return ptr::null_mut();
    }
    let res = std::panic::catch_unwind(AssertUnwindSafe(|| {
        let cstr = unsafe { CStr::from_ptr(path) };
        let s = match cstr.to_str() {
            Ok(s) => s,
            Err(_) => {
                set_last_error("path is not valid UTF-8");
                return ptr::null_mut();
            }
        };
        match VhdReader::create_dynamic(Path::new(s), virtual_size_bytes, block_size) {
            Ok(r) => FsCoreDevice::into_handle(Arc::new(r)),
            Err(e) => {
                set_last_error(e.to_string());
                ptr::null_mut()
            }
        }
    }));
    match res {
        Ok(p) => p,
        Err(panic) => {
            set_last_error(format!(
                "panic in vhd_create_dynamic: {}",
                fs_core::ffi::panic_message(&panic)
            ));
            ptr::null_mut()
        }
    }
}

/// Open a VHD image whose backing storage is an existing
/// [`FsCoreDevice`] handle. Use this when the caller already holds the
/// device (e.g. an FSKit `FSBlockDeviceResource` lifted into an
/// `FsCoreDevice` via `fs_core_device_from_callbacks`) and wants the
/// VHD layer to sit on top of it.
///
/// Takes ownership of the input `inner` handle on success — the caller
/// must NOT call `fs_core_device_close` on it afterwards. On failure
/// the input is freed automatically and the function returns NULL.
///
/// Differencing-parent resolution is unavailable through this entry
/// point because there is no path to anchor a relative parent against;
/// a differencing image is rejected with `FS_CORE_CUSTOM`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vhd_open_on_device(inner: *mut FsCoreDevice) -> *mut FsCoreDevice {
    unsafe { open_on_device(inner, false, "vhd_open_on_device") }
}

/// Read-write variant of [`vhd_open_on_device`]. The input device must
/// report `is_writable()`; otherwise the open returns NULL, the input is
/// freed, and `fs_core_last_error_message()` says the backing device is
/// not writable. A pointer-returning constructor has no channel for an
/// `FS_CORE_*` code, so none is promised here.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn vhd_open_rw_on_device(inner: *mut FsCoreDevice) -> *mut FsCoreDevice {
    unsafe { open_on_device(inner, true, "vhd_open_rw_on_device") }
}

/// `entry` is the C name the caller actually used. Both
/// `vhd_open_on_device` and `vhd_open_rw_on_device` land here, and the
/// panic message used to name the read-only one whichever was called —
/// so a crash report pointed at a function the program may never have
/// invoked.
unsafe fn open_on_device(
    inner: *mut FsCoreDevice,
    writable: bool,
    entry: &str,
) -> *mut FsCoreDevice {
    if inner.is_null() {
        set_last_error("inner device handle is null");
        return ptr::null_mut();
    }
    let res = std::panic::catch_unwind(AssertUnwindSafe(|| {
        // Reclaim ownership of the boxed handle; clone the inner device
        // Arc so we can stack it under the VHD reader. The original
        // handle box is dropped at the end of this scope (releasing the
        // FsCoreDevice wrapper), but the underlying Arc<dyn BlockDevice>
        // lives on inside the new VhdReader.
        let boxed = unsafe { Box::from_raw(inner) };
        let dev_arc = boxed.inner().clone();
        drop(boxed);

        let reader = if writable {
            VhdReader::open_rw_on_device(dev_arc)
        } else {
            VhdReader::open_on_device(dev_arc)
        };
        match reader {
            Ok(r) => FsCoreDevice::into_handle(Arc::new(r)),
            Err(e) => {
                set_last_error(e.to_string());
                ptr::null_mut()
            }
        }
    }));
    match res {
        Ok(p) => p,
        Err(panic) => {
            set_last_error(format!(
                "panic in {entry}: {}",
                fs_core::ffi::panic_message(&panic)
            ));
            ptr::null_mut()
        }
    }
}

/// `entry` is the C name the caller actually used — see
/// [`open_on_device`] for why it is threaded through.
fn open_path(path: *const c_char, writable: bool, entry: &str) -> *mut FsCoreDevice {
    if path.is_null() {
        set_last_error("path is null");
        return ptr::null_mut();
    }
    let res = std::panic::catch_unwind(AssertUnwindSafe(|| {
        let cstr = unsafe { CStr::from_ptr(path) };
        let s = match cstr.to_str() {
            Ok(s) => s,
            Err(_) => {
                set_last_error("path is not valid UTF-8");
                return ptr::null_mut();
            }
        };
        let reader = if writable {
            VhdReader::open_rw(s)
        } else {
            VhdReader::open(s)
        };
        match reader {
            Ok(r) => FsCoreDevice::into_handle(Arc::new(r)),
            Err(e) => {
                set_last_error(e.to_string());
                ptr::null_mut()
            }
        }
    }));
    match res {
        Ok(p) => p,
        Err(panic) => {
            set_last_error(format!(
                "panic in {entry}: {}",
                fs_core::ffi::panic_message(&panic)
            ));
            ptr::null_mut()
        }
    }
}

#[cfg(test)]
mod tests {
    /// A PANIC SAYS WHAT IT SAID.
    ///
    /// These guards used to report `"panic in <function>"` — the name of
    /// the function that was running, which the caller already knew, in
    /// place of the message, which is the only part it did not. A C
    /// caller reading `vhd_last_error` got a sentence with no
    /// information in it.
    #[test]
    fn a_panic_reaches_the_caller_with_its_message() {
        let caught =
            std::panic::catch_unwind(|| panic!("the bytes ran out")).expect_err("it panicked");
        let reported = format!(
            "panic in vhd_open: {}",
            fs_core::ffi::panic_message(&caught)
        );
        assert!(
            reported.contains("the bytes ran out"),
            "the panic's own words have to survive the boundary: {reported}"
        );
    }
}
