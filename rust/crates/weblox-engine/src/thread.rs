//! Emscripten thread bring-up (the main-thread half of `src/thread.c`).
//!
//! The browser calls `_emscripten_init_main_thread_js` before the static
//! constructors.  TLS-backed globals are invalid until `_emscripten_thread_init`
//! and `_emscripten_tls_init` have run on the live instance, so they run here
//! rather than in the import (which can fire during instantiate, when the
//! instance is not published yet).
//!
//! Worker creation (`_pthread_create_js`) is still the generated stub; it is
//! the next module in docs/RUST-REWRITE.md's order and needs the worker pump.

use core::ffi::c_void;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use crate::{deferred, fibers, mailbox, sys};

/// pthread struct field offsets.  These are offsets inside the guest TCB, not
/// absolute guest addresses; every read goes through `guest_bytes`.
const TCB_STARTED: u32 = 112;
/// `sn(ptr, ..., stack_size, ...)` in WebClient.js's `cmd:2`.
const MAIN_STACK_SIZE: u32 = 262_144;

static PENDING_MAIN_PTR: AtomicU32 = AtomicU32::new(0);
static PENDING_MAIN_INIT: AtomicBool = AtomicBool::new(false);

fn log(args: core::fmt::Arguments<'_>) {
    use std::io::Write;
    let _ = std::io::stderr().write_fmt(args);
}

macro_rules! thlog {
    ($($arg:tt)*) => { log(format_args!($($arg)*)) };
}

unsafe fn write_guest_u32(address: u32, value: u32) -> bool {
    let Some(bytes) = fibers::guest_bytes(address, 4) else {
        return false;
    };
    core::ptr::write_unaligned(bytes as *mut u32, value);
    true
}

unsafe extern "C" fn thread_init_fn(inst: *mut sys::w2c_WebClient) {
    sys::w2c_WebClient_0x5Femscripten_thread_init(
        inst,
        PENDING_MAIN_PTR.load(Ordering::Acquire),
        1,
        1,
        1,
        MAIN_STACK_SIZE,
        0,
    );
}

unsafe extern "C" fn tls_init_fn(inst: *mut sys::w2c_WebClient) {
    sys::w2c_WebClient_0x5Femscripten_tls_init(inst);
}

pub unsafe fn maybe_init_main(inst: *mut sys::w2c_WebClient) {
    if !PENDING_MAIN_INIT.swap(false, Ordering::AcqRel) || inst.is_null() {
        return;
    }
    fibers::guarded_call(inst, thread_init_fn);
    fibers::guarded_call(inst, tls_init_fn);
    thlog!("[thread] main init deferred to instance={inst:p}\n");
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env_0x5Femscripten_init_main_thread_js(
    _env: *mut c_void,
    ptr: u32,
) {
    mailbox::set_main(ptr);
    // The Rust oracle sets the pthread "ready" flag so the guest's mailbox
    // poll loop can start draining posted messages.
    write_guest_u32(ptr + TCB_STARTED, 1);

    let inst = crate::weblox_instance;
    if inst.is_null() {
        // Instantiate-time path: remember the pointer, finish in `pump`.
        PENDING_MAIN_PTR.store(ptr, Ordering::Release);
        PENDING_MAIN_INIT.store(true, Ordering::Release);
        return;
    }

    deferred::fill_funcrefs(inst);
    PENDING_MAIN_PTR.store(ptr, Ordering::Release);
    fibers::guarded_call(inst, thread_init_fn);
    fibers::guarded_call(inst, tls_init_fn);
    thlog!("[thread] main init inline ptr={ptr} inst={inst:p}\n");
}
