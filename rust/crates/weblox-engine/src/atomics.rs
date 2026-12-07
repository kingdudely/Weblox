//! Shared-memory atomics (port of `src/atomics.c`, blocking path).
//!
//! Worker threads block on a condition variable: nobody else can run on their
//! stack, so `Atomics.wait` is an ordinary blocking wait there.  The main
//! thread cannot block forever either — a callback it needs may own a lock —
//! so a blocking wait services the deferred queue every few milliseconds,
//! exactly like the C host.
//!
//! The JSPI path (parking the calling fibre and resuming it from the host
//! pump) is *not* ported here yet: `_asyncjs__rbxFutexWaitMainJspi` is still a
//! returning-zero stub, and `weblox_atomic_pump` has no parked waiters to
//! drive.  The blocking registry below is what the mailbox needs first.

use crate::fibers;
use crate::g_mem;
use crate::sys;
use core::ffi::c_void;
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

const WAIT_NOT_EQUAL: u32 = 1;
const WAIT_TIMED_OUT: u32 = 2;

/// One thread blocked in `Atomics.wait`.  The structure lives on that thread's
/// stack while the global registry holds a raw pointer to it.
struct Waiting {
    address: u32,
    expected: u64,
    width: u32,
    signaled: bool,
}

#[derive(Default)]
struct State {
    waiters: Vec<*mut Waiting>,
}

// Every access to a `*mut Waiting` happens under `STATE`, and the waiter's
// stack outlives its registration.
unsafe impl Send for State {}

static STATE: Mutex<State> = Mutex::new(State {
    waiters: Vec::new(),
});
static COND: Condvar = Condvar::new();

fn log(args: core::fmt::Arguments<'_>) {
    use std::io::Write;
    let _ = std::io::stderr().write_fmt(args);
}

macro_rules! atomlog {
    ($($arg:tt)*) => { log(format_args!($($arg)*)) };
}

fn verbose() -> bool {
    static CACHED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *CACHED.get_or_init(|| {
        std::env::var_os("WC_ATOM_LOG").is_some() || std::env::var_os("WC_TLS_LOG").is_some()
    })
}

unsafe fn bounds(address: u32, width: u32) -> Option<*mut u8> {
    let data = g_mem.data as *mut u8;
    let size = g_mem.size as usize;
    let at = address as usize;
    let n = width as usize;
    if data.is_null() || at > size || n > size - at {
        return None;
    }
    Some(data.add(at))
}

/// An unaligned atomic is a trap, exactly as V8 reports it: Chrome rejects
/// `i64.atomic.load` with align=3, so the engine never performs one there.
unsafe fn check_range(address: u32, width: u32) -> *mut u8 {
    let Some(bytes) = bounds(address, width) else {
        sys::wasm_rt_trap(sys::wasm_rt_trap_t_WASM_RT_TRAP_OOB);
    };
    if address % width != 0 {
        atomlog!(
            "[atom] unaligned addr={} width={} main={}\n",
            address,
            width,
            fibers::on_main_thread() as u32
        );
        sys::wasm_rt_trap(sys::wasm_rt_trap_t_WASM_RT_TRAP_UNALIGNED);
    }
    bytes
}

unsafe fn load_word(address: u32, width: u32) -> u64 {
    let bytes = bounds(address, width).expect("checked caller");
    if width == 4 {
        core::ptr::read_volatile(bytes as *const u32) as u64
    } else {
        core::ptr::read_volatile(bytes as *const u64)
    }
}

fn service_callbacks() {
    unsafe {
        if fibers::on_main_thread() {
            let inst = fibers::instance();
            for _ in 0..64 {
                if !crate::deferred::service(inst) {
                    break;
                }
            }
        } else {
            crate::deferred::worker_service(fibers::instance());
        }
    }
}

/// Block until the guest word differs from `expected`, a notify arrives, or
/// the deadline passes.  Returns the JS codes: 0 woken, 1 not-equal, 2 timed
/// out.
unsafe fn wait_for_value(
    address: u32,
    expected: u64,
    timeout: Option<Duration>,
    width: u32,
) -> u32 {
    check_range(address, width);
    if verbose() {
        atomlog!(
            "[futex] wait addr={} want={} timeout={:?} main={}\n",
            address,
            expected,
            timeout,
            fibers::on_main_thread() as u32
        );
    }

    if load_word(address, width) != expected {
        return WAIT_NOT_EQUAL;
    }
    if timeout == Some(Duration::ZERO) {
        return WAIT_TIMED_OUT;
    }

    let mut waiter = Waiting {
        address,
        expected,
        width,
        signaled: false,
    };
    let self_ptr: *mut Waiting = &mut waiter;
    let deadline = timeout.map(|d| Instant::now() + d);

    let mut state = STATE.lock().unwrap();
    state.waiters.push(self_ptr);
    let mut timed_out = false;
    loop {
        if waiter.signaled {
            break;
        }
        if load_word(address, width) != expected {
            break;
        }
        match deadline {
            None => {
                // Service every 4 ms, like the C host's main-thread wait.
                let (next, _) = COND.wait_timeout(state, Duration::from_millis(4)).unwrap();
                state = next;
                drop(state);
                service_callbacks();
                state = STATE.lock().unwrap();
            }
            Some(deadline) => {
                let now = Instant::now();
                if now >= deadline {
                    timed_out = true;
                    break;
                }
                let (next, result) = COND.wait_timeout(state, deadline - now).unwrap();
                state = next;
                if !result.timed_out() {
                    continue;
                }
                drop(state);
                service_callbacks();
                state = STATE.lock().unwrap();
            }
        }
    }
    state.waiters.retain(|entry| *entry != self_ptr);
    drop(state);

    if timed_out {
        WAIT_TIMED_OUT
    } else {
        0
    }
}

fn wake_matching(address: u32, count: u32) -> u32 {
    let state = STATE.lock().unwrap();
    let mut woken = 0;
    for entry in state.waiters.iter() {
        if woken >= count {
            break;
        }
        let waiter = unsafe { &mut **entry };
        if !waiter.signaled && waiter.address == address {
            waiter.signaled = true;
            woken += 1;
        }
    }
    if woken != 0 {
        COND.notify_all();
    }
    woken
}

/// Wake any blocking waiter on `address` without a guest notify.  The mailbox
/// import needs this: a worker blocked in `memory.atomic.wait` on its mailbox
/// word never runs the guest's `check_mailbox`.
pub fn wake_addr(address: u32) {
    let woken = wake_matching(address, u32::MAX);
    if woken != 0 && verbose() {
        atomlog!("[atom] wake_addr addr={} woke={}\n", address, woken);
    }
}

// ---------------------------------------------------------------------------
// wasm2c runtime hooks
// ---------------------------------------------------------------------------

#[unsafe(no_mangle)]
pub unsafe extern "C" fn wasm_rt_atomic_wait32(
    _memory: *mut c_void,
    address: u64,
    expected: u32,
    timeout_ns: i64,
) -> u32 {
    let timeout = if timeout_ns < 0 {
        None
    } else {
        Some(Duration::from_nanos(timeout_ns as u64))
    };
    wait_for_value(address as u32, expected as u64, timeout, 4)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn wasm_rt_atomic_wait64(
    _memory: *mut c_void,
    address: u64,
    expected: u64,
    timeout_ns: i64,
) -> u32 {
    let timeout = if timeout_ns < 0 {
        None
    } else {
        Some(Duration::from_nanos(timeout_ns as u64))
    };
    wait_for_value(address as u32, expected, timeout, 8)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn wasm_rt_atomic_notify(
    _memory: *mut c_void,
    address: u64,
    count: u32,
) -> u32 {
    check_range(address as u32, 4);
    let woken = wake_matching(address as u32, count);
    if woken != 0 && verbose() {
        atomlog!("[atom] notify addr={} woke={}\n", address, woken);
    }
    woken
}
