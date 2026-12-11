//! Real host implementations for the wasm2llvm driver, adapted
//! from the Rust host (rust/crates/weblox-engine) to this
//! engine's pure-signature ABI: no instance/env pointer argument
//! (memory is the `weblox_memory_base`/`weblox_memory_len`
//! globals), and deferred-callback execution calls guest
//! functions through the exported descriptor table instead of
//! a wasm2c instance. Semantics otherwise copy the Rust host
//! (which ports src/*.c); deviations are noted per function.
//!
//! Pinned-module specific (regen constants on pin change):
//! memory32 initial 4096 pages / max 65536, table size 162735.

#![allow(non_snake_case, dead_code)]

use core::ffi::c_void;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::collections::VecDeque;
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

extern "C" {
    pub static mut weblox_memory_base: *mut u8;
    pub static mut weblox_memory_len: u64;
    // Defined by the engine object (export alias of weblox_table0).
    static mut weblox_table0: [*mut Desc; TABLE_SIZE];
    // Guest exports the host calls back into (the wasm2c host's
    // `w2c_WebClient_*` calls, pure-signature here).
    fn _emscripten_thread_init(main_ptr: u32, a: u32, b: u32, c: u32, stack_size: u32, d: u32);
    fn _emscripten_tls_init() -> i32;
    fn _emscripten_check_mailbox();
    fn _embind_initialize_bindings();
}

pub const TABLE_SIZE: usize = 162735;
pub const PAGE_SIZE: u64 = 65536;

#[repr(C)]
struct Desc {
    fn_ptr: *const c_void,
    type_id: i32,
}

pub fn mem_base() -> *mut u8 {
    unsafe { weblox_memory_base }
}
pub fn mem_len() -> u64 {
    unsafe { weblox_memory_len }
}

/// Bounds-checked guest pointer for `len` bytes at `addr`.
unsafe fn guest_ptr(addr: u32, len: usize) -> Option<*mut u8> {
    let base = mem_base();
    let size = mem_len() as usize;
    let at = addr as usize;
    if base.is_null() || at > size || len > size - at {
        return None;
    }
    Some(unsafe { base.add(at) })
}

unsafe fn guest_write(addr: u32, bytes: &[u8]) -> bool {
    match unsafe { guest_ptr(addr, bytes.len()) } {
        Some(p) => {
            unsafe { core::ptr::copy_nonoverlapping(bytes.as_ptr(), p, bytes.len()) };
            true
        }
        None => false,
    }
}

unsafe fn write_guest_u32(address: u32, value: u32) -> bool {
    guest_write(address, &value.to_le_bytes())
}

/// Crate-visible guest pointer (fibers.rs stack save/restore,
/// worker init reads).
pub(crate) unsafe fn guest_ptr_pub(addr: u32, len: usize) -> Option<*mut u8> {
    unsafe { guest_ptr(addr, len) }
}

pub(crate) unsafe fn guest_write_pub(addr: u32, bytes: &[u8]) -> bool {
    unsafe { guest_write(addr, bytes) }
}

/// Descriptor fn pointer for a table index (worker start
/// routines run through the descriptor table, pure ABI:
/// `fn(arg)`), or None for null/out-of-range slots.
pub fn table_desc_fn(idx: u32) -> Option<*const c_void> {
    if idx as usize >= TABLE_SIZE {
        return None;
    }
    let desc = unsafe { weblox_table0[idx as usize] };
    if desc.is_null() {
        return None;
    }
    let f = unsafe { (*desc).fn_ptr };
    if f.is_null() {
        None
    } else {
        Some(f)
    }
}

pub(crate) fn dlog(args: core::fmt::Arguments<'_>) {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if *ON.get_or_init(|| std::env::var_os("DRIVER_LOG").is_some()) {
        use std::io::Write;
        let _ = std::io::stderr().write_fmt(args);
    }
}

// ---------------------------------------------------------------------------
// Memory size/grow. The C host allocates the guest memory with
// initial_pages == max_pages == 65536 (src/main.c allocate_memory):
// the logical size is the full 4 GiB from the start, memory.grow
// always fails, and the guest allocator (dlmalloc/mimalloc sbrk)
// therefore never chases a growing memory.size(). Measured
// 2026-12-11: with a growing logical size (256 MiB initial) the
// guest allocator expanded the heap in ~14 MiB resize_heap steps
// to 584 MiB during ctors alone, heap object addresses diverged
// from the C host, and initialize() futex-waited on a garbage word
// instead of spawning pthread #1. The driver now mirrors the C
// host exactly: constant 4 GiB logical length (the whole
// reservation is mprotect'd RW, faulted in on touch), grow fails.
// ---------------------------------------------------------------------------

#[unsafe(no_mangle)]
pub unsafe extern "C" fn weblox_memory_grow(delta: i32) -> i32 {
    dlog(format_args!("[grow] delta_pages={delta}\n"));
    // memory.grow(0) reports the current size; any positive grow
    // would exceed the 65536-page maximum and fails, exactly as
    // wasm-rt reports for a memory allocated at its maximum.
    if delta == 0 {
        (mem_len() / PAGE_SIZE) as i32
    } else {
        -1
    }
}

// ---------------------------------------------------------------------------
// WASI snapshot_preview1 (adapted from weblox-engine/src/wasi.rs)
// ---------------------------------------------------------------------------

const WASI_ESUCCESS: u32 = 0;
const WASI_EIO: u32 = 29;

#[unsafe(no_mangle)]
pub unsafe extern "C" fn wasi_snapshot_preview1_clock_time_get(
    clock_id: u32,
    _precision: u64,
    out_ptr: u32,
) -> u32 {
    // Verbatim C-host semantics (src/imports.c): id 0 is wall-clock
    // epoch ns; ids 1..3 are performance.now() epoch-ms converted
    // back to ns (WebClient.js), NOT a monotonic-since-boot epoch.
    // Returning epoch ns for ids 1..3 made the guest add its own
    // timeOrigin again and log year-9999 dates (measured
    // 2026-12-11). Other ids read as 0.
    let ns = if clock_id == 0 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0)
    } else if (1..=3).contains(&clock_id) {
        let ms = w2c_env_emscripten_get_now();
        if ms > 0.0 { (ms * 1_000_000.0) as u64 } else { 0 }
    } else {
        0
    };
    if unsafe { guest_write(out_ptr, &ns.to_le_bytes()) } {
        WASI_ESUCCESS
    } else {
        WASI_EIO
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn wasi_snapshot_preview1_environ_sizes_get(
    count_ptr: u32,
    size_ptr: u32,
) -> u32 {
    let zero = 0u32.to_le_bytes();
    if unsafe { guest_write(count_ptr, &zero) && guest_write(size_ptr, &zero) } {
        WASI_ESUCCESS
    } else {
        WASI_EIO
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn wasi_snapshot_preview1_environ_get(
    _environ: u32,
    _environ_buf: u32,
) -> u32 {
    WASI_ESUCCESS
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn wasi_snapshot_preview1_fd_pread(
    _fd: u32,
    _iovs: u32,
    _iovs_len: u32,
    _offset: u64,
    nread_ptr: u32,
) -> u32 {
    if unsafe { guest_write(nread_ptr, &0u32.to_le_bytes()) } {
        WASI_ESUCCESS
    } else {
        WASI_EIO
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn wasi_snapshot_preview1_proc_exit(code: u32) {
    std::process::exit(code as i32);
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn wasi_snapshot_preview1_random_get(
    buf_ptr: u32,
    buf_len: u32,
) -> u32 {
    // /dev/urandom instead of the getrandom crate: same contract
    // (fill guest buffer with random bytes), fewer moving parts here.
    let len = buf_len as usize;
    let Some(p) = (unsafe { guest_ptr(buf_ptr, len) }) else {
        return WASI_EIO;
    };
    use std::io::Read;
    let slice = unsafe { core::slice::from_raw_parts_mut(p, len) };
    match std::fs::File::open("/dev/urandom").and_then(|mut f| f.read_exact(slice)) {
        Ok(()) => WASI_ESUCCESS,
        Err(_) => WASI_EIO,
    }
}

// ---------------------------------------------------------------------------
// Deferred queue (adapted from weblox-engine/src/deferred.rs queue core).
// Guest callbacks run by calling descriptor fn pointers from the
// exported table, mirroring deferred::service for our ABI.
// ---------------------------------------------------------------------------

const DEFERRED_LIMIT: usize = 4096;
const PUMP_LIMIT: usize = 32;
const MAILBOX_FN: u32 = 0xFFFF_FFFF;

static QUEUE: Mutex<VecDeque<(u32, u32)>> = Mutex::new(VecDeque::new());
static SCHEDULED: AtomicBool = AtomicBool::new(true);
/// rAF turns may only start after prepare (weblox_prepare calls
/// weblox_deferred_enable_turns first, src/prepare.c).
static TURNS_READY: AtomicBool = AtomicBool::new(false);

pub fn scheduled() -> bool {
    SCHEDULED.load(Ordering::Relaxed)
}

pub fn turns_ready() -> bool {
    TURNS_READY.load(Ordering::Relaxed)
}

pub fn enable_turns() {
    TURNS_READY.store(true, Ordering::Release);
}
static MAILBOX_PENDING: AtomicBool = AtomicBool::new(false);

fn queue_push(fn_index: u32, arg: u32) {
    let mut queue = QUEUE.lock().unwrap();
    if queue.len() >= DEFERRED_LIMIT {
        dlog(format_args!("[def] queue full, dropping fn={fn_index}\n"));
        return;
    }
    queue.push_back((fn_index, arg));
}

fn queue_pop() -> Option<(u32, u32)> {
    QUEUE.lock().unwrap().pop_front()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env_emscripten_async_call(
    fn_index: u32,
    arg: u32,
    _timeout: u32,
) {
    queue_push(fn_index, arg);
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env_schedule_main_loop(scheduled: u32) {
    SCHEDULED.store(scheduled != 0, Ordering::Relaxed);
}

pub fn mailbox_pending() {
    MAILBOX_PENDING.store(true, Ordering::Relaxed);
    queue_push(MAILBOX_FN, 0);
}

static IN_CHECK_MAILBOX: AtomicBool = AtomicBool::new(false);

/// Run the guest's mailbox check under its own guard, mirroring
/// the C host's deferred_service sentinel branch and pump
/// (src/deferred.c): the Emscripten message ring lives in guest
/// memory and may be appended without a fresh post, so draining
/// must call `_emscripten_check_mailbox`, not just clear the
/// sentinel. Reentrancy-guarded: check_mailbox may reach the
/// mailbox_await import, which drains again. A nested call is a
/// no-op because the outer check is already servicing the ring.
/// Returns false only when the guest call trapped (contained).
fn service_check_mailbox() -> bool {
    if IN_CHECK_MAILBOX.swap(true, Ordering::AcqRel) {
        return true;
    }
    dlog(format_args!("[def] check_mailbox\n"));
    let ok = crate::guarded("check_mailbox", || unsafe {
        _emscripten_check_mailbox();
    });
    IN_CHECK_MAILBOX.store(false, Ordering::Release);
    ok
}

/// Run up to PUMP_LIMIT queued callbacks on this stack; returns
/// how many guest callbacks ran. Null descriptor slots are
/// skipped (logged), mirroring the Rust host's hole handling
/// intent without its instance-based fill step. The mailbox is
/// checked first (the C pump does this on every turn, since the
/// ring may be appended without a post), and again for each
/// MAILBOX_FN sentinel the queue carries.
pub fn drain_queue() -> usize {
    let _ = service_check_mailbox();
    let mut ran = 0usize;
    for _ in 0..PUMP_LIMIT {
        let Some((fn_index, arg)) = queue_pop() else {
            break;
        };
        if fn_index == MAILBOX_FN {
            MAILBOX_PENDING.store(false, Ordering::Relaxed);
            if !service_check_mailbox() {
                break;
            }
            continue;
        }
        if fn_index as usize >= TABLE_SIZE {
            dlog(format_args!("[def] callback index {fn_index} out of table\n"));
            continue;
        }
        let desc = unsafe { weblox_table0[fn_index as usize] };
        if desc.is_null() {
            dlog(format_args!("[def] callback {fn_index} null descriptor\n"));
            continue;
        }
        let fn_ptr = unsafe { (*desc).fn_ptr };
        if fn_ptr.is_null() {
            dlog(format_args!("[def] callback {fn_index} null fn ptr\n"));
            continue;
        }
        let f: unsafe extern "C" fn(u32) = unsafe { core::mem::transmute(fn_ptr) };
        dlog(format_args!("[def] run callback fn={fn_index} arg={arg}\n"));
        unsafe { f(arg) };
        ran += 1;
    }
    ran
}

// ---------------------------------------------------------------------------
// Host info
// ---------------------------------------------------------------------------

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env_emscripten_resize_heap(want: u32) -> u32 {
    // Verbatim C-host semantics (src/host_info.c): the guest memory
    // is reserved at its module maximum (4 GiB logical, this
    // driver's weblox_memory_len) and never shrinks, so answering 1
    // for any want inside the reservation is correct; dlmalloc
    // calls this on (nearly) every sbrk. The whole reservation is
    // already RW (faulted in on touch), so there is nothing to
    // commit. The earlier driver version committed pages up to
    // `want` AND raised the logical length, which changed
    // memory.size() under the guest allocator (see the memory
    // section above) and diverged heap layout from the C host.
    dlog(format_args!("[resize_heap] want={want}\n"));
    if (want as u64) <= mem_len() {
        1
    } else {
        eprintln!("[host] resize_heap({want}) denied");
        0
    }
}

// ---------------------------------------------------------------------------
// Atomics (adapted from weblox-engine/src/atomics.rs blocking path).
// The engine has already bounds/alignment-checked the address
// (guard page / explicit trap), so host-side range failures just
// report not-equal instead of trapping through a wasm2c runtime.
// ---------------------------------------------------------------------------

const WAIT_NOT_EQUAL: u32 = 1;
const WAIT_TIMED_OUT: u32 = 2;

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
unsafe impl Send for State {}

static STATE: Mutex<State> = Mutex::new(State {
    waiters: Vec::new(),
});
static COND: Condvar = Condvar::new();

unsafe fn load_word(address: u32, width: u32) -> Option<u64> {
    let p = unsafe { guest_ptr(address, width as usize) }?;
    Some(if width == 4 {
        unsafe { core::ptr::read_volatile(p as *const u32) as u64 }
    } else {
        unsafe { core::ptr::read_volatile(p as *const u64) }
    })
}

unsafe fn wait_for_value(
    address: u32,
    expected: u64,
    timeout: Option<Duration>,
    width: u32,
) -> u32 {
    match unsafe { load_word(address, width) } {
        Some(v) if v == expected => {}
        _ => return WAIT_NOT_EQUAL,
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
        match unsafe { load_word(address, width) } {
            Some(v) if v != expected => break,
            _ => {}
        }
        match deadline {
            None => {
                let (next, _) = COND.wait_timeout(state, Duration::from_millis(4)).unwrap();
                state = next;
                drop(state);
                drain_queue();
                state = STATE.lock().unwrap();
            }
            Some(deadline) => {
                let now = Instant::now();
                if now >= deadline {
                    timed_out = true;
                    break;
                }
                let (next, _) = COND.wait_timeout(state, deadline - now).unwrap();
                state = next;
                drop(state);
                drain_queue();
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
        unsafe {
            if (**entry).address == address {
                (**entry).signaled = true;
                woken += 1;
            }
        }
    }
    drop(state);
    if woken > 0 {
        COND.notify_all();
    }
    woken
}

// ---------------------------------------------------------------------------
// Parked fibre waits (port of the js_waiter half of src/atomics.c):
// a JSPI futex wait or an atomic wait reached ON a fibre parks
// that fibre; the scheduler (host::pump_parked) resumes it on
// notify, deadline, guest-word change, or the bounded synthetic
// counter wake. Waits reached on the host stack keep the
// blocking fallback above (the C host's host-stack branch).
// ---------------------------------------------------------------------------

struct ParkedWait {
    // Fibre handle (thread-local by construction; only ever
    // touched on the scheduler thread).
    fiber: *mut c_void,
    address: u32,
    expected: u64,
    width: u32,
    deadline: Option<Instant>,
    armed_at: Instant,
    signaled: bool,
    used: bool,
}

unsafe impl Send for ParkedWait {}

static PARKED: Mutex<Vec<ParkedWait>> = Mutex::new(Vec::new());
// Bounded fallback: a lost guest writer must not turn every boot
// wait into an endless synthetic counter loop (src/atomics.c).
static SYNTHETIC_WAKES: AtomicU32 = AtomicU32::new(0);
const JS_SYNTHETIC_DELAY: Duration = Duration::from_millis(50);
const JS_SYNTHETIC_MAX_WANT: u64 = 16;

/// Park the calling fibre on a futex/atomic wait. Pre-checks
/// mirror `weblox_atomic_wait_js`: not-equal returns 1 at once,
/// a zero timeout returns 2. Caller must be on a fibre.
unsafe fn park_wait(
    address: u32,
    expected: u64,
    timeout: Option<Duration>,
    width: u32,
) -> u32 {
    match unsafe { load_word(address, width) } {
        Some(v) if v == expected => {}
        _ => return WAIT_NOT_EQUAL,
    }
    if timeout == Some(Duration::ZERO) {
        return WAIT_TIMED_OUT;
    }
    let handle = crate::fibers::current_handle();
    {
        let mut parked = PARKED.lock().unwrap();
        parked.push(ParkedWait {
            fiber: handle,
            address,
            expected,
            width,
            deadline: timeout.map(|d| Instant::now() + d),
            armed_at: Instant::now(),
            signaled: false,
            used: true,
        });
    }
    let code = crate::fibers::park();
    {
        let mut parked = PARKED.lock().unwrap();
        parked.retain(|w| w.fiber != handle);
    }
    code
}

/// Scheduler pump: resume every parked waiter that is signalled,
/// expired, whose guest word changed, or due a synthetic wake.
/// Mirrors `weblox_atomic_pump` (src/atomics.c). Host stack only.
pub fn pump_parked() -> usize {
    if !crate::fibers::on_host_stack() {
        return 0;
    }
    let mut ready: Vec<(*mut c_void, u32)> = Vec::new();
    {
        let mut parked = PARKED.lock().unwrap();
        if parked.is_empty() {
            return 0;
        }
        let now = Instant::now();
        for w in parked.iter_mut() {
            if !w.used {
                continue;
            }
            let mut code: Option<u32> = None;
            if w.signaled {
                code = Some(0);
            } else if let Some(d) = w.deadline {
                if now >= d {
                    code = Some(2);
                }
            }
            if code.is_none() {
                // The published engine has no-op wasm
                // Atomics.notify stubs, so a guest word changed
                // by a worker is the only wake signal for many
                // waits (src/atomics.c weblox_atomic_pump).
                if let Some(v) = unsafe { load_word(w.address, w.width) } {
                    if v != w.expected {
                        code = Some(0);
                    }
                }
            }
            if code.is_none()
                && w.deadline.is_none()
                && w.width == 4
                && w.expected < JS_SYNTHETIC_MAX_WANT
                && now.duration_since(w.armed_at) >= JS_SYNTHETIC_DELAY
                && SYNTHETIC_WAKES.load(Ordering::Relaxed) < 8
            {
                // The guest wake shim raises this counter with
                // i64.atomic.rmw.add(1<<32) before notifying;
                // reproduce the write exactly (low-word +1).
                unsafe {
                    if let Some(p) = guest_ptr(w.address, 4) {
                        let prev = (&*(p as *const AtomicU32)).fetch_add(1, Ordering::SeqCst);
                        eprintln!(
                            "[notify] synthetic addr={} want={} value={prev}->{}",
                            w.address,
                            w.expected,
                            prev + 1
                        );
                    }
                }
                SYNTHETIC_WAKES.fetch_add(1, Ordering::Relaxed);
                code = Some(0);
            }
            if let Some(c) = code {
                w.used = false;
                ready.push((w.fiber, c));
            }
        }
        parked.retain(|w| w.used);
    }
    let n = ready.len();
    for (handle, code) in ready {
        unsafe { crate::fibers::resume_parked(handle, code) };
    }
    n
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn weblox_mem_atomic_wait32(
    address: u64,
    expected: u32,
    timeout_ns: i64,
) -> u32 {
    let timeout = if timeout_ns < 0 {
        None
    } else {
        Some(Duration::from_nanos(timeout_ns as u64))
    };
    if crate::fibers::on_fibre() {
        unsafe { park_wait(address as u32, expected as u64, timeout, 4) }
    } else {
        unsafe { wait_for_value(address as u32, expected as u64, timeout, 4) }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn weblox_mem_atomic_wait64(
    address: u64,
    expected: u64,
    timeout_ns: i64,
) -> u32 {
    let timeout = if timeout_ns < 0 {
        None
    } else {
        Some(Duration::from_nanos(timeout_ns as u64))
    };
    if crate::fibers::on_fibre() {
        unsafe { park_wait(address as u32, expected, timeout, 8) }
    } else {
        unsafe { wait_for_value(address as u32, expected, timeout, 8) }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn weblox_mem_atomic_notify(address: u64, count: u32) -> u32 {
    let mut woken = wake_matching(address as u32, count);
    if woken < count {
        let mut parked = PARKED.lock().unwrap();
        for w in parked.iter_mut() {
            if woken >= count {
                break;
            }
            if w.used && !w.signaled && w.address == address as u32 {
                w.signaled = true;
                woken += 1;
            }
        }
    }
    woken
}

/// JSPI `Atomics.waitAsync` bridge (port of src/futex.c's timeout
/// conversion + `weblox_atomic_wait_js`). On a fibre the wait
/// parks it (pump_parked resumes); on the host stack it blocks
/// in wait_for_value servicing the deferred queue, exactly the
/// C host's host-stack branch. Returning "timed out" (2)
/// immediately for an infinite wait would make the engine retry
/// in a tight loop (measured in the stub probe: ~24M calls in
/// 30 s); parking/blocking is the faithful behaviour.
/// Timeout conversion mirrors src/futex.c exactly: non-positive
/// or NaN clamps to 0, huge/infinite stays -1 (forever), else
/// ceil(ms * 1e6) nanoseconds. Returns 0 woken / 1 not-equal /
/// 2 timed out, matching the JS glue (`na.sig="iiid"`).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env___asyncjs__rbxFutexWaitMainJspi(
    address: u32,
    value: u32,
    timeout_ms: f64,
) -> u32 {
    let timeout_ns: i64 = if !(timeout_ms > 0.0) {
        0
    } else if timeout_ms < (i64::MAX / 1_000_000) as f64 {
        (timeout_ms * 1_000_000.0).ceil() as i64
    } else {
        -1
    };
    dlog(format_args!(
        "[futex] wait addr={address} want={value} timeout={timeout_ms}ms ns={timeout_ns}\n"
    ));
    static FUTEX_WARNED: AtomicBool = AtomicBool::new(false);
    if !FUTEX_WARNED.swap(true, Ordering::Relaxed) {
        eprintln!(
            "[futex] first wait addr={address} want={value} timeout={timeout_ms}ms ns={timeout_ns}"
        );
        // Diagnostic dump (first wait only): which guest object is
        // being waited on, and is the thread/stack state sane?
        unsafe {
            extern "C" {
                static mut weblox_g0: u32;
                static mut weblox_g1: u32;
                static mut weblox_g2: u32;
                static mut weblox_g3: u32;
                static mut weblox_g4: u32;
                static mut weblox_g5: u32;
                static mut weblox_g6: u32;
                static mut weblox_g7: u32;
                static mut weblox_eh_head: *mut c_void;
                static mut weblox_eh_current: *mut c_void;
                fn wasm_pthread_self() -> u32;
            }
            eprintln!(
                "[futex] ctx pthread_self={} main={} g1={} g2={} g3={} g4={} g5={} sp(g0)={} end(g6)={} base(g7)={} eh_head={:p} eh_cur={:p}",
                wasm_pthread_self(),
                MAIN_PTR.load(Ordering::Relaxed),
                weblox_g1, weblox_g2, weblox_g3, weblox_g4, weblox_g5,
                weblox_g0, weblox_g6, weblox_g7,
                weblox_eh_head, weblox_eh_current
            );
            let tcb = MAIN_PTR.load(Ordering::Relaxed);
            if let Some(p) = guest_ptr(tcb + 100, 16) {
                let mbp = core::ptr::read_unaligned(p.add(4) as *const u32);
                eprintln!("[futex] tcb+104 mailbox_ptr={mbp}");
                if let Some(mb) = guest_ptr(mbp, 64) {
                    let mut line = String::from("[futex] mailbox:");
                    for k in 0..16 {
                        let w = core::ptr::read_unaligned(mb.add(k * 4) as *const u32);
                        line.push_str(&format!(" {w}"));
                    }
                    eprintln!("{line}");
                }
            }
            let lo = address.saturating_sub(64);
            if let Some(p) = guest_ptr(lo, 256) {
                let mut line = String::from("[futex] mem:");
                for k in 0..64 {
                    let w = core::ptr::read_unaligned(p.add(k * 4) as *const u32);
                    line.push_str(&format!("{}{w:#x}", if k == 16 { "*" } else { " " }));
                }
                eprintln!("{line}");
            }
        }
    }
    let timeout = if timeout_ns < 0 {
        None
    } else {
        Some(Duration::from_nanos(timeout_ns as u64))
    };
    if crate::fibers::on_fibre() {
        unsafe { park_wait(address, value as u64, timeout, 4) }
    } else {
        unsafe { wait_for_value(address, value as u64, timeout, 4) }
    }
}

// ---------------------------------------------------------------------------
// Mailboxes (adapted from weblox-engine/src/mailbox.rs, main-thread
// driver: on_main_thread() is always true here).
// ---------------------------------------------------------------------------

const MAILBOX_LIMIT: usize = 64;

struct Mailbox {
    id: u32,
    used: bool,
    armed: bool,
    sig: bool,
    cond: Condvar,
}
static REGISTRY: Mutex<Vec<Mailbox>> = Mutex::new(Vec::new());
static MAIN_ID: AtomicU32 = AtomicU32::new(0);

fn ensure(id: u32, create: bool) -> Option<usize> {
    let mut boxes = REGISTRY.lock().unwrap();
    if let Some(index) = boxes.iter().position(|b| b.used && b.id == id) {
        return Some(index);
    }
    if !create || boxes.len() >= MAILBOX_LIMIT {
        return None;
    }
    boxes.push(Mailbox {
        id,
        used: true,
        armed: false,
        sig: false,
        cond: Condvar::new(),
    });
    Some(boxes.len() - 1)
}

fn signal(id: u32) -> bool {
    let mut boxes = REGISTRY.lock().unwrap();
    if let Some(mailbox) = boxes.iter_mut().find(|b| b.used && b.id == id) {
        mailbox.sig = true;
        mailbox.cond.notify_all();
        return true;
    }
    false
}

fn cleanup_box(id: u32) {
    let mut boxes = REGISTRY.lock().unwrap();
    if let Some(index) = boxes.iter().position(|b| b.used && b.id == id) {
        boxes.remove(index);
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env__emscripten_thread_mailbox_await(id: u32) {
    eprintln!("[mailbox] await id={id} main={}", id == MAIN_PTR.load(Ordering::Relaxed));
    if ensure(id, true).is_none() {
        return;
    }
    if id != MAIN_PTR.load(Ordering::Relaxed) && id != 0 {
        // Worker path (src/mailbox.c): arm only, never block and
        // never drain the main queue from a worker's stack.
        let mut boxes = REGISTRY.lock().unwrap();
        if let Some(mailbox) = boxes.iter_mut().find(|b| b.used && b.id == id) {
            mailbox.armed = true;
        }
        return;
    }
    // Main-thread path (Rust host): arm, run a loop turn, return.
    drain_queue();
    let mut boxes = REGISTRY.lock().unwrap();
    if let Some(mailbox) = boxes.iter_mut().find(|b| b.used && b.id == id) {
        mailbox.sig = false;
    }
}

/// Arm a worker's mailbox without draining (worker init path in
/// fibers.rs; same semantics as the worker branch above).
pub fn worker_mailbox_arm(id: u32) {
    unsafe { w2c_env__emscripten_thread_mailbox_await(id) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env__emscripten_notify_mailbox_postmessage(
    target: u32,
    self_id: u32,
) {
    if target == 0 || target == MAIN_ID.load(Ordering::Relaxed) || target == self_id {
        // Main/self posts are local turns on this cooperative
        // scheduler (the guest ring is serviced by drain_queue).
        mailbox_pending();
        return;
    }
    signal(target);
    crate::fibers::signal_worker(target);
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env__emscripten_thread_cleanup(id: u32) {
    signal(id);
    cleanup_box(id);
}

// ---------------------------------------------------------------------------
// Thread init (adapted from weblox-engine/src/thread.rs +
// deferred::fill_funcrefs, and the C host src/thread.c):
// the browser installs the main thread before the static
// constructors run. The driver has no instantiate phase with an
// unpublished instance (its "instance" is the linked object, live
// from process start), so the import always takes the C host's
// inline path: fill funcref holes, then guarded thread_init +
// tls_init. TLS-backed globals are invalid until then; without
// it the engine aborts inside constructors (measured: the
// driver's ctors spin ~1.4 s then trap in guest futex/once-init).
// The deferred path (pending flag + maybe_init_main from the
// pump) is kept for structural parity with the C/Rust hosts.
// ---------------------------------------------------------------------------

const TCB_STARTED: u32 = 112;
/// `sn(ptr, ..., stack_size, ...)` in WebClient.js's `cmd:2`.
const MAIN_STACK_SIZE: u32 = 262_144;
static MAIN_PTR: AtomicU32 = AtomicU32::new(0);
static PENDING_MAIN_PTR: AtomicU32 = AtomicU32::new(0);
static PENDING_MAIN_INIT: AtomicBool = AtomicBool::new(false);

/// Emscripten leaves holes in the indirect function table for
/// lazily initialised functions. Fill them (from index 1) with
/// the first populated descriptor before constructors rely on
/// call_indirect, or an early indirect call through a hole traps.
/// Index 0 stays null: it is the wasm null funcref, and filling
/// it would turn a genuine null call into a wrong-signature call.
pub fn fill_funcrefs() {
    if TABLE_SIZE <= 1 {
        return;
    }
    let first = unsafe { weblox_table0[1] };
    if first.is_null() {
        return;
    }
    let mut holes = 0u64;
    for index in 1..TABLE_SIZE {
        if unsafe { weblox_table0[index] }.is_null() {
            unsafe { weblox_table0[index] = first };
            holes += 1;
        }
    }
    if holes != 0 {
        dlog(format_args!(
            "[def] funcref holes={holes} size={TABLE_SIZE}\n"
        ));
    }
}

fn run_thread_inits(pending_ptr: u32) {
    crate::guarded("thread_init", || unsafe {
        _emscripten_thread_init(pending_ptr, 1, 1, 1, MAIN_STACK_SIZE, 0);
    });
    crate::guarded("tls_init", || unsafe {
        let _ = _emscripten_tls_init();
    });
}

/// Deferred main-thread init, as in the C host: runs the guarded
/// thread/TLS init when the import fired before an instance was
/// published. In the driver the import always inlines, so this
/// is normally a no-op; main calls it after ctors like src/main.c.
pub fn maybe_init_main() {
    if !PENDING_MAIN_INIT.swap(false, Ordering::AcqRel) {
        return;
    }
    let ptr = PENDING_MAIN_PTR.load(Ordering::Acquire);
    run_thread_inits(ptr);
    dlog(format_args!("[thread] main init deferred ptr={ptr}\n"));
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env__emscripten_init_main_thread_js(ptr: u32) {
    MAIN_PTR.store(ptr, Ordering::Release);
    // The Rust oracle sets the pthread "ready" flag so the guest's
    // mailbox poll loop can start draining posted messages.
    unsafe { write_guest_u32(ptr.wrapping_add(TCB_STARTED), 1) };
    // Inline path (see section comment): this import fires during
    // __wasm_call_ctors, before TLS-backed globals are touched.
    fill_funcrefs();
    PENDING_MAIN_PTR.store(ptr, Ordering::Release);
    run_thread_inits(ptr);
    dlog(format_args!("[thread] main init inline ptr={ptr}\n"));
}

pub fn main_ptr() -> u32 {
    MAIN_PTR.load(Ordering::Relaxed)
}

// ---------------------------------------------------------------------------
// Clocks. WebClient.js defines emscripten_get_now as
// `performance.timeOrigin + performance.now()` — an absolute
// epoch timestamp in milliseconds (src/imports.c) — NOT elapsed
// seconds. Consumers compare it against Date.now(); returning
// elapsed time made them see values ~1.7e12 ms too small
// (measured in the C host). emscripten_date_now is Date.now()
// in milliseconds. (The earlier driver code returned elapsed
// seconds here; that was a fidelity bug vs the C host.)
// ---------------------------------------------------------------------------

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env_emscripten_get_now() -> f64 {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    static ORIGIN_MS: std::sync::OnceLock<f64> = std::sync::OnceLock::new();
    let start = START.get_or_init(Instant::now);
    let origin = *ORIGIN_MS.get_or_init(|| {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs_f64() * 1000.0)
            .unwrap_or(0.0)
    });
    origin + start.elapsed().as_secs_f64() * 1000.0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env_emscripten_date_now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64() * 1000.0)
        .unwrap_or(0.0)
}

// ---------------------------------------------------------------------------
// Console (src/imports.c): guest strings to stderr with [log]/
// [warn]/[err] tags. Without these the guest's own diagnostic
// lines are invisible in driver traces.
// ---------------------------------------------------------------------------

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env_emscripten_console_log(ptr: u32) {
    eprintln!("[log ] {}", guest_str(ptr));
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env_emscripten_console_warn(ptr: u32) {
    eprintln!("[warn] {}", guest_str(ptr));
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env_emscripten_console_error(ptr: u32) {
    eprintln!("[err ] {}", guest_str(ptr));
}

// ---------------------------------------------------------------------------
// Host info (port of the identity/capability parts of
// src/host_info.c). Values mirror what WasmPlayer.js reports for
// a Linux desktop Chrome: 1280x720 canvas, dpr 1.0 (96 dpi), no
// touch. GPU vendor/renderer strings come from the live GL
// driver in the C host; the driver has no GL context and
// returns "" (documented deviation — the guest falls back to
// its software path, as with a missing WEBGL_debug_renderer_info).
// ---------------------------------------------------------------------------

fn cpu_count() -> u32 {
    if let Some(v) = std::env::var("WEBLOX_CPU_COUNT")
        .ok()
        .and_then(|e| e.parse::<u32>().ok())
        .filter(|&n| n > 0)
    {
        return v;
    }
    std::thread::available_parallelism()
        .map(|n| n.get() as u32)
        .unwrap_or(1)
        .max(1)
}

fn info_string(key: &str) -> String {
    match key {
        "hostOS" | "osName" | "platform" => "Linux".to_string(),
        "deviceType" => "desktop".to_string(),
        "browserName" => "Chrome".to_string(),
        "browserVersion" => "140.0.0.0".to_string(),
        "screenWidthDip" | "screenWidthPx" => "1280".to_string(),
        "screenHeightDip" | "screenHeightPx" => "720".to_string(),
        "dpi" => "96".to_string(),
        "mobile" | "isMobile" => "0".to_string(),
        "memoryMB" => "2048".to_string(),
        "cpuLogicalCount" => cpu_count().to_string(),
        "architecture" => "x86_64".to_string(),
        "language" => "en-us".to_string(),
        // gpuVendor/gpuRenderer: no GL in the driver (see above);
        // env overrides exist for controlled A/B probes against the
        // C host (which reads them from its GL context).
        "gpuVendor" => std::env::var("WC_GPU_VENDOR").unwrap_or_default(),
        "gpuRenderer" => std::env::var("WC_GPU_RENDERER").unwrap_or_default(),
        _ => String::new(),
    }
}

fn info_int(key: &str) -> i32 {
    match key {
        "hostOS" | "platform" => 5, // Linux, per src/host_info.c
        "mobile" | "isMobile" => 0,
        "screenWidthDip" | "screenWidthPx" => 1280,
        "screenHeightDip" | "screenHeightPx" => 720,
        "dpi" => 96,
        "memoryMB" => 2048,
        "cpuLogicalCount" => cpu_count() as i32,
        _ => {
            // atoi() of the string form, as in the C host.
            let s = info_string(key);
            let digits: String = s
                .chars()
                .take_while(|c| c.is_ascii_digit() || *c == '-')
                .collect();
            digits.parse::<i32>().unwrap_or(0)
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env_read_host_info_int(key_ptr: u32) -> u32 {
    let key = guest_str(key_ptr);
    let value = info_int(&key);
    dlog(format_args!("[host] read_host_info_int({key}) = {value}\n"));
    value as u32
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env_read_host_info_string(
    key_ptr: u32,
    out_ptr: u32,
    capacity: u32,
) {
    let key = guest_str(key_ptr);
    let value = info_string(&key);
    dlog(format_args!(
        "[host] read_host_info_string({key}) = \"{value}\"\n"
    ));
    if capacity == 0 {
        return;
    }
    let bytes = value.as_bytes();
    let n = bytes.len().min(capacity as usize - 1);
    if let Some(out) = unsafe { guest_ptr(out_ptr, n + 1) } {
        unsafe {
            core::ptr::copy_nonoverlapping(bytes.as_ptr(), out, n);
            core::ptr::write(out.add(n), 0);
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env_get_hardware_concurrency() -> u32 {
    cpu_count()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env_emscripten_num_logical_cores() -> u32 {
    cpu_count()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env_emscripten_get_heap_max() -> u32 {
    // 4 GiB does not fit in u32; callers use it as a bound.
    0xFFFF_FFFF
}

// ---------------------------------------------------------------------------
// asm_const dispatch: faithful port of src/asm_const.c (the driver is
// always the main thread, so sync/async-on-main-thread evaluate inline
// exactly as the C code does on the main thread; the worker queue
// (main_const/semaphore) is single-threaded away). Audio sink and
// WebGPU-ready hooks are no-ops here (documented deviations: the
// C host writes samples to a device and probes Dawn; the driver has
// neither, and 9186433 returning 0 takes the engine's non-WebGPU
// fallback path).
// ---------------------------------------------------------------------------

const A_I32: u8 = b'i';
const A_F32: u8 = b'f';
const A_F64: u8 = b'd';
const A_I64: u8 = b'j';
const A_PTR: u8 = b'p';
const ARG_MAX: usize = 8;

#[derive(Clone, Copy)]
union ArgVal {
    i: u32,
    j: u64,
    d: f64,
    p: u32,
}

#[derive(Clone, Copy)]
struct Arg {
    kind: u8,
    v: ArgVal,
}

impl Arg {
    fn zero(kind: u8) -> Self {
        Arg { kind, v: ArgVal { j: 0 } }
    }
    fn number(&self) -> f64 {
        match self.kind {
            A_F32 | A_F64 => unsafe { self.v.d },
            A_I64 => (unsafe { self.v.j }) as f64,
            _ => (unsafe { self.v.i }) as i32 as f64,
        }
    }
    fn int(&self) -> i32 {
        (unsafe { self.v.i }) as i32
    }
    fn ptr(&self) -> u32 {
        unsafe { self.v.p }
    }
}

static CLOCK_START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();

fn now_ms() -> f64 {
    CLOCK_START.get_or_init(Instant::now).elapsed().as_secs_f64() * 1000.0
}

/// Anchor `performance.now()` at process start, as the C host's
/// `g_start_ns` is set during asm_const init (before prepare):
/// lazy anchoring on first call made the guest see ~0 ms at
/// `initialize()` where the C host sees hundreds of ms.
pub fn init_clock() {
    let _ = CLOCK_START.get_or_init(Instant::now);
}

fn random_u32() -> u32 {
    let mut b = [0u8; 4];
    use std::io::Read;
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        let _ = f.read_exact(&mut b);
    }
    u32::from_le_bytes(b)
}

/// guest.h guest_str: NUL-terminated view, "" if invalid/unterminated.
pub(crate) fn guest_str(address: u32) -> String {
    let Some(start) = (unsafe { guest_ptr_sized(address, 1) }) else {
        return String::new();
    };
    let size = mem_len() as usize;
    let limit = size.saturating_sub(address as usize);
    let bytes = unsafe { core::slice::from_raw_parts(start, limit) };
    match bytes.iter().position(|&b| b == 0) {
        Some(end) => String::from_utf8_lossy(&bytes[..end]).into_owned(),
        None => String::new(),
    }
}

unsafe fn guest_ptr_sized(addr: u32, need: usize) -> Option<*mut u8> {
    unsafe { guest_ptr(addr, need) }
}

fn decode(sigp: u32, buf: u32) -> Vec<Arg> {
    let sig = guest_str(sigp);
    let mut out: Vec<Arg> = Vec::new();
    let mut off: u32 = 0;
    for c in sig.bytes() {
        if out.len() >= ARG_MAX {
            break;
        }
        let wide = c == A_I64 || c == A_F64;
        if wide && (off & 7) != 0 {
            off += 4;
        }
        let mut a = Arg::zero(c);
        let addr = (buf as u64) + (off as u64);
        if addr <= u32::MAX as u64 {
            if let Some(p) = unsafe { guest_ptr(addr as u32, if wide { 8 } else { 4 }) } {
                unsafe {
                    match c {
                        A_I32 => core::ptr::copy_nonoverlapping(p as *const u32, &mut a.v.i, 1),
                        A_F32 => {
                            let f = core::ptr::read_unaligned(p as *const f32);
                            a.v.d = f as f64;
                        }
                        A_F64 => core::ptr::copy_nonoverlapping(p as *const f64, &mut a.v.d, 1),
                        A_I64 => core::ptr::copy_nonoverlapping(p as *const u64, &mut a.v.j, 1),
                        _ => core::ptr::copy_nonoverlapping(p as *const u32, &mut a.v.p, 1),
                    }
                }
            }
        }
        out.push(a);
        off += if wide { 8 } else { 4 };
    }
    out
}

fn emit(name: &str, a: &[Arg]) {
    let mut s = format!("[asm] {name}(");
    for (i, arg) in a.iter().enumerate() {
        if i > 0 {
            s.push_str(", ");
        }
        if arg.kind == A_PTR {
            s.push_str(&format!("\"{}\"", guest_str(arg.ptr())));
        } else if arg.kind == A_I64 || arg.kind == A_F64 || arg.kind == A_F32 {
            s.push_str(&format!("{}", arg.number()));
        } else {
            s.push_str(&format!("{}", arg.int()));
        }
    }
    s.push_str(")");
    eprintln!("{s}");
}

fn unknown_note(key: u32, argc: usize) {
    static SEEN: Mutex<Vec<u32>> = Mutex::new(Vec::new());
    let mut seen = SEEN.lock().unwrap();
    if seen.contains(&key) {
        return;
    }
    if seen.len() < 128 {
        seen.push(key);
    }
    eprintln!("[asmc] key={key} argc={argc}");
}

fn arg_or<'a>(a: &'a [Arg], i: usize, f: impl Fn(&Arg) -> i32) -> i32 {
    a.get(i).map(f).unwrap_or(-1)
}

fn eval_args(key: u32, a: &[Arg], n: usize) -> f64 {
    let ai = |i: usize| arg_or(a, i, |x| x.int());
    let ap = |i: usize| -> u32 { a.get(i).map(|x| x.ptr()).unwrap_or(0) };
    match key {
        // clock / environment (1ef keys; kept for parity with the C table)
        9099687 => return now_ms(),
        9099790 => return 0.0,
        9098847 => return 0.0,
        9098887 => {
            eprintln!("[asm] main entered");
            return 0.0;
        }
        9119603 => return 0.0,
        9120436 => return random_u32() as f64,
        9119660 => {
            emit("random_init", a);
            return 0.0;
        }
        // engine -> page hooks (1ef)
        9099118 => {
            eprintln!(
                "[asm] loading {} source={} msg=\"{}\" err={} status={}",
                if n > 0 && a[0].int() != 0 { "FAILURE" } else { "status" },
                ai(1),
                if n > 2 { guest_str(ap(2)) } else { String::new() },
                ai(3),
                ai(4)
            );
            return 0.0;
        }
        9099717 => {
            eprintln!("[asm] JOIN FAILED statusCode={}", ai(0));
            return 0.0;
        }
        9099518 => {
            eprintln!("[asm] TELEPORT FAILED statusCode={}", ai(0));
            return 0.0;
        }
        9111863 => {
            eprintln!(
                "[asm] CRASH type=\"{}\" msg=\"{}\"",
                if n > 0 { guest_str(ap(0)) } else { String::new() },
                if n > 1 { guest_str(ap(1)) } else { String::new() }
            );
            return 0.0;
        }
        9099832 => {
            eprintln!("[asm] EXPERIENCE JOINED");
            return 0.0;
        }
        9099052 => {
            eprintln!("[asm] EXPERIENCE LEFT");
            return 0.0;
        }
        9099595 => {
            eprintln!("[asm] loading screen removed");
            return 0.0;
        }
        9099902 | 9099404 | 9099461 => {
            eprintln!("[asm] exit ({key})");
            return 0.0;
        }
        9119097 => {
            eprintln!(
                "[asm] cors: non-allowlisted header {}",
                if n > 0 { guest_str(ap(0)) } else { String::new() }
            );
            return 0.0;
        }
        9111537 => {
            eprintln!("[asm] fullscreen toggle requested");
            return 0.0;
        }
        // FMOD (audio sink is a no-op in the driver; sample rate faithful)
        9115514 | 9117655 | 9118217 => return 48000.0,
        9185137 => {
            // ScriptProcessor handoff: C writes frames to the audio
            // device; driver drops them (no device). Channels clamp
            // mirrored for log parity only.
            dlog(format_args!("[asm] audio handoff dropped (driver)\n"));
            return 0.0;
        }
        9111979 | 9112441 | 9112730 | 9113734 | 9113952 | 9114224 | 9114286 | 9114701
        | 9115094 | 9115715 | 9115926 | 9116344 | 9116868 | 9117251 | 9117293 | 9117579
        | 9117632 | 9117856 | 9117920 | 9118195 | 9118423 => return 0.0,
        // webview / tab prompts, WebGPU probes, page-only settings
        9099953 | 9102932 | 9103046 | 9103637 | 9104828 | 9106623 | 9107053 | 9118661
        | 9118718 | 9118945 | 9119019 | 9119194 => return 0.0,
        // aef21dbbee1e453e (0.749) closure table
        9166075 => return 0.0,
        9166653 => return 0.0,
        9166919 => return now_ms(),
        9166367 => {
            let src = if n > 1 {
                match a[1].int() {
                    1 => "join",
                    2 => "teleport",
                    _ => "gui-service",
                }
            } else {
                "?"
            };
            eprintln!(
                "[asm] loading {} source={} msg=\"{}\" err={} status={}",
                if n > 0 && a[0].int() != 0 { "FAILURE" } else { "status" },
                src,
                if n > 2 { guest_str(ap(2)) } else { String::new() },
                ai(3),
                ai(4)
            );
            return 0.0;
        }
        9166949 => {
            eprintln!("[asm] EXPERIENCE JOINED");
            return 0.0;
        }
        9186568 => {
            eprintln!(
                "[asm] cors: non-allowlisted header {}",
                if n > 0 { guest_str(ap(0)) } else { String::new() }
            );
            return 0.0;
        }
        9166117 => {
            eprintln!("[asm] EXPERIENCE LEFT");
            return 0.0;
        }
        9166183 => {
            eprintln!("[asm] loading screen removed");
            return 0.0;
        }
        9167019 => {
            eprintln!("[asm] main entered");
            return 0.0;
        }
        9166693 => return 0.0,
        9165958 | 9166015 | 9166275 | 9166785 | 9166842 | 9167184 | 9167235 => {
            eprintln!("[asm] exit request ({key})");
            return 0.0;
        }
        9187131 => return random_u32() as f64,
        9187167 => return 0.0,
        9186665 => return 0.0,
        9186433 => return 0.0, // webgpu_ready(): no Dawn in driver
        9185073 => return 0.0, // audio ready: no device in driver
        9185819 => return 0.0,
        9185412 => return 48000.0,
        9185618 | 9181895 => return 48000.0,
        _ => {
            if (9165958..=9187167).contains(&key) {
                return 0.0;
            }
            unknown_note(key, n);
            return 0.0;
        }
    }
}

fn eval(key: u32, sigp: u32, argbuf: u32) -> f64 {
    let a = if argbuf != 0 { decode(sigp, argbuf) } else { Vec::new() };
    let n = a.len();
    eval_args(key, &a, n)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env_emscripten_asm_const_int(key: u32, sig: u32, buf: u32) -> i32 {
    let r = eval(key, sig, buf);
    dlog(format_args!("[asmc] int key={key} -> {r}\n"));
    r as i32
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env_emscripten_asm_const_double(key: u32, sig: u32, buf: u32) -> f64 {
    let r = eval(key, sig, buf);
    dlog(format_args!("[asmc] double key={key} -> {r}\n"));
    r
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env_emscripten_asm_const_int_sync_on_main_thread(
    key: u32,
    sig: u32,
    buf: u32,
) -> i32 {
    // Driver is the main thread: C code evaluates inline here.
    eval(key, sig, buf) as i32
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env_emscripten_asm_const_async_on_main_thread(
    key: u32,
    sig: u32,
    buf: u32,
) {
    let _ = eval(key, sig, buf);
}

extern "C" {
    fn _emscripten_run_js_on_main_thread_done(cb_fn: u32, cb_arg: u32, result: f64);
}

fn recv_thread_op(index: u32, a: &[Arg]) -> f64 {
    match index {
        1 => {
            eprintln!("[main] proc_exit({})", a.first().map(|x| x.int()).unwrap_or(0));
        }
        2 => {
            // pthread_create via JS-proxied U_ table: no worker
            // creation in the driver (would need the host thread
            // machinery); log and report failure as 0.0.
            eprintln!("[main] thread-op index=2 (pthread_create unavailable in driver)");
            return 0.0;
        }
        _ => {}
    }
    eprintln!("[main] thread-op index={index} argc={}", a.len());
    0.0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env__emscripten_receive_on_main_thread_js(
    index: u32,
    func: u32,
    _caller: u32,
    arg_bytes: u32,
    args_ptr: u32,
    cb_fn: u32,
    cb_arg: u32,
) -> f64 {
    let mut a: Vec<Arg> = Vec::new();
    let mut p = args_ptr;
    let end = args_ptr as u64 + arg_bytes as u64;
    while a.len() < ARG_MAX && p != 0 && (p as u64) + 16 <= end {
        let Some(src) = (unsafe { guest_ptr(p, 16) }) else { break };
        let tag = unsafe { core::ptr::read_unaligned(src as *const u64) };
        let value = unsafe { core::ptr::read_unaligned(src.add(8) as *const u64) };
        if tag != 0 {
            a.push(Arg { kind: A_I64, v: ArgVal { j: value } });
        } else {
            a.push(Arg {
                kind: A_F64,
                v: ArgVal { d: f64::from_bits(value) },
            });
        }
        p += 16;
    }
    let result = if func != 0 {
        dlog(format_args!("[main] js key={func} argc={}\n", a.len()));
        let n = a.len();
        eval_args(func, &a, n)
    } else {
        recv_thread_op(index, &a)
    };
    if cb_fn != 0 {
        unsafe { _emscripten_run_js_on_main_thread_done(cb_fn, cb_arg, result) };
    }
    result
}

// ---------------------------------------------------------------------------
// Embind registry + invoker + minimal prepare (ports of
// src/embind.c and the config portion of src/prepare.c).
//
// The engine registers its host-facing API during ctors via
// `_embind_register_function` (captured here for real, replacing
// the generated stub): (name, argc incl. the 'this' slot,
// signature string, invoker table index, method id). prepare
// then calls the `set_*` configuration bindings by name through
// the invoker, whose first argument is the method id followed by
// one wasm value per argument (the wasm2c host passes its module
// instance first; the pure-signature ABI has no instance, so the
// id is first). Signature byte k+2 types argument k: 'p'/'s'
// string pointer, 'i'/'c'/'b'/'h'/'t' i32, 'j'/'l'/'x' i64,
// 'f' f32, 'd' f64. Strings travel as embind's std::string wire
// struct ([u32 len][bytes][NUL]) in guest malloc memory, freed
// after the call, exactly as the C host does.
//
// Deviations from src/embind.c, all scoped to the driver:
// - the typed invoker switch covers argc 0..=2 (every prepare
//   binding); argc 3..=5 fall back to integer registers only
//   (the C host types argc 3 and special-cases the RNA bindings,
//   which need workers the driver does not have).
// - the register_* type imports (void/bool/integer/...) stay
//   generated stubs: the C host only records type names there,
//   which nothing in prepare reads.
// - prepare skips the HTTP join injection, the authenticated
//   user id and the browser tracker cookie (no network stack),
//   and the VFS bootstrap (rbx_fs_* asset metadata): those need
//   the full host. The config calls and their order mirror
//   src/prepare.c, including WC_NOBIND/WC_SETTINGS/WC_PLACE/
//   WC_RAKNET handling. The default settings blob carries
//   FFlagWasmPreferWebGPU=False (no Dawn in the driver).
// ---------------------------------------------------------------------------

const EMBIND_MAX: usize = 512;
const EMBIND_ARGS_MAX: usize = 20;

struct Binding {
    name: String,
    sig: String,
    argc: u32, // after the receiver placeholder
    invoker: u32,
    id: u32,
}

static BINDINGS: Mutex<Vec<Binding>> = Mutex::new(Vec::new());

fn add_binding(name: String, sig: String, argc_incl_this: u32, invoker: u32, id: u32) {
    if name.is_empty() || invoker == 0 {
        return;
    }
    let argc = argc_incl_this.saturating_sub(1);
    let mut bindings = BINDINGS.lock().unwrap();
    if bindings.len() >= EMBIND_MAX {
        return;
    }
    dlog(format_args!(
        "[embind] register {name} argc={argc} inv={invoker} id={id} sig={sig}\n"
    ));
    bindings.push(Binding {
        name,
        sig,
        argc,
        invoker,
        id,
    });
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env__embind_register_function(
    name_ptr: u32,
    argc: u32,
    _types_ptr: u32,
    sig_ptr: u32,
    invoker: u32,
    id: u32,
    _a: u32,
    _b: u32,
) {
    add_binding(
        guest_str(name_ptr),
        guest_str(sig_ptr),
        argc,
        invoker,
        id,
    );
}

#[derive(Clone, Copy)]
pub enum EmbArg<'a> {
    I32(i32),
    I64(i64),
    F64(f64),
    Str(&'a str),
}

extern "C" {
    fn wasm_malloc(size: u32) -> u32;
    fn wasm_free(ptr: u32);
}

fn sig_code(c: u8) -> u32 {
    match c {
        b'j' | b'l' | b'x' => 1,
        b'f' => 2,
        b'd' => 3,
        _ => 0, // p, s, i, c, b, h, t
    }
}

fn as_0(v: u64) -> u32 {
    v as u32
}
fn as_1(v: u64) -> i64 {
    v as i64
}
fn as_2(v: u64) -> f32 {
    f32::from_bits(v as u32)
}
fn as_3(v: u64) -> f64 {
    f64::from_bits(v)
}

/// Copy a string into guest memory as embind's std::string wire
/// struct ([u32 len][bytes][NUL]); 0 on allocation failure.
fn put_string(s: &str) -> u32 {
    let bytes = s.as_bytes();
    if bytes.len() > u32::MAX as usize - 8 {
        return 0;
    }
    let p = unsafe { wasm_malloc((bytes.len() + 8) as u32) };
    if p == 0 {
        return 0;
    }
    let Some(dst) = (unsafe { guest_ptr(p, bytes.len() + 8) }) else {
        unsafe { wasm_free(p) };
        return 0;
    };
    unsafe {
        core::ptr::copy_nonoverlapping(
            (bytes.len() as u32).to_le_bytes().as_ptr(),
            dst,
            4,
        );
        core::ptr::copy_nonoverlapping(bytes.as_ptr(), dst.add(4), bytes.len());
        core::ptr::write(dst.add(4 + bytes.len()), 0);
    }
    p
}

fn find_binding(name: &str) -> Option<(u32, u32, Vec<u8>, u32)> {
    let bindings = BINDINGS.lock().unwrap();
    bindings
        .iter()
        .find(|b| b.name == name)
        .map(|b| (b.invoker, b.id, b.sig.bytes().collect(), b.argc))
}

/// Call a registered binding by name. Returns false when the
/// binding is missing, the argument count mismatches, or the
/// signature is unsupported (logged like the C host's [embind]).
pub fn embind_call(name: &str, args: &[EmbArg<'_>]) -> bool {
    let Some((invoker, id, sig, expected)) = find_binding(name) else {
        eprintln!("[embind] no binding for {name}");
        return false;
    };
    let argc = args.len();
    let expected = expected as usize;
    if argc != expected {
        eprintln!("[embind] {name} wants {expected} args, got {argc}");
        return false;
    }
    if argc > EMBIND_ARGS_MAX {
        eprintln!("[embind] {name}: too many arguments");
        return false;
    }
    if invoker as usize >= TABLE_SIZE {
        eprintln!("[embind] {name}: invoker {invoker} out of range");
        return false;
    }
    let desc = unsafe { weblox_table0[invoker as usize] };
    if desc.is_null() || unsafe { (*desc).fn_ptr }.is_null() {
        eprintln!("[embind] {name}: invoker {invoker} null");
        return false;
    }
    let fn_ptr = unsafe { (*desc).fn_ptr };

    let mut raw = [0u64; EMBIND_ARGS_MAX];
    let mut allocated: Vec<u32> = Vec::new();
    let code_at = |k: usize| sig_code(sig.get(k + 2).copied().unwrap_or(0));
    for (k, arg) in args.iter().enumerate() {
        raw[k] = match arg {
            EmbArg::Str(s) => {
                let p = put_string(s);
                if p == 0 {
                    for a in allocated.drain(..) {
                        unsafe { wasm_free(a) };
                    }
                    eprintln!("[embind] {name}: guest string allocation failed");
                    return false;
                }
                allocated.push(p);
                p as u64
            }
            EmbArg::I64(v) => *v as u64,
            EmbArg::F64(v) => v.to_bits(),
            EmbArg::I32(v) => *v as u32 as u64,
        };
    }

    let r = raw;
    let ok = unsafe {
        match argc {
            0 => {
                let f: unsafe extern "C" fn(u32) = core::mem::transmute(fn_ptr);
                f(id);
                true
            }
            1 => match code_at(0) {
                0 => {
                    let f: unsafe extern "C" fn(u32, u32) = core::mem::transmute(fn_ptr);
                    f(id, as_0(r[0]));
                    true
                }
                1 => {
                    let f: unsafe extern "C" fn(u32, i64) = core::mem::transmute(fn_ptr);
                    f(id, as_1(r[0]));
                    true
                }
                2 => {
                    let f: unsafe extern "C" fn(u32, f32) = core::mem::transmute(fn_ptr);
                    f(id, as_2(r[0]));
                    true
                }
                _ => {
                    let f: unsafe extern "C" fn(u32, f64) = core::mem::transmute(fn_ptr);
                    f(id, as_3(r[0]));
                    true
                }
            },
            2 => match (code_at(0), code_at(1)) {
                (0, 0) => { let f: unsafe extern "C" fn(u32, u32, u32) = core::mem::transmute(fn_ptr); f(id, as_0(r[0]), as_0(r[1])); true }
                (0, 1) => { let f: unsafe extern "C" fn(u32, u32, i64) = core::mem::transmute(fn_ptr); f(id, as_0(r[0]), as_1(r[1])); true }
                (0, 2) => { let f: unsafe extern "C" fn(u32, u32, f32) = core::mem::transmute(fn_ptr); f(id, as_0(r[0]), as_2(r[1])); true }
                (0, _) => { let f: unsafe extern "C" fn(u32, u32, f64) = core::mem::transmute(fn_ptr); f(id, as_0(r[0]), as_3(r[1])); true }
                (1, 0) => { let f: unsafe extern "C" fn(u32, i64, u32) = core::mem::transmute(fn_ptr); f(id, as_1(r[0]), as_0(r[1])); true }
                (1, 1) => { let f: unsafe extern "C" fn(u32, i64, i64) = core::mem::transmute(fn_ptr); f(id, as_1(r[0]), as_1(r[1])); true }
                (1, 2) => { let f: unsafe extern "C" fn(u32, i64, f32) = core::mem::transmute(fn_ptr); f(id, as_1(r[0]), as_2(r[1])); true }
                (1, _) => { let f: unsafe extern "C" fn(u32, i64, f64) = core::mem::transmute(fn_ptr); f(id, as_1(r[0]), as_3(r[1])); true }
                (2, 0) => { let f: unsafe extern "C" fn(u32, f32, u32) = core::mem::transmute(fn_ptr); f(id, as_2(r[0]), as_0(r[1])); true }
                (2, 1) => { let f: unsafe extern "C" fn(u32, f32, i64) = core::mem::transmute(fn_ptr); f(id, as_2(r[0]), as_1(r[1])); true }
                (2, 2) => { let f: unsafe extern "C" fn(u32, f32, f32) = core::mem::transmute(fn_ptr); f(id, as_2(r[0]), as_2(r[1])); true }
                (2, _) => { let f: unsafe extern "C" fn(u32, f32, f64) = core::mem::transmute(fn_ptr); f(id, as_2(r[0]), as_3(r[1])); true }
                (_, 0) => { let f: unsafe extern "C" fn(u32, f64, u32) = core::mem::transmute(fn_ptr); f(id, as_3(r[0]), as_0(r[1])); true }
                (_, 1) => { let f: unsafe extern "C" fn(u32, f64, i64) = core::mem::transmute(fn_ptr); f(id, as_3(r[0]), as_1(r[1])); true }
                (_, 2) => { let f: unsafe extern "C" fn(u32, f64, f32) = core::mem::transmute(fn_ptr); f(id, as_3(r[0]), as_2(r[1])); true }
                _ => { let f: unsafe extern "C" fn(u32, f64, f64) = core::mem::transmute(fn_ptr); f(id, as_3(r[0]), as_3(r[1])); true }
            },
            // Documented driver deviation (see section comment):
            // integer registers only beyond two arguments.
            3 => { let f: unsafe extern "C" fn(u32, u32, u32, u32) = core::mem::transmute(fn_ptr); f(id, as_0(r[0]), as_0(r[1]), as_0(r[2])); true }
            4 => { let f: unsafe extern "C" fn(u32, u32, u32, u32, u32) = core::mem::transmute(fn_ptr); f(id, as_0(r[0]), as_0(r[1]), as_0(r[2]), as_0(r[3])); true }
            5 => { let f: unsafe extern "C" fn(u32, u32, u32, u32, u32, u32) = core::mem::transmute(fn_ptr); f(id, as_0(r[0]), as_0(r[1]), as_0(r[2]), as_0(r[3]), as_0(r[4])); true }
            _ => false,
        }
    };
    for a in allocated {
        unsafe { wasm_free(a) };
    }
    dlog(format_args!(
        "[embind] call {name}({argc}) -> {}\n",
        if ok { "ok" } else { "unsupported signature" }
    ));
    ok
}

pub fn embind_count() -> usize {
    BINDINGS.lock().unwrap().len()
}

// --- prepare: the config portion of src/prepare.c -------------------

const SETTINGS_MIN: &str = "{\"applicationSettings\":{\"BaseUrl\":\"https://www.roblox.com/\",\"FIntWasmMemoryPages\":\"32768\",\"FFlagWasmPreferWebGPU\":\"False\"},\"RobloxLocaleId\":\"en-us\",\"GameLocaleId\":\"en-us\"}";
const SETTINGS_MIN_RAK: &str = "{\"applicationSettings\":{\"BaseUrl\":\"https://www.roblox.com/\",\"FIntWasmMemoryPages\":\"32768\",\"FFlagWasmPreferWebGPU\":\"False\",\"FFlagUseRbxTransportClient3\":\"False\",\"FFlagUseRbxTransportServer\":\"False\"},\"RobloxLocaleId\":\"en-us\",\"GameLocaleId\":\"en-us\"}";

fn default_settings() -> &'static str {
    match std::env::var_os("WC_RAKNET") {
        Some(v) if !v.is_empty() => SETTINGS_MIN_RAK,
        _ => SETTINGS_MIN,
    }
}

/// WC_SETTINGS: inline JSON when it starts with '{' (after
/// whitespace), else a file path (4 MiB cap like the C host),
/// else the minimal default blob.
fn settings_json() -> String {
    let Some(value) = std::env::var("WC_SETTINGS").ok().filter(|v| !v.is_empty()) else {
        return default_settings().to_string();
    };
    if value.trim_start().starts_with('{') {
        return value;
    }
    match std::fs::read(&value) {
        Ok(bytes) if !bytes.is_empty() => {
            String::from_utf8_lossy(&bytes[..bytes.len().min(4 * 1024 * 1024)]).into_owned()
        }
        _ => {
            eprintln!("[prep] cannot read WC_SETTINGS file {value}");
            default_settings().to_string()
        }
    }
}

/// WasmPlayer.js sets applicationSettings.BaseUrl before
/// set_preloaded_flags; insert it verbatim like the C host.
fn add_application_base_url(settings: &str) -> String {
    let Some(app) = settings.find("\"applicationSettings\"") else {
        return settings.to_string();
    };
    let Some(brace_rel) = settings[app..].find('{') else {
        return settings.to_string();
    };
    let at = app + brace_rel + 1;
    let mut out = String::with_capacity(settings.len() + 40);
    out.push_str(&settings[..at]);
    out.push_str("\"BaseUrl\":\"https://www.roblox.com\",");
    out.push_str(&settings[at..]);
    out
}

fn place_id() -> i64 {
    match std::env::var("WC_PLACE").ok().and_then(|e| e.parse::<i64>().ok()) {
        Some(v) if v > 0 => v,
        _ => 189707,
    }
}

/// UUID v4 shape, as the page's crypto.randomUUID() produces.
fn make_uuid() -> String {
    let mut b = [0u8; 16];
    use std::io::Read;
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        let _ = f.read_exact(&mut b);
    }
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7], b[8], b[9], b[10], b[11], b[12], b[13],
        b[14], b[15]
    )
}

fn prep_call(name: &str, args: &[EmbArg<'_>]) -> bool {
    // Each binding runs under its own guard (a trapping binding
    // must not kill the driver); the call's own result rides out
    // in a Cell, since guarded() only reports trap-vs-return.
    let result = core::cell::Cell::new(false);
    let untrapped = crate::guarded(&format!("embind:{name}"), || {
        result.set(embind_call(name, args));
    });
    if !untrapped {
        eprintln!("[prep] embind call {name} trapped");
        return false;
    }
    result.get()
}

/// The config portion of weblox_prepare (src/prepare.c), in the
/// same order and with the same values: embind set_* calls first
/// (skipped under WC_NOBIND), then the VFS bootstrap, exactly as
/// the C host orders them. Returns the failure count. Skips
/// (documented above): HTTP join injection and the
/// authenticated-user / browser-tracker bindings (no network).
pub fn prepare_min_config() -> usize {
    // weblox_prepare enables rAF turns before configuring
    // (src/prepare.c); the scheduler gates turn launches on it.
    enable_turns();
    let mut failures = 0usize;
    let no_bind = std::env::var_os("WC_NOBIND").is_some_and(|v| !v.is_empty());
    let settings = add_application_base_url(&settings_json());
    let place = place_id();

    if !no_bind {
        let call1 = |name: &str, arg: EmbArg<'_>| -> bool { prep_call(name, &[arg]) };
        if !call1("set_pretend_platform", EmbArg::Str("desktop")) {
            eprintln!("[prep] embind call set_pretend_platform failed");
            failures += 1;
        }
        if !call1("set_roblox_base_url", EmbArg::Str("https://www.roblox.com/")) {
            eprintln!("[prep] embind call set_roblox_base_url failed");
            failures += 1;
        }
        if !call1("set_channel", EmbArg::Str("")) {
            eprintln!("[prep] embind call set_channel failed");
            failures += 1;
        }
        if !call1("set_preloaded_flags", EmbArg::Str(&settings)) {
            eprintln!("[prep] embind call set_preloaded_flags failed");
            failures += 1;
        }
        if !prep_call(
            "set_account_locales",
            &[EmbArg::Str("en-us"), EmbArg::Str("en-us")],
        ) {
            eprintln!("[prep] embind call set_account_locales failed");
            failures += 1;
        }
        if !call1("set_place_id", EmbArg::I64(place)) {
            eprintln!("[prep] embind call set_place_id failed");
            failures += 1;
        }
        if !call1("set_browser_tracker_id", EmbArg::Str("")) {
            eprintln!("[prep] embind call set_browser_tracker_id failed");
            failures += 1;
        }
        // Conditional in the page (and the C host): a missing
        // set_can_store_telemetry must not fail the prepare.
        if find_binding("set_can_store_telemetry").is_some()
            && prep_call("set_can_store_telemetry", &[EmbArg::I32(1)])
        {
            let session = make_uuid();
            let _ = prep_call(
                "set_session_tracking",
                &[EmbArg::Str(&session), EmbArg::Str("[]")],
            );
        }
    } else {
        eprintln!("[prep] WC_NOBIND: skipping embind configuration");
    }

    failures += vfs_bootstrap();

    eprintln!(
        "[prep] place={place} settings_bytes={} bindings={} failures={failures}",
        settings.len(),
        embind_count()
    );
    failures
}

// ---------------------------------------------------------------------------
// VFS bootstrap (port of src/vfs.c): hand the engine its asset
// manifest (data/meta.json, 2,913 entries on the pinned build),
// the asset base URL, the InExperience patch pair when present
// locally, and the appStorage files. Without the manifest the
// engine throws inside initialize() (src/vfs.c comment) — the
// four-entry embedded fallback exists only so the directories
// still exist. Deviations from the C host: the yyjson parse is
// a small scanner over the generated manifest format (quoted
// "path" then "size" per entry; the committed file has no
// escapes), and the SDL directory walk in find_content_file is
// replaced by the two candidate roots the C code checks first.
// ---------------------------------------------------------------------------

extern "C" {
    fn rbx_fs_register_asset(path_ptr: u32, size: u32) -> u32;
    fn rbx_fs_preload_asset(path_ptr: u32, data_ptr: u32, size: u32) -> u32;
    fn rbx_fs_add_file(path_ptr: u32, data_ptr: u32, size: u32) -> u32;
    fn rbx_fs_set_base_url(url_ptr: u32);
}

/// Pinned-version asset base (WEBLOX_ASSET_VERSION in the C
/// build, from deps/pins.env WASM_VERSION; regen on pin change).
const ASSET_BASE: &str =
    "https://setup.rbxcdn.com/webclient/version-aef21dbbee1e453e-RobloxWebClient/";
const EMBEDDED_META: &str = "[{\"path\":\"/content/.keep\",\"size\":1},{\"path\":\"/ExtraContent/.keep\",\"size\":1},{\"path\":\"/ExtraContent/models/InExperience/InExperience.rbxm\",\"size\":1},{\"path\":\"/ExtraContent/models/InExperience/InExperience_checksum\",\"size\":1}]";
const APP_STORAGE: &str =
    "{\"WebLogin\":\"2\",\"RobloxLocaleId\":\"en-us\",\"GameLocaleId\":\"en-us\"}";
const MAX_ASSET: usize = 256 << 20;

/// Copy bytes into guest malloc memory with a NUL terminator
/// (vfs.c's guest_bytes). Returns the guest offset, 0 on failure.
fn guest_bytes(src: &[u8]) -> u32 {
    if src.len() > u32::MAX as usize - 1 {
        return 0;
    }
    let p = unsafe { wasm_malloc((src.len() + 1) as u32) };
    if p == 0 {
        return 0;
    }
    let Some(dst) = (unsafe { guest_ptr(p, src.len() + 1) }) else {
        unsafe { wasm_free(p) };
        return 0;
    };
    unsafe {
        core::ptr::copy_nonoverlapping(src.as_ptr(), dst, src.len());
        core::ptr::write(dst.add(src.len()), 0);
    }
    p
}

fn register_asset(path: &str, size: u64) -> bool {
    if path.is_empty() {
        return false;
    }
    let p = guest_bytes(path.as_bytes());
    if p == 0 {
        eprintln!("[vfs] cannot allocate path {path}");
        return false;
    }
    let rc = unsafe { rbx_fs_register_asset(p, size as u32) };
    unsafe { wasm_free(p) };
    dlog(format_args!("[vfs] register {path} size={size} -> {rc}\n"));
    rc == 0
}

/// Scan one generated manifest object at a time: a quoted "path"
/// string followed (before the next entry) by a quoted "size"
/// number. Handles the top-level array and an "assets"/"files"
/// wrapper identically, since entries are found by key scan.
fn parse_manifest(json: &str, count: &mut usize) {
    let bytes = json.as_bytes();
    let mut i = 0usize;
    while i + 6 <= bytes.len() {
        if &bytes[i..i + 6] != b"\"path\"" {
            i += 1;
            continue;
        }
        // Parse: "path" ws* ':' ws* "..."
        let mut j = i + 6;
        let skip_ws = |mut j: usize| {
            while j < bytes.len() && bytes[j].is_ascii_whitespace() {
                j += 1;
            }
            j
        };
        j = skip_ws(j);
        if j >= bytes.len() || bytes[j] != b':' {
            i += 1;
            continue;
        }
        j = skip_ws(j + 1);
        if j >= bytes.len() || bytes[j] != b'"' {
            i += 1;
            continue;
        }
        j += 1;
        let mut path = String::new();
        let mut closed = false;
        while j < bytes.len() {
            match bytes[j] {
                b'"' => {
                    closed = true;
                    j += 1;
                    break;
                }
                b'\\' if j + 1 < bytes.len() => {
                    // The generated manifest has no escapes; keep
                    // \" and \\ literal-correct and pass others through.
                    match bytes[j + 1] {
                        b'n' => path.push('\n'),
                        b't' => path.push('\t'),
                        b'r' => path.push('\r'),
                        c => path.push(c as char),
                    }
                    j += 2;
                }
                c => {
                    path.push(c as char);
                    j += 1;
                }
            }
        }
        if !closed {
            break;
        }
        // Size for this entry: next "size" before the next "path".
        let rest = &json[j..];
        let end = rest.find("\"path\"").unwrap_or(rest.len());
        let mut size: u64 = 0;
        if let Some(srel) = rest[..end].find("\"size\"") {
            let after = &rest[srel + 6..end];
            if let Some(colon) = after.find(':') {
                let num: String = after[colon + 1..]
                    .chars()
                    .skip_while(|c| c.is_ascii_whitespace())
                    .take_while(|c| c.is_ascii_digit())
                    .collect();
                size = num.parse::<u64>().unwrap_or(0);
            }
        }
        if register_asset(&path, size) {
            *count += 1;
        }
        i = j;
    }
}

fn try_manifest(path: &str, count: &mut usize) -> bool {
    let Ok(bytes) = std::fs::read(path) else {
        return false;
    };
    if bytes.is_empty() {
        return false;
    }
    let text = String::from_utf8_lossy(&bytes);
    parse_manifest(&text, count);
    eprintln!("[vfs] meta={path}");
    true
}

fn executable_dir() -> Option<std::path::PathBuf> {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(|p| p.to_path_buf()))
}

fn register_metadata() -> bool {
    let mut count = 0usize;
    let no_reg = std::env::var_os("WC_NOREG").is_some_and(|v| !v.is_empty());
    if !no_reg {
        let mut found = false;
        let mut candidates: Vec<std::path::PathBuf> = Vec::new();
        if let Some(custom) = std::env::var_os("WC_META").filter(|v| !v.is_empty()) {
            candidates.push(std::path::PathBuf::from(custom));
        }
        if let Some(dir) = executable_dir() {
            candidates.push(dir.join("data/meta.json"));
            candidates.push(dir.join("../share/weblox/data/meta.json"));
        }
        candidates.push(std::path::PathBuf::from("data/meta.json"));
        candidates.push(std::path::PathBuf::from(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../../data/meta.json"
        )));
        for cand in &candidates {
            if try_manifest(&cand.to_string_lossy(), &mut count) {
                found = true;
                break;
            }
        }
        if !found {
            eprintln!("[vfs] no asset metadata found; using manifest");
        }
    }
    if count == 0 {
        parse_manifest(EMBEDDED_META, &mut count);
    }
    eprintln!("[vfs] registered {count} asset paths");
    count > 0
}

fn vfs_set_base_url(url: &str) -> bool {
    if url.is_empty() {
        return false;
    }
    let p = guest_bytes(url.as_bytes());
    if p == 0 {
        return false;
    }
    unsafe { rbx_fs_set_base_url(p) };
    unsafe { wasm_free(p) };
    eprintln!("[vfs] base url {url}");
    true
}

pub(crate) fn content_root() -> String {
    match std::env::var("WC_CONTENT") {
        Ok(v) if !v.is_empty() => v,
        _ => "data/content".to_string(),
    }
}

fn find_content_file(rel: &str, out: &mut std::path::PathBuf) -> bool {
    let tail = rel.trim_start_matches(['/', '\\']);
    for base in [content_root(), "data/content".to_string()] {
        let cand = std::path::Path::new(&base).join(tail);
        if cand.is_file() {
            *out = cand;
            return true;
        }
    }
    false
}

fn preload_asset(rel: &str) -> bool {
    let mut disk = std::path::PathBuf::new();
    if !find_content_file(rel, &mut disk) {
        eprintln!("[vfs] {rel} not found under {}", content_root());
        return false;
    }
    let Ok(body) = std::fs::read(&disk) else {
        return false;
    };
    let size = body.len();
    if size == 0 || size > MAX_ASSET {
        return false;
    }
    let path = guest_bytes(rel.as_bytes());
    let data = unsafe { wasm_malloc(size as u32) };
    let dst = if data != 0 {
        unsafe { guest_ptr(data, size) }
    } else {
        None
    };
    let mut ok = false;
    if path != 0 {
        if let Some(dst) = dst {
            unsafe { core::ptr::copy_nonoverlapping(body.as_ptr(), dst, size) };
            let _ = unsafe { rbx_fs_register_asset(path, size as u32) };
            let rc = unsafe { rbx_fs_preload_asset(path, data, size as u32) };
            eprintln!("[vfs] preload {rel} ({size} bytes) -> {rc}");
            ok = rc == 0;
        } else {
            eprintln!("[vfs] cannot stage {rel} in guest memory");
        }
    }
    if data != 0 {
        unsafe { wasm_free(data) };
    }
    if path != 0 {
        unsafe { wasm_free(path) };
    }
    ok
}

fn preload_models() {
    // All-or-nothing pair, as in src/vfs.c: the patch loader
    // verifies the model against its sibling checksum.
    const MODEL: &str = "/ExtraContent/models/InExperience/InExperience.rbxm";
    const CHECKSUM: &str = "/ExtraContent/models/InExperience/InExperience_checksum";
    let mut found = std::path::PathBuf::new();
    if !find_content_file(MODEL, &mut found) || !find_content_file(CHECKSUM, &mut found) {
        eprintln!("[vfs] InExperience patch pair incomplete; not preloading");
        return;
    }
    let _ = preload_asset(MODEL);
    let _ = preload_asset(CHECKSUM);
}

fn add_file(path: &str, data: &str) -> bool {
    let p = guest_bytes(path.as_bytes());
    let d = guest_bytes(data.as_bytes());
    let mut ok = false;
    if p != 0 && d != 0 {
        let rc = unsafe { rbx_fs_add_file(p, d, data.len() as u32) };
        eprintln!("[vfs] add_file {path} -> {rc}");
        ok = rc == 0;
    }
    if d != 0 {
        unsafe { wasm_free(d) };
    }
    if p != 0 {
        unsafe { wasm_free(p) };
    }
    ok
}

fn add_app_storage() -> bool {
    const PATHS: [&str; 4] = [
        "/appData/LocalStorage/appStorage.json",
        "/appData/LocalStorage/sitetest1.robloxlabs.com_appStorage.json",
        "/appData/LocalStorage/sitetest2.robloxlabs.com_appStorage.json",
        "/appData/LocalStorage/sitetest3.robloxlabs.com_appStorage.json",
    ];
    let mut ok = true;
    for path in PATHS {
        if !add_file(path, APP_STORAGE) {
            ok = false;
        }
    }
    ok
}

/// weblox_vfs_bootstrap (src/vfs.c): base URL, asset manifest,
/// optional InExperience preload, appStorage files. Returns the
/// failure count (the C host adds it into prepare's failures).
fn vfs_bootstrap() -> usize {
    let mut failures = 0usize;
    let base = match std::env::var("WC_ASSET_BASE") {
        Ok(v) if !v.is_empty() => v,
        _ => ASSET_BASE.to_string(),
    };
    if !vfs_set_base_url(&base) {
        failures += 1;
    }
    if !register_metadata() {
        failures += 1;
    }
    preload_models();
    if !add_app_storage() {
        failures += 1;
    }
    eprintln!(
        "[vfs] bootstrap {}",
        if failures != 0 { "with errors" } else { "ok" }
    );
    failures
}

// ---------------------------------------------------------------------------
// Misc imports: time (src/time_js.c), stdio outn/errn + keepalive
// (src/misc_imports.c), page-visible / keyboard-layout / crash
// reporting (src/host_info.c), and device-capability getters
// (src/window_sdl.c's no-window values: DPR 1.0, initial canvas
// 1280x720). Deviation: report_crash omits the C host's native
// backtrace (the driver's symbol space is the linked engine
// object; the crash strings and attributes still land in the
// same crash log).
// ---------------------------------------------------------------------------

extern "C" {
    fn wasm_pthread_self() -> u32;
    fn tzset();
}

unsafe fn get_i32(addr: u32) -> i32 {
    match unsafe { guest_ptr(addr, 4) } {
        Some(p) => unsafe { core::ptr::read_unaligned(p as *const i32) },
        None => 0,
    }
}

fn put_i32(addr: u32, value: i32) {
    let _ = unsafe { guest_write(addr, &value.to_le_bytes()) };
}

unsafe fn write_tm8(addr: u32, tm: &libc::tm) {
    put_i32(addr, tm.tm_sec);
    put_i32(addr + 4, tm.tm_min);
    put_i32(addr + 8, tm.tm_hour);
    put_i32(addr + 12, tm.tm_mday);
    put_i32(addr + 16, tm.tm_mon);
    put_i32(addr + 20, tm.tm_year);
    put_i32(addr + 24, tm.tm_wday);
    put_i32(addr + 28, tm.tm_yday);
}

unsafe fn write_tm9(addr: u32, tm: &libc::tm) {
    unsafe { write_tm8(addr, tm) };
    put_i32(addr + 32, tm.tm_isdst);
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env__gmtime_js(time_s: i64, tm_ptr: u32) -> i32 {
    let mut tm: libc::tm = unsafe { core::mem::zeroed() };
    let t = time_s as libc::time_t;
    if unsafe { libc::gmtime_r(&t, &mut tm) }.is_null() {
        return 1;
    }
    unsafe { write_tm8(tm_ptr, &tm) };
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env__localtime_js(time_s: i64, tm_ptr: u32) -> i32 {
    let mut tm: libc::tm = unsafe { core::mem::zeroed() };
    let t = time_s as libc::time_t;
    if unsafe { libc::localtime_r(&t, &mut tm) }.is_null() {
        return 1;
    }
    unsafe { write_tm9(tm_ptr, &tm) };
    put_i32(tm_ptr + 36, tm.tm_gmtoff as i32);
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env__mktime_js(tm_ptr: u32) -> i64 {
    let mut tm: libc::tm = unsafe { core::mem::zeroed() };
    tm.tm_sec = unsafe { get_i32(tm_ptr) };
    tm.tm_min = unsafe { get_i32(tm_ptr + 4) };
    tm.tm_hour = unsafe { get_i32(tm_ptr + 8) };
    tm.tm_mday = unsafe { get_i32(tm_ptr + 12) };
    tm.tm_mon = unsafe { get_i32(tm_ptr + 16) };
    tm.tm_year = unsafe { get_i32(tm_ptr + 20) };
    tm.tm_wday = unsafe { get_i32(tm_ptr + 24) };
    tm.tm_yday = unsafe { get_i32(tm_ptr + 28) };
    tm.tm_isdst = unsafe { get_i32(tm_ptr + 32) };
    let t = unsafe { libc::mktime(&mut tm) };
    if t == -1 {
        return -1;
    }
    unsafe { write_tm9(tm_ptr, &tm) };
    t as i64
}

fn offset_minutes(t: libc::time_t) -> i64 {
    let mut tm: libc::tm = unsafe { core::mem::zeroed() };
    if unsafe { libc::localtime_r(&t, &mut tm) }.is_null() {
        return 0;
    }
    -tm.tm_gmtoff / 60
}

fn format_utc_name(minutes_west: i64) -> String {
    let a = minutes_west.abs();
    let sign = if minutes_west > 0 { '-' } else { '+' };
    format!("UTC{sign}{:02}{:02}", a / 60, a % 60)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env__tzset_js(
    timezone_ptr: u32,
    daylight_ptr: u32,
    tzname_ptr: u32,
    tzname_buf: u32,
) {
    unsafe { tzset() };
    let now = unsafe { libc::time(core::ptr::null_mut()) };
    let mut lt: libc::tm = unsafe { core::mem::zeroed() };
    let mut year = 1970i32;
    if !unsafe { libc::localtime_r(&now, &mut lt) }.is_null() {
        year = lt.tm_year + 1900;
    }
    let mut jan: libc::tm = unsafe { core::mem::zeroed() };
    jan.tm_year = year - 1900;
    jan.tm_mday = 1;
    jan.tm_isdst = -1;
    let mut jul = jan;
    jul.tm_mon = 6;
    let winter = offset_minutes(unsafe { libc::mktime(&mut jan) });
    let summer = offset_minutes(unsafe { libc::mktime(&mut jul) });
    put_i32(timezone_ptr, (winter * 60) as i32);
    put_i32(daylight_ptr, if summer != winter { 1 } else { 0 });
    if tzname_ptr == 0 || tzname_buf == 0 {
        return;
    }
    let winter_name = format_utc_name(winter);
    let summer_name = format_utc_name(summer);
    let (first, second) = if summer < winter {
        (&winter_name, &summer_name)
    } else {
        (&summer_name, &winter_name)
    };
    let total = first.len() + 1 + second.len() + 1;
    if let Some(buf) = unsafe { guest_ptr(tzname_buf, total) } {
        unsafe {
            core::ptr::copy_nonoverlapping(first.as_ptr(), buf, first.len() + 1);
            core::ptr::copy_nonoverlapping(second.as_ptr(), buf.add(17), second.len() + 1);
        }
        write_guest_u32(tzname_ptr, tzname_buf);
        write_guest_u32(tzname_ptr + 4, tzname_buf + 17);
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env_emscripten_outn(ptr: u32, len: u32) {
    use std::io::Write;
    if let Some(src) = unsafe { guest_ptr(ptr, len as usize) } {
        let bytes = unsafe { core::slice::from_raw_parts(src, len as usize) };
        let _ = std::io::stdout().write_all(bytes);
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env_emscripten_errn(ptr: u32, len: u32) {
    use std::io::Write;
    if let Some(src) = unsafe { guest_ptr(ptr, len as usize) } {
        let bytes = unsafe { core::slice::from_raw_parts(src, len as usize) };
        let _ = std::io::stderr().write_all(bytes);
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env_emscripten_runtime_keepalive_push() {
    // A joined client's HTTP worker calls this once, immediately
    // before its emscripten_start_fetch burst (src/misc_imports.c).
    let main = unsafe { wasm_pthread_self() } == MAIN_PTR.load(Ordering::Relaxed);
    eprintln!("[keep] keepalive_push main={}", main as i32);
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env_js_web_client_page_visible() -> i32 {
    1
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env_js_keyboard_layout_status() -> i32 {
    1
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env_emscripten_get_device_pixel_ratio() -> f64 {
    1.0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env_get_effective_device_pixel_ratio() -> f64 {
    1.0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env_has_keyboard() -> i32 {
    1
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env_has_mouse() -> i32 {
    1
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env_is_mobile_browser() -> i32 {
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env_is_touch_mobile() -> i32 {
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env_is_touch_screen_device() -> i32 {
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env_emscripten_get_num_gamepads() -> i32 {
    0
}

// Canvas size state (src/window_sdl.c initials 1280x720; the
// setter records the guest's size, there is no window to resize).
static CANVAS_W: AtomicU32 = AtomicU32::new(1280);
static CANVAS_H: AtomicU32 = AtomicU32::new(720);

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env_emscripten_set_canvas_element_size(
    _target: u32,
    width: u32,
    height: u32,
) -> i32 {
    if width > 1 && height > 1 {
        CANVAS_W.store(width, Ordering::Relaxed);
        CANVAS_H.store(height, Ordering::Relaxed);
    }
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env_emscripten_get_element_css_size(
    _target: u32,
    width_ptr: u32,
    height_ptr: u32,
) -> i32 {
    let w = CANVAS_W.load(Ordering::Relaxed) as f64;
    let h = CANVAS_H.load(Ordering::Relaxed) as f64;
    let _ = unsafe { guest_write(width_ptr, &w.to_le_bytes()) };
    let _ = unsafe { guest_write(height_ptr, &h.to_le_bytes()) };
    0
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env_emscripten_get_canvas_element_size(
    _target: u32,
    width_ptr: u32,
    height_ptr: u32,
) -> i32 {
    write_guest_u32(width_ptr, CANVAS_W.load(Ordering::Relaxed));
    write_guest_u32(height_ptr, CANVAS_H.load(Ordering::Relaxed));
    0
}

// Crash reporting (src/host_info.c; backtrace omitted, see the
// section comment).
static CRASH_ATTRS: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());

fn crash_log_line(msg: &str) {
    use std::io::Write;
    let _ = std::io::stderr().write_all(msg.as_bytes());
    let path = match std::env::var("WC_CRASH_LOG") {
        Ok(v) if !v.is_empty() => v,
        _ => "weblox-crash.log".to_string(),
    };
    if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(&path) {
        let now = unsafe { libc::time(core::ptr::null_mut()) };
        let mut tm: libc::tm = unsafe { core::mem::zeroed() };
        if !unsafe { libc::localtime_r(&now, &mut tm) }.is_null() {
            let _ = write!(
                file,
                "[{:04}-{:02}-{:02} {:02}:{:02}:{:02}] ",
                tm.tm_year + 1900,
                tm.tm_mon + 1,
                tm.tm_mday,
                tm.tm_hour,
                tm.tm_min,
                tm.tm_sec
            );
        }
        let _ = file.write_all(msg.as_bytes());
    }
}

fn truncate_chars(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env_set_crash_attribute(key_ptr: u32, value_ptr: u32) {
    let key = guest_str(key_ptr);
    if key.is_empty() {
        return;
    }
    let value = guest_str(value_ptr);
    crash_log_line(&format!("[host] crash attribute {key}={value}\n"));
    let mut attrs = CRASH_ATTRS.lock().unwrap();
    let key = truncate_chars(&key, 47);
    let value = truncate_chars(&value, 159);
    if let Some(slot) = attrs.iter_mut().find(|(k, _)| *k == key) {
        slot.1 = value;
    } else if attrs.len() < 8 {
        attrs.push((key, value));
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env_report_crash(a: u32, b: u32, _c: u32, d: u32, _e: u32) {
    crash_log_line(&format!(
        "[host] crash: {} / {} / {}\n",
        guest_str(a),
        guest_str(b),
        guest_str(d)
    ));
    let attrs = CRASH_ATTRS.lock().unwrap().clone();
    for (key, value) in attrs.iter() {
        crash_log_line(&format!("[host] crash attribute {key}={value}\n"));
    }
}
