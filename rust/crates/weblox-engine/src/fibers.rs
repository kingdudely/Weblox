//! JSPI-style fibres for the pure-Rust host: the port of `src/fibers.c`.
//!
//! Only the machine-stack switch comes from a crate (`corosensei`, see
//! `docs/RUST-REWRITE.md#stack-switching-which-crate-replaces-minicoro`).
//! Everything wasm-specific is here: the trap buffer / unwind target / active
//! exception capture, the guest shadow-stack window, the continuation-key
//! registry, park/resume and the host-stack guards.
//!
//! `rt-shim.c` is the one C file in this crate.  `g_wasm_rt_jmp_buf` is
//! `WASM_RT_THREAD_LOCAL`, and stable Rust cannot address a C thread-local:
//! bindgen can only emit a plain `extern` static, whose address is the symbol's
//! TLS offset, not this thread's storage.  The shim also keeps `setjmp` in a
//! frame that outlives the wasm call (`weblox_rt_try`), which a Rust helper
//! function cannot do because it returns before the call.
//!
//! Threading model: one `ThreadState` per thread, reached through a raw pointer
//! so no Rust reference is held across a stack switch.  Fibres are `!Send` and
//! are only resumed from the native host stack.

use core::cell::{Cell, UnsafeCell};
use core::ffi::{c_int, c_void};
use core::ptr::{self, null_mut};
use std::sync::OnceLock;
use std::thread::{self, ThreadId};

use corosensei::stack::DefaultStack;
use corosensei::{Coroutine, Yielder};

use crate::sys;

/// C `fstate`.  `Running` is also the state of a fibre that has never run.
#[derive(Clone, Copy, PartialEq, Eq)]
enum FState {
    Free,
    Running,
    WaitCreate,
    WaitTransfer,
    /// Parked by an async futex wait, not a fibre transfer.
    Parked,
    Dead,
}

/// Largest `jmp_buf` any supported ABI carries (MSVC x64 `_JUMP_BUFFER` is 256
/// bytes).  The actual size comes from `weblox_rt_trap_buffer_size()` and is
/// checked in [`init`]; nothing indexes past `trap_len`.
const TRAP_BUF_MAX: usize = 512;

/// `WASM_EXN_MAX_SIZE` from `wasm-rt-exceptions.h`.
const WASM_EXN_MAX_SIZE: usize = 256;

const FIBER_LIMIT: usize = 1024;
/// WebClient's Lua startup recurses far deeper than a normal wasm module.
/// These are virtual reservations; `DefaultStack` commits pages on demand.
const GUEST_STACK_SIZE: usize = 128 * 1024 * 1024;
const ROOT_STACK_SIZE: usize = 64 * 1024 * 1024;
/// A "live stack" larger than this is not a real one; do not allocate for it.
const MAX_SAVED_STACK: u32 = 16 << 20;

type Co = Coroutine<(), (), (), DefaultStack>;
type YielderRef = *const Yielder<(), ()>;

/// WABT keeps these in thread-local storage.  A suspended C stack must own a
/// copy, otherwise a trap in one fibre longjmps into another one.
#[derive(Clone, Copy)]
struct RuntimeState {
    trap_buffer: [u8; TRAP_BUF_MAX],
    trap_len: usize,
    unwind_target: *mut c_void,
    exception_tag: sys::wasm_rt_tag_t,
    exception_size: u32,
    exception_data: [u8; WASM_EXN_MAX_SIZE],
}

impl RuntimeState {
    const fn fresh() -> Self {
        Self {
            trap_buffer: [0; TRAP_BUF_MAX],
            trap_len: 0,
            unwind_target: null_mut(),
            exception_tag: ptr::null(),
            exception_size: 0,
            exception_data: [0; WASM_EXN_MAX_SIZE],
        }
    }
}

struct Fiber {
    co: Option<Co>,
    /// `&Yielder` handed to the coroutine closure; valid while the coroutine
    /// is suspended.  `switch_away` needs it outside the closure's frame.
    yielder: YielderRef,
    inst: *mut sys::w2c_WebClient,
    /// Resumption key while suspended.
    key: u32,
    /// Value delivered by whoever resumes us.
    result: u32,
    state: FState,
    used: bool,
    root: bool,
    /// Guest fibre body finished.
    dead: bool,
    done: bool,
    threw: bool,
    trap: sys::wasm_rt_trap_t,
    failed_tag: sys::wasm_rt_tag_t,
    failed_size: u32,
    failed_data: [u8; WASM_EXN_MAX_SIZE],
    /// Key of the creator of a guest fibre.
    create_resumption: u32,
    /// Stack that called create (may be the host).
    creator: *mut Fiber,
    prev_state: FState,
    prev_key: u32,
    /// Synthetic id used in park logs.
    park_key: u32,
    entry: u32,
    arg: u32,
    fn_ptr: Option<unsafe extern "C" fn(*mut c_void)>,
    fn_arg: *mut c_void,
    guest_sp: u32,
    guest_base: u32,
    guest_end: u32,
    /// JSPI keeps a suspended fibre's stack private.  Here every fibre shares
    /// one linear-memory window, so the live bytes are copied out on suspend
    /// and restored on resume.
    saved_stack: Vec<u8>,
    saved_sp: u32,
    saved_len: u32,
    rt: RuntimeState,
    next: *mut Fiber,
}

impl Fiber {
    const fn new() -> Self {
        Self {
            co: None,
            yielder: ptr::null(),
            inst: null_mut(),
            key: 0,
            result: 0,
            state: FState::Free,
            used: false,
            root: false,
            dead: false,
            done: false,
            threw: false,
            trap: 0,
            failed_tag: ptr::null(),
            failed_size: 0,
            failed_data: [0; WASM_EXN_MAX_SIZE],
            create_resumption: 0,
            creator: null_mut(),
            prev_state: FState::Free,
            prev_key: 0,
            park_key: 0,
            entry: 0,
            arg: 0,
            fn_ptr: None,
            fn_arg: null_mut(),
            guest_sp: 0,
            guest_base: 0,
            guest_end: 0,
            saved_stack: Vec::new(),
            saved_sp: 0,
            saved_len: 0,
            rt: RuntimeState::fresh(),
            next: null_mut(),
        }
    }
}

struct ThreadState {
    /// The native host stack as a first-class continuation.
    host: Fiber,
    current: *mut Fiber,
    /// Fibre chosen by the one that just yielded.
    next: *mut Fiber,
    /// This thread's whole continuation registry.
    list: *mut Fiber,
    root: *mut Fiber,
    inst: *mut sys::w2c_WebClient,
    main_thread: Option<ThreadId>,
    initialized: bool,
    root_mode: bool,
    park_seq: u32,
}

impl ThreadState {
    const fn new() -> Self {
        Self {
            host: Fiber::new(),
            current: ptr::null_mut(),
            next: null_mut(),
            list: null_mut(),
            root: null_mut(),
            inst: null_mut(),
            main_thread: None,
            initialized: false,
            root_mode: false,
            park_seq: 0,
        }
    }
}

thread_local! {
    static FT: UnsafeCell<ThreadState> = const { UnsafeCell::new(ThreadState::new()) };
    /// Set on a thread whose wasm called `emscripten_exit_with_live_runtime`.
    static LIVE_RUNTIME: Cell<bool> = const { Cell::new(false) };
}

/// Set once by the first thread that initialises; workers copy it.
static PROCESS_MAIN: OnceLock<ThreadId> = OnceLock::new();

// ---------------------------------------------------------------------------
// The C seam
// ---------------------------------------------------------------------------

unsafe extern "C" {
    fn weblox_rt_trap_buffer_size() -> usize;
    fn weblox_rt_trap_save(out: *mut c_void, cap: usize) -> usize;
    fn weblox_rt_trap_load(input: *const c_void, cap: usize) -> usize;
    fn weblox_rt_try(body: Option<unsafe extern "C" fn(*mut c_void)>, arg: *mut c_void) -> c_int;
}

// ---------------------------------------------------------------------------
// Small helpers
// ---------------------------------------------------------------------------

fn log(args: core::fmt::Arguments<'_>) {
    use std::io::Write;
    // Never panic on a fibre: a Rust panic would unwind through the C runtime.
    let _ = std::io::stderr().write_fmt(args);
}

macro_rules! fiblog {
    ($($arg:tt)*) => { log(format_args!($($arg)*)) };
}

fn verbose() -> bool {
    static CACHED: OnceLock<bool> = OnceLock::new();
    *CACHED.get_or_init(|| std::env::var_os("WC_FIB").is_some())
}

fn stack_save_enabled() -> bool {
    static CACHED: OnceLock<bool> = OnceLock::new();
    *CACHED.get_or_init(|| std::env::var_os("WC_NO_FIB_STACK_SAVE").is_none())
}

#[inline]
fn ft() -> *mut ThreadState {
    FT.with(|state| state.get())
}

#[inline]
unsafe fn host() -> *mut Fiber {
    &raw mut (*ft()).host
}

/// The running fibre, or the host pseudo-fibre.
#[inline]
unsafe fn current() -> *mut Fiber {
    let state = ft();
    if (*state).current.is_null() {
        &raw mut (*state).host
    } else {
        (*state).current
    }
}

#[inline]
unsafe fn guest_size() -> u64 {
    crate::g_mem.size
}

/// Validate a guest address range, like `guest_ptr()` in the C host.
pub unsafe fn guest_bytes(address: u32, len: u32) -> Option<*mut u8> {
    let data = crate::g_mem.data as *mut u8;
    let size = guest_size() as usize;
    let at = address as usize;
    let n = len as usize;
    if data.is_null() || at > size || n > size - at {
        return None;
    }
    Some(data.add(at))
}

unsafe fn wasm_strerror(trap: sys::wasm_rt_trap_t) -> String {
    let text = sys::wasm_rt_strerror(trap);
    if text.is_null() {
        return format!("trap {trap}");
    }
    std::ffi::CStr::from_ptr(text)
        .to_string_lossy()
        .into_owned()
}

// ---------------------------------------------------------------------------
// Runtime capture / restore
// ---------------------------------------------------------------------------

unsafe fn capture(state: *mut RuntimeState) {
    let state = &mut *state;
    state.trap_len = weblox_rt_trap_save(state.trap_buffer.as_mut_ptr().cast(), TRAP_BUF_MAX);
    if state.trap_len == 0 {
        fiblog!(
            "[fib] jmp_buf of {} bytes does not fit {} bytes\n",
            weblox_rt_trap_buffer_size(),
            TRAP_BUF_MAX
        );
    }
    state.unwind_target = sys::wasm_rt_get_unwind_target().cast();
    state.exception_tag = sys::wasm_rt_exception_tag();
    state.exception_size = sys::wasm_rt_exception_size();
    if state.exception_size as usize > WASM_EXN_MAX_SIZE {
        state.exception_size = WASM_EXN_MAX_SIZE as u32;
    }
    if state.exception_size != 0 {
        let src = sys::wasm_rt_exception() as *const u8;
        if !src.is_null() {
            ptr::copy_nonoverlapping(
                src,
                state.exception_data.as_mut_ptr(),
                state.exception_size as usize,
            );
        }
    }
}

unsafe fn restore(state: &RuntimeState) {
    // A fresh fibre's buffer is all zeros, which C copies too: `initialized`
    // stays false, so a trap before the fibre's own setjmp aborts instead of
    // jumping into another fibre's frame.
    if weblox_rt_trap_load(state.trap_buffer.as_ptr().cast(), TRAP_BUF_MAX) == 0 && verbose() {
        fiblog!("[fib] trap buffer does not fit; not restored\n");
    }
    sys::wasm_rt_set_unwind_target(state.unwind_target.cast());
    sys::wasm_rt_load_exception(
        state.exception_tag,
        state.exception_size,
        if state.exception_size != 0 {
            state.exception_data.as_ptr().cast()
        } else {
            ptr::null()
        },
    );
}

// ---------------------------------------------------------------------------
// Guest shadow-stack windows
// ---------------------------------------------------------------------------

/// Only the stack pointer moves with execution.  For a real fibre `base`/`end`
/// are its own fixed window: the instance's g7/g6 describe whichever window is
/// installed, so copying them here made a root inherit a guest fibre's limits
/// (measured 2026-12-05).  The host pseudo-fibre is the exception: its window
/// *is* the thread's main stack, so it re-reads the limits on every return.
unsafe fn capture_guest(fiber: *mut Fiber) {
    if fiber.is_null() || (*fiber).inst.is_null() {
        return;
    }
    (*fiber).guest_sp = sys::w2c_WebClient_get_stack_ptr((*fiber).inst);
    if fiber == host() {
        (*fiber).guest_base = sys::w2c_WebClient_get_stack_base((*fiber).inst);
        (*fiber).guest_end = sys::w2c_WebClient_get_stack_end((*fiber).inst);
    }
}

unsafe fn restore_guest(fiber: *const Fiber) {
    if fiber.is_null() || (*fiber).inst.is_null() {
        return;
    }
    // The host stack has no saved window until it leaves for a fibre.  Before
    // that the fresh instance's own shadow-stack limits must be left alone.
    if (*fiber).guest_base == 0 && (*fiber).guest_end == 0 {
        return;
    }
    sys::w2c_WebClient_set_stack_limits((*fiber).inst, (*fiber).guest_base, (*fiber).guest_end);
    sys::w2c_WebClient_set_stack_ptr((*fiber).inst, (*fiber).guest_sp);
}

/// A fibre that is not running must not lose its stack bytes: host callbacks
/// run engine code on the host stack while another fibre is parked, and their
/// frames grow down through the parked fibre's live region (measured
/// 2026-12-05).  JSPI copies a suspended fibre's stack out and back.
unsafe fn save_guest_stack(fiber: *mut Fiber) {
    if !stack_save_enabled() || fiber.is_null() {
        return;
    }
    // Only a root runs on the thread's main stack, whose top is also where host
    // callbacks allocate; engine guest fibres have their own window.
    if !(*fiber).root || (*fiber).co.is_none() || (*fiber).inst.is_null() {
        return;
    }
    // Workers are not copied: the engine writes into a parked worker root's
    // frame, and copying pre-suspend bytes back over those writes made the
    // resumed start routine trap (measured 2026-12-05).
    if !on_main_thread() || (*fiber).dead || (*fiber).state == FState::Dead {
        return;
    }
    let sp = sys::w2c_WebClient_get_stack_ptr((*fiber).inst);
    let mut base = (*fiber).guest_base;
    if base == 0 {
        base = sys::w2c_WebClient_get_stack_base((*fiber).inst);
    }
    if base == 0 || sp >= base {
        return;
    }
    let len = base - sp;
    if len > MAX_SAVED_STACK {
        return;
    }
    let Some(src) = guest_bytes(sp, len) else {
        return;
    };
    (*fiber).saved_stack.resize(len as usize, 0);
    ptr::copy_nonoverlapping(src, (*fiber).saved_stack.as_mut_ptr(), len as usize);
    (*fiber).saved_sp = sp;
    (*fiber).saved_len = len;
    if verbose() {
        fiblog!("[fib] save key={} sp={} len={}\n", (*fiber).key, sp, len);
    }
}

unsafe fn restore_guest_stack(fiber: *mut Fiber) {
    if !stack_save_enabled() || fiber.is_null() || (*fiber).saved_len == 0 {
        return;
    }
    if !(*fiber).root || (*fiber).inst.is_null() || !on_main_thread() {
        return;
    }
    if let Some(dst) = guest_bytes((*fiber).saved_sp, (*fiber).saved_len) {
        ptr::copy_nonoverlapping(
            (*fiber).saved_stack.as_ptr(),
            dst,
            (*fiber).saved_len as usize,
        );
    }
    if verbose() {
        fiblog!(
            "[fib] restore key={} sp={} len={}\n",
            (*fiber).key,
            (*fiber).saved_sp,
            (*fiber).saved_len
        );
    }
    (*fiber).saved_len = 0;
}

unsafe fn free_guest_stack(fiber: *mut Fiber) {
    if fiber.is_null() {
        return;
    }
    (*fiber).saved_stack = Vec::new();
    (*fiber).saved_sp = 0;
    (*fiber).saved_len = 0;
}

// ---------------------------------------------------------------------------
// Registry
// ---------------------------------------------------------------------------

/// Keys live in this thread's registry only: a worker must never resolve a
/// continuation created by the main thread (or another worker).
unsafe fn lookup(key: u32) -> *mut Fiber {
    if key == 0 {
        return null_mut();
    }
    let mut fiber = (*ft()).list;
    while !fiber.is_null() {
        let candidate = fiber;
        fiber = (*candidate).next;
        if (*candidate).used
            && (*candidate).state != FState::Running
            && (*candidate).state != FState::Free
            && (*candidate).state != FState::Parked
            && (*candidate).key == key
            && ((*candidate).inst.is_null()
                || (*ft()).inst.is_null()
                || (*candidate).inst == (*ft()).inst)
        {
            return candidate;
        }
    }
    null_mut()
}

unsafe fn unlink_fiber(fiber: *mut Fiber) {
    let mut link: *mut *mut Fiber = &raw mut (*ft()).list;
    while !(*link).is_null() && *link != fiber {
        link = &raw mut (**link).next;
    }
    if !(*link).is_null() {
        *link = (*fiber).next;
    }
}

unsafe fn alloc_fiber() -> *mut Fiber {
    let mut count = 0usize;
    let mut walk = (*ft()).list;
    while !walk.is_null() {
        count += 1;
        walk = (*walk).next;
    }
    if count >= FIBER_LIMIT {
        return null_mut();
    }
    let fiber = Box::into_raw(Box::new(Fiber::new()));
    (*fiber).next = (*ft()).list;
    (*ft()).list = fiber;
    (*fiber).used = true;
    (*fiber).state = FState::Running;
    (*fiber).rt = RuntimeState::fresh();
    fiber
}

// ---------------------------------------------------------------------------
// Switching
// ---------------------------------------------------------------------------

unsafe fn install_fiber(fiber: *mut Fiber) {
    restore(&(*fiber).rt);
    restore_guest(fiber);
    restore_guest_stack(fiber);
    (*ft()).current = fiber;
}

unsafe fn install_host() {
    let state = ft();
    restore(&(*state).host.rt);
    restore_guest(host());
    (*state).current = host();
}

/// Drop a coroutine that is suspended at a yield.  `force_reset` is the
/// longjmp-equivalent teardown: the fibre's native stack is abandoned, not
/// unwound, and none of the objects on it are dropped (same as `mco_destroy`).
unsafe fn reap(fiber: *mut Fiber) {
    if let Some(mut co) = (*fiber).co.take() {
        if co.started() && !co.done() {
            co.force_reset();
        }
    }
}

/// The native host stack is the scheduler.  Resume fibre after fibre until
/// control comes back to the host (a root finished or parked with no work).
unsafe fn host_dispatch(first: *mut Fiber) {
    let mut next = first;
    while !next.is_null() && next != host() {
        let fiber = next;

        capture(&raw mut (*ft()).host.rt);
        capture_guest(host());
        install_fiber(fiber);

        let Some(co) = (*fiber).co.as_mut() else {
            fiblog!("[fib] host dispatch reached a fibre without a coroutine\n");
            install_host();
            break;
        };
        if co.done() {
            fiblog!("[fib] resume target is not suspended\n");
        } else {
            let _ = co.resume(());
        }

        next = (*ft()).next;
        (*ft()).next = null_mut();
        install_host();
    }
}

/// File the current continuation under `key`, hand `incoming` to `target`,
/// and wait for somebody to transfer back.  The return value is the `result`
/// installed by that resumer.
unsafe fn switch_away(target: *mut Fiber, key: u32, state: FState, incoming: u32) -> u32 {
    let self_ = current();
    let mut target = target;
    if !target.is_null() && ((*target).done || (*target).dead || target == self_) {
        fiblog!("[fib] stale resume target, falling back to host\n");
        target = host();
    }
    if !target.is_null() && (*target).co.is_some() {
        let done = (*target).co.as_ref().is_some_and(|co| co.done());
        if done {
            fiblog!("[fib] resume target is not suspended\n");
            target = host();
        }
    }

    capture(&raw mut (*self_).rt);
    capture_guest(self_);
    save_guest_stack(self_);
    (*self_).key = key;
    (*self_).state = state;
    if verbose() {
        fiblog!(
            "[fib] switch key={} -> key={} state={}\n",
            key,
            if target.is_null() { 0 } else { (*target).key },
            state as u32
        );
    }
    if !target.is_null() {
        (*target).result = incoming;
        (*target).state = FState::Running;
        (*target).key = 0;
    }

    let yielder = (*self_).yielder;
    if (*self_).co.is_some() {
        (*ft()).next = target;
        // Safe: `yielder` points at the `&Yielder` passed to this fibre's
        // closure and stays valid while the fibre is suspended.
        if !yielder.is_null() {
            (*yielder).suspend(());
        }
    } else {
        host_dispatch(target);
    }

    if (*self_).trap != sys::wasm_rt_trap_t_WASM_RT_TRAP_NONE {
        let trap = (*self_).trap;
        (*self_).trap = sys::wasm_rt_trap_t_WASM_RT_TRAP_NONE;
        if trap == sys::wasm_rt_trap_t_WASM_RT_TRAP_UNCAUGHT_EXCEPTION {
            sys::wasm_rt_load_exception(
                (*self_).failed_tag,
                (*self_).failed_size,
                if (*self_).failed_size != 0 {
                    (*self_).failed_data.as_ptr().cast()
                } else {
                    ptr::null()
                },
            );
        }
        sys::wasm_rt_trap(trap);
    }
    (*self_).result
}

// ---------------------------------------------------------------------------
// Fibre bodies
// ---------------------------------------------------------------------------

unsafe fn report_trap(fiber: *mut Fiber, trap: sys::wasm_rt_trap_t) {
    if trap == sys::wasm_rt_trap_t_WASM_RT_TRAP_NONE {
        return;
    }
    (*fiber).trap = trap;
    (*fiber).threw = true;
    if trap == sys::wasm_rt_trap_t_WASM_RT_TRAP_UNCAUGHT_EXCEPTION {
        let mut size = sys::wasm_rt_exception_size();
        if size as usize > WASM_EXN_MAX_SIZE {
            size = WASM_EXN_MAX_SIZE as u32;
        }
        (*fiber).failed_tag = sys::wasm_rt_exception_tag();
        (*fiber).failed_size = size;
        if size != 0 {
            let src = sys::wasm_rt_exception() as *const u8;
            if !src.is_null() {
                ptr::copy_nonoverlapping(src, (*fiber).failed_data.as_mut_ptr(), size as usize);
            }
        }
    }
    fiblog!(
        "[fib] wasm trap {} ({}) on {} key={} fn={} inst={:p}\n",
        wasm_strerror(trap),
        trap,
        if (*fiber).root { "root" } else { "guest" },
        (*fiber).key,
        (*fiber).fn_ptr.map_or(0, |f| f as usize),
        (*fiber).inst
    );
}

unsafe extern "C" fn guest_entry(arg: *mut c_void) {
    let fiber = arg as *mut Fiber;
    sys::w2c_WebClient_fiber_entry(
        (*fiber).inst,
        (*fiber).create_resumption,
        (*fiber).entry,
        (*fiber).arg,
    );
    fiblog!("[fib] fiber returned without transferring control\n");
}

unsafe extern "C" fn guest_body(arg: *mut c_void) {
    let fiber = arg as *mut Fiber;
    (*ft()).current = fiber;
    sys::wasm_rt_set_unwind_target(ptr::null_mut());
    sys::wasm_rt_load_exception(ptr::null(), 0, ptr::null());
    restore_guest(fiber);
    if verbose() {
        fiblog!(
            "[fib] entry key={} fn={} arg={}\n",
            (*fiber).create_resumption,
            (*fiber).entry,
            (*fiber).arg
        );
    }

    let mut trap = weblox_rt_try(Some(guest_entry), arg) as sys::wasm_rt_trap_t;
    if trap == sys::wasm_rt_trap_t_WASM_RT_TRAP_NONE {
        trap = sys::wasm_rt_trap_t_WASM_RT_TRAP_UNREACHABLE;
    }
    report_trap(fiber, trap);
    (*fiber).dead = true;
    (*fiber).state = FState::Dead;

    // The creator's key is the return path; deliver the trap (if any) to its
    // guard when that continuation resumes.
    let creator = (*fiber).creator;
    if !creator.is_null() {
        report_trap(creator, trap);
    }
    switch_away(
        creator,
        0,
        FState::Dead,
        if trap == sys::wasm_rt_trap_t_WASM_RT_TRAP_NONE {
            0
        } else {
            1
        },
    );
    fiblog!("[fib] guest body fell through\n");
}

unsafe extern "C" fn root_entry(arg: *mut c_void) {
    let fiber = arg as *mut Fiber;
    if let Some(body) = (*fiber).fn_ptr {
        body((*fiber).fn_arg);
    }
}

unsafe extern "C" fn root_body(arg: *mut c_void) {
    let fiber = arg as *mut Fiber;
    (*ft()).current = fiber;
    sys::wasm_rt_set_unwind_target(ptr::null_mut());
    sys::wasm_rt_load_exception(ptr::null(), 0, ptr::null());
    restore_guest(fiber);

    let trap = weblox_rt_try(Some(root_entry), arg) as sys::wasm_rt_trap_t;
    report_trap(fiber, trap);
    (*fiber).done = true;
    if verbose() {
        fiblog!("[fib] root done threw={}\n", (*fiber).threw as u32);
    }
    // Hand control back to the host stack; do not save this finished stack.
    (*ft()).next = host();
    let yielder = (*fiber).yielder;
    if !yielder.is_null() {
        (*yielder).suspend(());
    }
}

// ---------------------------------------------------------------------------
// Init
// ---------------------------------------------------------------------------

unsafe fn init_thread(inst: *mut sys::w2c_WebClient, main_tid: ThreadId) {
    let state = ft();
    ptr::write(state, ThreadState::new());
    (*state).initialized = true;
    (*state).current = &raw mut (*state).host;
    (*state).main_thread = Some(main_tid);
    (*state).inst = inst;

    // The host stack is a first-class continuation: the engine creates a fibre
    // by filing a key for its creator and transferring to it.
    (*state).host.inst = inst;
    (*state).host.used = true;
    (*state).host.state = FState::Running;
    (*state).host.rt = RuntimeState::fresh();
    (*state).list = &raw mut (*state).host;

    // The per-thread parked-wait, deferred and mailbox state come with their
    // own ports, in the order recorded in docs/RUST-REWRITE.md: this call is
    // the place they initialise, matching `weblox_atomic_init()` and friends.
    let trap_size = weblox_rt_trap_buffer_size();
    if verbose() {
        fiblog!(
            "[fib] init main_tid={:?} trap_buf={}\n",
            main_tid,
            trap_size
        );
    }
}

/// Call once after `wasm_rt_init()`, before the first wasm call.  Idempotent.
pub unsafe fn init() {
    if (*ft()).initialized {
        return;
    }
    let tid = thread::current().id();
    let main_tid = *PROCESS_MAIN.get_or_init(|| tid);
    init_thread(crate::weblox_instance, main_tid);
}

/// Set up this (worker) thread's fibre registry.
pub unsafe fn init_worker(inst: *mut sys::w2c_WebClient) {
    if (*ft()).initialized {
        set_instance(inst);
        return;
    }
    let tid = thread::current().id();
    let main_tid = *PROCESS_MAIN.get_or_init(|| tid);
    init_thread(inst, main_tid);
}

pub unsafe fn set_instance(inst: *mut sys::w2c_WebClient) {
    (*ft()).inst = inst;
    (*ft()).host.inst = inst;
}

pub unsafe fn instance() -> *mut sys::w2c_WebClient {
    if (*ft()).inst.is_null() {
        crate::weblox_instance
    } else {
        (*ft()).inst
    }
}

pub fn on_main_thread() -> bool {
    unsafe {
        let state = ft();
        (*state).initialized && (*state).main_thread == Some(thread::current().id())
    }
}

pub fn on_host_stack() -> bool {
    unsafe {
        let state = ft();
        !(*state).initialized
            || (*state).current.is_null()
            || (*state).current == &raw mut (*state).host
    }
}

pub fn on_root() -> bool {
    unsafe {
        let state = ft();
        (*state).initialized
            && !(*state).current.is_null()
            && (*state).current != &raw mut (*state).host
            && (*(*state).current).root
    }
}

pub fn current_key() -> u32 {
    unsafe { (*current()).key }
}

pub fn current_handle() -> *mut c_void {
    unsafe { current().cast() }
}

pub fn last_park_key() -> u32 {
    unsafe { (*current()).park_key }
}

pub fn park_key(handle: *mut c_void) -> u32 {
    if handle.is_null() {
        0
    } else {
        unsafe { (*(handle as *mut Fiber)).park_key }
    }
}

pub fn has_suspended_root() -> bool {
    unsafe {
        let mut fiber = (*ft()).list;
        while !fiber.is_null() {
            if (*fiber).root && (*fiber).used && !(*fiber).done && (*fiber).state != FState::Running
            {
                return true;
            }
            fiber = (*fiber).next;
        }
        false
    }
}

pub fn live_runtime() -> bool {
    LIVE_RUNTIME.with(|v| v.get())
}

// ---------------------------------------------------------------------------
// Guarded host calls
// ---------------------------------------------------------------------------

/// Run `body(arg)` under a fresh WABT trap guard, with the caller's runtime
/// state saved and restored.  A trap is reported, never propagated: no longjmp
/// may escape while a host lock is held.
pub unsafe fn guarded_raw(body: unsafe extern "C" fn(*mut c_void), arg: *mut c_void) -> sys::wasm_rt_trap_t {
    let mut saved = RuntimeState::fresh();
    capture(&mut saved);
    let trap = weblox_rt_try(Some(body), arg) as sys::wasm_rt_trap_t;
    restore(&saved);
    if trap != sys::wasm_rt_trap_t_WASM_RT_TRAP_NONE {
        fiblog!("[fib] guarded call trapped: {}\n", wasm_strerror(trap));
    }
    trap
}

pub type InstBody = unsafe extern "C" fn(*mut sys::w2c_WebClient);

unsafe extern "C" fn guarded_entry(arg: *mut c_void) {
    let ctx = &*(arg as *const (InstBody, *mut sys::w2c_WebClient));
    (ctx.0)(ctx.1);
}

/// [`guarded_raw`] for a body that takes the instance.
pub unsafe fn guarded_call(
    inst: *mut sys::w2c_WebClient,
    body: InstBody,
) -> sys::wasm_rt_trap_t {
    let ctx = (body, inst);
    guarded_raw(guarded_entry, &ctx as *const _ as *mut c_void)
}

// ---------------------------------------------------------------------------
// Public switching API
// ---------------------------------------------------------------------------

/// Suspend the calling fibre at an async futex wait.  Unlike a transfer there
/// is no destination: control goes straight back to the host event loop.
pub unsafe fn park() -> u32 {
    let self_ = current();
    if (*self_).co.is_none() {
        return 0;
    }
    capture(&raw mut (*self_).rt);
    capture_guest(self_);
    save_guest_stack(self_);
    (*self_).prev_state = (*self_).state;
    (*self_).prev_key = (*self_).key;
    (*self_).state = FState::Parked;
    (*self_).key = 0;
    (*self_).result = 0;
    (*ft()).park_seq += 1;
    (*self_).park_key = 0xF000_0000 | (*ft()).park_seq;
    fiblog!(
        "[fib] park key={} prev={}\n",
        (*self_).park_key,
        (*self_).prev_key
    );
    (*ft()).next = host();
    let yielder = (*self_).yielder;
    if !yielder.is_null() {
        (*yielder).suspend(());
    }
    fiblog!(
        "[fib] resume key={} code={}\n",
        (*self_).park_key,
        (*self_).result
    );
    (*self_).result
}

/// Resume a fibre parked by [`park`] with a JS `Atomics.wait` result.  Must be
/// called from the host stack.
pub unsafe fn resume_parked(handle: *mut c_void, code: u32) {
    if handle.is_null() {
        return;
    }
    let fiber = handle as *mut Fiber;
    if (*fiber).co.is_none() || (*fiber).state != FState::Parked {
        return;
    }
    if !on_host_stack() {
        fiblog!(
            "[fib] deferred park resume key={} (called from fibre)\n",
            (*fiber).park_key
        );
        return;
    }
    fiblog!(
        "[fib] resume park key={} code={} root={}\n",
        (*fiber).park_key,
        code,
        (*fiber).root as u32
    );
    (*fiber).result = code;
    (*fiber).state = (*fiber).prev_state;
    (*fiber).key = (*fiber).prev_key;
    host_dispatch(fiber);
}

/// Run `body(arg)` on a fresh root fibre.  Returns an opaque handle (null on
/// allocation failure or when called from inside another fibre) that stays
/// valid until [`root_free`].
pub unsafe fn run_on_root(
    inst: *mut sys::w2c_WebClient,
    body: unsafe extern "C" fn(*mut c_void),
    arg: *mut c_void,
) -> *mut c_void {
    // A coroutine may only yield; resuming from a fibre would switch stacks
    // from a suspended stack and corrupt both.
    if !on_host_stack() {
        fiblog!("[fib] nested root refused on_root={}\n", on_root() as u32);
        return null_mut();
    }
    let mut inst = inst;
    if inst.is_null() {
        inst = instance();
    }
    if inst.is_null() {
        return null_mut();
    }
    init();
    (*ft()).root_mode = true;
    set_instance(inst);

    let root = alloc_fiber();
    if root.is_null() {
        return null_mut();
    }
    (*root).root = true;
    (*root).inst = inst;
    (*ft()).root = root;
    (*root).fn_ptr = Some(body);
    (*root).fn_arg = arg;
    (*root).guest_sp = sys::w2c_WebClient_get_stack_ptr(inst);
    (*root).guest_base = sys::w2c_WebClient_get_stack_base(inst);
    (*root).guest_end = sys::w2c_WebClient_get_stack_end(inst);

    let stack = match DefaultStack::new(ROOT_STACK_SIZE) {
        Ok(stack) => stack,
        Err(err) => {
            fiblog!("[fib] root stack allocation failed: {err}\n");
            unlink_fiber(root);
            drop(Box::from_raw(root));
            return null_mut();
        }
    };
    let ptr = root;
    let co = Coroutine::with_stack(stack, move |yielder, ()| unsafe {
        (*ptr).yielder = yielder as *const _;
        root_body(ptr.cast());
    });
    (*root).co = Some(co);

    host_dispatch(root);
    root.cast()
}

pub unsafe fn root_done(handle: *mut c_void) -> bool {
    if handle.is_null() {
        return true;
    }
    (*(handle as *mut Fiber)).done
}

pub unsafe fn root_free(handle: *mut c_void) {
    if handle.is_null() {
        return;
    }
    let root = handle as *mut Fiber;
    unlink_fiber(root);
    reap(root);
    let state = ft();
    if (*state).root == root {
        (*state).root = null_mut();
    }
    (*root).used = false;
    free_guest_stack(root);
    drop(Box::from_raw(root));
}

// ---------------------------------------------------------------------------
// Imports
// ---------------------------------------------------------------------------

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env_0x5F_asyncjs_0x5Fcreate_suspended_fiber_js(
    _env: *mut c_void,
    creator: u32,
    sp: u32,
    limit: u32,
    entry: u32,
    arg: u32,
) -> u32 {
    if !(*ft()).initialized {
        init();
    }
    if creator == 0 || !lookup(creator).is_null() {
        fiblog!("[fib] invalid creator continuation {creator}\n");
        sys::wasm_rt_trap(sys::wasm_rt_trap_t_WASM_RT_TRAP_UNREACHABLE);
    }
    if sp <= limit || sp as u64 > guest_size() {
        fiblog!("[fib] bad guest stack window sp={sp} limit={limit}\n");
        sys::wasm_rt_trap(sys::wasm_rt_trap_t_WASM_RT_TRAP_OOB);
    }

    let fiber = alloc_fiber();
    if fiber.is_null() {
        fiblog!("[fib] fiber table full\n");
        sys::wasm_rt_trap(sys::wasm_rt_trap_t_WASM_RT_TRAP_UNREACHABLE);
    }
    (*fiber).inst = instance();
    (*fiber).creator = current();
    (*fiber).create_resumption = creator;
    (*fiber).entry = entry;
    (*fiber).arg = arg;
    (*fiber).guest_sp = sp;
    (*fiber).guest_base = sp;
    (*fiber).guest_end = limit;

    let stack = match DefaultStack::new(GUEST_STACK_SIZE) {
        Ok(stack) => stack,
        Err(err) => {
            fiblog!("[fib] guest stack allocation failed: {err}\n");
            unlink_fiber(fiber);
            drop(Box::from_raw(fiber));
            sys::wasm_rt_trap(sys::wasm_rt_trap_t_WASM_RT_TRAP_UNREACHABLE);
        }
    };
    let co = Coroutine::with_stack(stack, move |yielder, ()| unsafe {
        (*fiber).yielder = yielder as *const _;
        guest_body(fiber.cast());
    });
    (*fiber).co = Some(co);
    if verbose() {
        fiblog!(
            "[fib] create key={} sp={} limit={} fn={}\n",
            creator,
            sp,
            limit,
            entry
        );
    }

    let result = switch_away(fiber, creator, FState::WaitCreate, 0);
    if (*fiber).dead {
        reap(fiber);
        unlink_fiber(fiber);
        free_guest_stack(fiber);
        drop(Box::from_raw(fiber));
    }
    result
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env_0x5F_asyncjs_0x5Ffiber_transfer_js(
    _env: *mut c_void,
    from: u32,
    to: u32,
) -> u32 {
    if !(*ft()).initialized {
        init();
    }
    if from == to {
        return 0; // JS's undefined coerces to zero.
    }
    let self_ = current();
    // Zero means "the current root's continuation" in the browser glue.  The
    // creator chain is the root on both the main thread and a worker.
    let mut dest = to;
    if dest == 0 {
        let mut creator = (*self_).creator;
        while !creator.is_null() && creator != self_ {
            if (*creator).key != 0 {
                dest = (*creator).key;
                break;
            }
            creator = (*creator).creator;
        }
        let state = ft();
        if dest == 0 && !(*state).root.is_null() && (*state).root != self_ {
            if (*((*state).root)).key != 0 {
                dest = (*((*state).root)).key;
            }
        }
        if dest == 0 && host() != self_ && (*host()).key != 0 {
            dest = (*host()).key;
        }
    }

    let target = lookup(dest);
    if target.is_null() {
        fiblog!(
            "[fib] unknown destination continuation {} (to={} from={} self={} inst={:p})\n",
            dest,
            to,
            from,
            (*self_).key,
            (*ft()).inst
        );
        sys::wasm_rt_trap(sys::wasm_rt_trap_t_WASM_RT_TRAP_UNREACHABLE);
    }
    if !lookup(from).is_null() {
        fiblog!("[fib] duplicate source continuation {from}\n");
        sys::wasm_rt_trap(sys::wasm_rt_trap_t_WASM_RT_TRAP_UNREACHABLE);
    }
    if verbose() {
        fiblog!("[fib] transfer {from} -> {dest}\n");
    }
    switch_away(target, from, FState::WaitTransfer, from)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env_fiber_destroy_js(_env: *mut c_void, handle: u32) {
    let fiber = lookup(handle);
    if fiber.is_null() || (*fiber).root || (*fiber).state != FState::WaitTransfer {
        fiblog!("[fib] invalid continuation to destroy {handle}\n");
        return;
    }
    if std::env::var_os("WC_FIB_LOG").is_some() {
        fiblog!("[fib] destroy key={handle}\n");
    }
    unlink_fiber(fiber);
    reap(fiber);
    (*fiber).used = false;
    (*fiber).state = FState::Dead;
    free_guest_stack(fiber);
    drop(Box::from_raw(fiber));
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env_emscripten_unwind_to_js_event_loop(_env: *mut c_void) {
    let self_ = current();
    fiblog!("[fib] unwind_to_js_event_loop\n");
    if !(*self_).root && !(*self_).creator.is_null() {
        switch_away(
            (*self_).creator,
            (*self_).create_resumption,
            FState::WaitTransfer,
            0,
        );
    } else if (*self_).co.is_some() {
        (*ft()).next = host();
        let yielder = (*self_).yielder;
        if !yielder.is_null() {
            (*yielder).suspend(());
        }
    }
}

/// Emscripten leaves wasm through this import.  A no-op lets `main()` keep
/// running in a state the engine considers finished, which later falls into an
/// `unreachable` trap; hand control back to the host event loop instead.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env_emscripten_exit_with_live_runtime(_env: *mut c_void) {
    fiblog!("[fib] exit_with_live_runtime\n");
    LIVE_RUNTIME.with(|v| v.set(true));
    w2c_env_emscripten_unwind_to_js_event_loop(_env);
}
