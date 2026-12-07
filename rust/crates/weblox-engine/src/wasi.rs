//! WASI `snapshot_preview1` imports.
//!
//! The engine references six of them.  The C host implemented them in
//! `src/imports.c`; this is the Rust replacement.  Only the self-test path is
//! exercised today, so the calls are deliberately small and synchronous.

use crate::g_mem;
use core::ffi::c_void;

const WASI_ESUCCESS: u32 = 0;
const WASI_EIO: u32 = 29;

unsafe fn guest_write(ptr: u32, bytes: &[u8]) -> bool {
    let base = g_mem.data;
    let size = g_mem.size as usize;
    let at = ptr as usize;
    if base.is_null() || at > size || bytes.len() > size - at {
        return false;
    }
    core::ptr::copy_nonoverlapping(bytes.as_ptr(), base.add(at), bytes.len());
    true
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_wasi__snapshot__preview1_clock_time_get(
    _wasi: *mut c_void,
    _clock_id: u32,
    _precision: u64,
    out_ptr: u32,
) -> u32 {
    let ns = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
    if guest_write(out_ptr, &ns.to_le_bytes()) {
        WASI_ESUCCESS
    } else {
        WASI_EIO
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_wasi__snapshot__preview1_environ_sizes_get(
    _wasi: *mut c_void,
    count_ptr: u32,
    size_ptr: u32,
) -> u32 {
    let zero = 0u32.to_le_bytes();
    if guest_write(count_ptr, &zero) && guest_write(size_ptr, &zero) {
        WASI_ESUCCESS
    } else {
        WASI_EIO
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_wasi__snapshot__preview1_environ_get(
    _wasi: *mut c_void,
    _environ: u32,
    _environ_buf: u32,
) -> u32 {
    WASI_ESUCCESS
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_wasi__snapshot__preview1_fd_pread(
    _wasi: *mut c_void,
    _fd: u32,
    _iovs: u32,
    _iovs_len: u32,
    _offset: u64,
    nread_ptr: u32,
) -> u32 {
    if guest_write(nread_ptr, &0u32.to_le_bytes()) {
        WASI_ESUCCESS
    } else {
        WASI_EIO
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_wasi__snapshot__preview1_proc_exit(_wasi: *mut c_void, code: u32) {
    std::process::exit(code as i32);
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_wasi__snapshot__preview1_random_get(
    _wasi: *mut c_void,
    buf_ptr: u32,
    buf_len: u32,
) -> u32 {
    let len = buf_len as usize;
    let base = g_mem.data;
    let size = g_mem.size as usize;
    let at = buf_ptr as usize;
    if base.is_null() || at > size || len > size - at {
        return WASI_EIO;
    }
    let slice = core::slice::from_raw_parts_mut(base.add(at), len);
    match getrandom::fill(slice) {
        Ok(()) => WASI_ESUCCESS,
        Err(_) => WASI_EIO,
    }
}
