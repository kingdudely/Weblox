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

fn dlog(args: core::fmt::Arguments<'_>) {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if *ON.get_or_init(|| std::env::var_os("DRIVER_LOG").is_some()) {
        use std::io::Write;
        let _ = std::io::stderr().write_fmt(args);
    }
}

// ---------------------------------------------------------------------------
// Memory grow: the reservation already spans the whole memory32 space
// (PROT_NONE); growing commits more of it RW.
// ---------------------------------------------------------------------------

#[unsafe(no_mangle)]
pub unsafe extern "C" fn weblox_memory_grow(delta: i32) -> i32 {
    let len = mem_len();
    let prev_pages = (len / PAGE_SIZE) as i64;
    if delta < 0 {
        return -1;
    }
    let new_len = len + (delta as u64) * PAGE_SIZE;
    if new_len > (1u64 << 32) {
        return -1;
    }
    if new_len > len {
        let base = mem_base();
        if base.is_null() {
            return -1;
        }
        let rc = unsafe {
            libc::mprotect(
                base.add(len as usize) as *mut c_void,
                (new_len - len) as usize,
                libc::PROT_READ | libc::PROT_WRITE,
            )
        };
        if rc != 0 {
            return -1;
        }
        unsafe { weblox_memory_len = new_len };
    }
    prev_pages as i32
}

// ---------------------------------------------------------------------------
// WASI snapshot_preview1 (adapted from weblox-engine/src/wasi.rs)
// ---------------------------------------------------------------------------

const WASI_ESUCCESS: u32 = 0;
const WASI_EIO: u32 = 29;

#[unsafe(no_mangle)]
pub unsafe extern "C" fn wasi_snapshot_preview1_clock_time_get(
    _clock_id: u32,
    _precision: u64,
    out_ptr: u32,
) -> u32 {
    let ns = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(0);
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

/// Run up to PUMP_LIMIT queued callbacks on this stack; returns
/// how many guest callbacks ran. Null descriptor slots are
/// skipped (logged), mirroring the Rust host's hole handling
/// intent without its instance-based fill step.
pub fn drain_queue() -> usize {
    let mut ran = 0usize;
    for _ in 0..PUMP_LIMIT {
        let Some((fn_index, arg)) = queue_pop() else {
            break;
        };
        if fn_index == MAILBOX_FN {
            MAILBOX_PENDING.store(false, Ordering::Relaxed);
            dlog(format_args!("[def] mailbox sentinel drained\n"));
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
    // Adapted from the Rust host (which checks against its
    // max-reserved g_mem.size): our reservation spans the full
    // address space PROT_NONE, so granting = committing RW
    // pages up to `want` (page-rounded), exactly like
    // weblox_memory_grow. Deny only beyond 4 GiB.
    let want = want as u64;
    let len = mem_len();
    if want <= len {
        return 1;
    }
    let rounded = (want + PAGE_SIZE - 1) / PAGE_SIZE * PAGE_SIZE;
    if rounded > (1u64 << 32) {
        eprintln!("[host] resize_heap({want}) denied");
        return 0;
    }
    let base = mem_base();
    if base.is_null() {
        return 0;
    }
    let rc = unsafe {
        libc::mprotect(
            base.add(len as usize) as *mut c_void,
            (rounded - len) as usize,
            libc::PROT_READ | libc::PROT_WRITE,
        )
    };
    if rc != 0 {
        eprintln!("[host] resize_heap({want}) mprotect failed");
        return 0;
    }
    unsafe { weblox_memory_len = rounded };
    1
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
    unsafe { wait_for_value(address as u32, expected as u64, timeout, 4) }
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
    unsafe { wait_for_value(address as u32, expected, timeout, 8) }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn weblox_mem_atomic_notify(address: u64, count: u32) -> u32 {
    wake_matching(address as u32, count)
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
    if ensure(id, true).is_none() {
        return;
    }
    // Main-thread path (Rust host): arm, run a loop turn, return.
    drain_queue();
    let mut boxes = REGISTRY.lock().unwrap();
    if let Some(mailbox) = boxes.iter_mut().find(|b| b.used && b.id == id) {
        mailbox.sig = false;
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env__emscripten_notify_mailbox_postmessage(
    target: u32,
    self_id: u32,
) {
    if target == 0 || target == MAIN_ID.load(Ordering::Relaxed) || target == self_id {
        // Single-threaded driver: every post is a local turn.
        mailbox_pending();
        return;
    }
    signal(target);
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env__emscripten_thread_cleanup(id: u32) {
    signal(id);
    cleanup_box(id);
}

// ---------------------------------------------------------------------------
// Thread init (adapted from weblox-engine/src/thread.rs +
// deferred::fill_funcrefs intent): observable guest-visible
// effect is the TCB started flag; the guarded thread/tls init
// calls need a guest-call path and are deferred (logged).
// ---------------------------------------------------------------------------

const TCB_STARTED: u32 = 112;
static MAIN_PTR: AtomicU32 = AtomicU32::new(0);

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env__emscripten_init_main_thread_js(ptr: u32) {
    MAIN_PTR.store(ptr, Ordering::Release);
    unsafe { write_guest_u32(ptr.wrapping_add(TCB_STARTED), 1) };
    dlog(format_args!(
        "[thread] main-thread-js initialized ptr={ptr} (guarded inits deferred)\n"
    ));
}

pub fn main_ptr() -> u32 {
    MAIN_PTR.load(Ordering::Relaxed)
}

// ---------------------------------------------------------------------------
// Clocks (emscripten_get_now = monotonic seconds as f64;
// emscripten_date_now = Date.now() milliseconds as f64).
// ---------------------------------------------------------------------------

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env_emscripten_get_now() -> f64 {
    static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_secs_f64()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env_emscripten_date_now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64() * 1000.0)
        .unwrap_or(0.0)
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

fn random_u32() -> u32 {
    let mut b = [0u8; 4];
    use std::io::Read;
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        let _ = f.read_exact(&mut b);
    }
    u32::from_le_bytes(b)
}

/// guest.h guest_str: NUL-terminated view, "" if invalid/unterminated.
fn guest_str(address: u32) -> String {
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
