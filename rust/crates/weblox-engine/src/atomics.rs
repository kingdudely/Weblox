//! WABT runtime atomic hooks.
//!
//! The C host implemented these in `src/atomics.c` on top of SDL3 atomics.
//! The Rust host starts with the non-blocking contract: report the current
//! value mismatch, otherwise report a timeout instead of parking the thread.
//! This is enough for the instantiate self-test; a real wait/notify port lands
//! with the engine event loop.

use crate::g_mem;
use core::ffi::c_void;

const WAIT_NOT_EQUAL: u32 = 1;
const WAIT_TIMED_OUT: u32 = 2;

unsafe fn read_u32(address: u64) -> u32 {
    let base = g_mem.data;
    let at = address as usize;
    if base.is_null() || at > g_mem.size as usize || at + 4 > g_mem.size as usize {
        return 0;
    }
    core::ptr::read_volatile(base.add(at) as *const u32)
}

unsafe fn read_u64(address: u64) -> u64 {
    let base = g_mem.data;
    let at = address as usize;
    if base.is_null() || at > g_mem.size as usize || at + 8 > g_mem.size as usize {
        return 0;
    }
    core::ptr::read_volatile(base.add(at) as *const u64)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn wasm_rt_atomic_wait32(
    _memory: *mut c_void,
    address: u64,
    expected: u32,
    _timeout_ns: i64,
) -> u32 {
    if read_u32(address) != expected {
        WAIT_NOT_EQUAL
    } else {
        WAIT_TIMED_OUT
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn wasm_rt_atomic_wait64(
    _memory: *mut c_void,
    address: u64,
    expected: u64,
    _timeout_ns: i64,
) -> u32 {
    if read_u64(address) != expected {
        WAIT_NOT_EQUAL
    } else {
        WAIT_TIMED_OUT
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn wasm_rt_atomic_notify(
    _memory: *mut c_void,
    _address: u64,
    _count: u32,
) -> u32 {
    0
}
