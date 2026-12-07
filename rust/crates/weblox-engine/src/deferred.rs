//! Deferred callbacks and the event-loop inversion (port of `src/deferred.c`).
//!
//! `emscripten_async_call` and a worker's mailbox notification file work here.
//! Callbacks run on a root fibre, so a main-thread futex wait can park that
//! stack and be resumed by the host pump.  A callback already on a fibre is
//! serviced inline: `Coroutine::resume` is only legal from the host stack.
//!
//! Not ported yet: `weblox_asm_const_run_pending` (the asm-const module) and
//! the HTTP/WebTransport pumps, which the C build gates on its own features.

use core::cell::Cell;
use core::ffi::c_void;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::collections::VecDeque;
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use crate::fibers;
use crate::sys;

const DEFERRED_LIMIT: usize = 4096;
const PUMP_LIMIT: usize = 32;
const LIVE_ROOT_LIMIT: usize = 64;
const MAILBOX_FN: u32 = 0xFFFF_FFFF;
/// WebClient.js schedules the next turn with a 1 ms timer floor.
const TURN_FLOOR_NS: u64 = 1_000_000;

static QUEUE: Mutex<VecDeque<(u32, u32)>> = Mutex::new(VecDeque::new());
/// Browsers call rAF every frame regardless of `schedule_main_loop`.
static SCHEDULED: AtomicBool = AtomicBool::new(true);
/// Turns stay off until the client is configured (prepare.c enables them).
static TURNS_READY: AtomicBool = AtomicBool::new(false);
static LAST_TURN_NS: AtomicU64 = AtomicU64::new(0);
static START: OnceLock<Instant> = OnceLock::new();

thread_local! {
    /// A `target == self` post on a worker belongs to that worker's own loop.
    static LOCAL_MAILBOX: Cell<bool> = const { Cell::new(false) };
}

#[derive(Clone, Copy)]
struct LiveRoot {
    handle: *mut c_void,
    ctx: *mut RootCtx,
    turn: bool,
}

// Only the main thread creates, reaps and walks this registry; the mutex is
// there because `weblox_root_*` are plain Rust functions without a thread
// guarantee.  Nothing else may touch a `LiveRoot`.
unsafe impl Send for LiveRoot {}

static LIVE_ROOTS: Mutex<Vec<LiveRoot>> = Mutex::new(Vec::new());

#[repr(C)]
struct RootCtx {
    inst: *mut sys::w2c_WebClient,
    fn_index: u32,
    arg: u32,
    turn: bool,
}

fn verbose() -> bool {
    static CACHED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *CACHED.get_or_init(|| std::env::var_os("WC_DEF_LOG").is_some())
}

fn log(args: core::fmt::Arguments<'_>) {
    use std::io::Write;
    let _ = std::io::stderr().write_fmt(args);
}

macro_rules! deflog {
    ($($arg:tt)*) => { log(format_args!($($arg)*)) };
}

// ---------------------------------------------------------------------------
// Queue
// ---------------------------------------------------------------------------

pub fn init() -> bool {
    true
}

fn queue_push(fn_index: u32, arg: u32) {
    let mut queue = QUEUE.lock().unwrap();
    if queue.len() >= DEFERRED_LIMIT {
        drop(queue);
        deflog!("[def] queue full, dropping fn={fn_index}\n");
        return;
    }
    queue.push_back((fn_index, arg));
}

fn queue_pop() -> Option<(u32, u32)> {
    QUEUE.lock().unwrap().pop_front()
}

pub fn set_scheduled(scheduled: bool) {
    SCHEDULED.store(scheduled, Ordering::Relaxed);
}

pub fn enable_turns() {
    TURNS_READY.store(true, Ordering::Release);
}

// ---------------------------------------------------------------------------
// Funcref holes
// ---------------------------------------------------------------------------

/// Emscripten leaves holes in the indirect function table for lazily
/// initialised functions.  Fill them with the first populated funcref before
/// the constructors run, or an early `call_indirect` traps in initialize().
///
/// Index 0 stays null: filling it turns a genuine null callback into a
/// wrong-signature call, which traps as a type error instead of a null call.
pub unsafe fn fill_funcrefs(inst: *mut sys::w2c_WebClient) {
    if inst.is_null() {
        return;
    }
    let table = &mut (*inst).w2c_0x5F_indirect_function_table;
    if table.data.is_null() || table.size <= 1 {
        return;
    }
    let first = *table.data.add(1);
    if first.func.is_none() {
        return;
    }
    let mut holes = 0u64;
    for index in 1..table.size as usize {
        if (*table.data.add(index)).func.is_none() {
            *table.data.add(index) = first;
            holes += 1;
        }
    }
    if holes != 0 && std::env::var_os("WC_FUNCREF_LOG").is_some() {
        deflog!("[def] funcref holes={holes} size={}\n", table.size);
    }
}

// ---------------------------------------------------------------------------
// Callback dispatch
// ---------------------------------------------------------------------------

unsafe fn run_item(inst: *mut sys::w2c_WebClient, fn_index: u32, arg: u32) {
    if fn_index == MAILBOX_FN {
        sys::w2c_WebClient_0x5Femscripten_check_mailbox(inst);
        return;
    }
    if inst.is_null() {
        return;
    }
    let table = &(*inst).w2c_0x5F_indirect_function_table;
    if table.data.is_null() || fn_index >= table.size {
        deflog!("[def] bad funcref index {fn_index}\n");
        return;
    }
    let entry = *table.data.add(fn_index as usize);
    let Some(func) = entry.func else {
        deflog!("[def] null funcref index {fn_index}\n");
        return;
    };
    // The table stores the embedder's C signature; the engine's callbacks are
    // `void fn(void* instance, u32 arg)`.
    let body: unsafe extern "C" fn(*mut c_void, u32) = core::mem::transmute(func);
    if verbose() {
        deflog!("[def] run fn={fn_index} arg={arg}\n");
    }
    body(entry.module_instance, arg);
}

unsafe extern "C" fn item_body(arg: *mut c_void) {
    let ctx = &*(arg as *const RootCtx);
    run_item(ctx.inst, ctx.fn_index, ctx.arg);
}

unsafe extern "C" fn turn_body(inst: *mut sys::w2c_WebClient) {
    if verbose() {
        deflog!("[def] root fn=main_loop_iteration\n");
    }
    sys::w2c_WebClient_main_loop_iteration(inst);
}

unsafe extern "C" fn root_body(arg: *mut c_void) {
    let ctx = &*(arg as *const RootCtx);
    if ctx.turn {
        fibers::guarded_call(ctx.inst, turn_body);
    } else {
        fibers::guarded_raw(item_body, arg);
    }
}

unsafe extern "C" fn check_mailbox_body(inst: *mut sys::w2c_WebClient) {
    sys::w2c_WebClient_0x5Femscripten_check_mailbox(inst);
}

// ---------------------------------------------------------------------------
// Roots
// ---------------------------------------------------------------------------

fn live_root_count() -> usize {
    LIVE_ROOTS.lock().unwrap().len()
}

fn live_turn_root() -> bool {
    LIVE_ROOTS.lock().unwrap().iter().any(|root| root.turn)
}

pub unsafe fn reap_roots() {
    let mut roots = LIVE_ROOTS.lock().unwrap();
    let mut index = 0;
    while index < roots.len() {
        let root = roots[index];
        if !fibers::root_done(root.handle) {
            index += 1;
            continue;
        }
        if verbose() {
            deflog!("[def] root done kind={}\n", root.turn as u32);
        }
        fibers::root_free(root.handle);
        drop(Box::from_raw(root.ctx));
        roots.remove(index);
    }
}

/// Take ownership of `item` whether or not a root could be started.
unsafe fn launch_root(inst: *mut sys::w2c_WebClient, item: (u32, u32), turn: bool) -> bool {
    if !fibers::on_host_stack() {
        deflog!("[def] root skipped: already on fibre\n");
        return false;
    }
    if live_root_count() >= LIVE_ROOT_LIMIT {
        deflog!("[def] root saturated limit={LIVE_ROOT_LIMIT}\n");
        return false;
    }
    let ctx = Box::into_raw(Box::new(RootCtx {
        inst,
        fn_index: item.0,
        arg: item.1,
        turn,
    }));
    let handle = fibers::run_on_root(inst, root_body, ctx.cast());
    if handle.is_null() {
        deflog!("[def] root create failed\n");
        drop(Box::from_raw(ctx));
        return false;
    }
    if fibers::root_done(handle) {
        fibers::root_free(handle);
        drop(Box::from_raw(ctx));
        return true;
    }
    LIVE_ROOTS.lock().unwrap().push(LiveRoot {
        handle,
        ctx,
        turn,
    });
    true
}

// ---------------------------------------------------------------------------
// Entry points
// ---------------------------------------------------------------------------

pub unsafe fn async_call(fn_index: u32, arg: u32) {
    if verbose() {
        deflog!(
            "[def] async_call fn={fn_index} arg={arg} main={}\n",
            fibers::on_main_thread() as u32
        );
    }
    if fibers::on_main_thread() {
        queue_push(fn_index, arg);
    } else {
        // A worker's async call belongs to the worker's own loop; it is
        // drained by `worker_service` at the next safe point.
        worker_async_push(fn_index, arg);
    }
}

thread_local! {
    static WORKER_ASYNC: Mutex<VecDeque<(u32, u32)>> = const { Mutex::new(VecDeque::new()) };
}

fn worker_async_push(fn_index: u32, arg: u32) {
    WORKER_ASYNC.with(|queue| {
        let mut queue = queue.lock().unwrap();
        if queue.len() >= 64 {
            drop(queue);
            deflog!("[def] worker queue full, dropping fn={fn_index}\n");
        } else {
            queue.push_back((fn_index, arg));
        }
    });
}

pub fn mailbox_pending() {
    queue_push(MAILBOX_FN, 0);
}

pub fn mailbox_local() {
    if crate::fibers::on_main_thread() {
        mailbox_pending();
        return;
    }
    LOCAL_MAILBOX.with(|flag| flag.set(true));
}

/// Service one queued callback on the current stack.  Returns `true` when a
/// callback ran, `false` on an empty queue or a trap.
pub unsafe fn service(inst: *mut sys::w2c_WebClient) -> bool {
    let Some((fn_index, arg)) = queue_pop() else {
        return false;
    };
    let mut ctx = RootCtx {
        inst,
        fn_index,
        arg,
        turn: false,
    };
    fibers::guarded_raw(item_body, (&mut ctx as *mut RootCtx).cast())
        == sys::wasm_rt_trap_t_WASM_RT_TRAP_NONE
}

/// A worker's own event loop: mailbox turn, then `emscripten_async_call`
/// callbacks filed by this worker.
pub unsafe fn worker_service(inst: *mut sys::w2c_WebClient) {
    let mut inst = inst;
    if inst.is_null() {
        inst = fibers::instance();
    }
    if inst.is_null() || fibers::on_main_thread() {
        return;
    }
    thread_local! {
        static IN_SERVICE: Cell<bool> = const { Cell::new(false) };
    }
    if IN_SERVICE.with(|v| v.replace(true)) {
        return;
    }
    LOCAL_MAILBOX.with(|flag| flag.set(false));
    fibers::guarded_call(inst, check_mailbox_body);
    for _ in 0..8 {
        let item = WORKER_ASYNC.with(|queue| queue.lock().unwrap().pop_front());
        let Some((fn_index, arg)) = item else {
            break;
        };
        let mut ctx = RootCtx {
            inst,
            fn_index,
            arg,
            turn: false,
        };
        fibers::guarded_raw(item_body, (&mut ctx as *mut RootCtx).cast());
    }
    IN_SERVICE.with(|v| v.set(false));
}

pub unsafe fn worker_pump_mailbox() {
    if fibers::on_main_thread() {
        return;
    }
    thread_local! {
        static IN_PUMP: Cell<bool> = const { Cell::new(false) };
    }
    if IN_PUMP.with(|v| v.replace(true)) {
        return;
    }
    worker_service(fibers::instance());
    IN_PUMP.with(|v| v.set(false));
}

/// One host pump: resume nothing, drain callbacks, run a turn when enabled.
pub unsafe fn pump(inst: *mut sys::w2c_WebClient) -> usize {
    let mut inst = inst;
    if inst.is_null() {
        inst = fibers::instance();
    }
    if inst.is_null() {
        return 0;
    }
    fibers::set_instance(inst);
    crate::thread::maybe_init_main(inst);
    reap_roots();

    // Emscripten's message ring lives in guest memory and may be appended
    // without a fresh postmessage, so check it on every main-thread turn.
    if fibers::on_main_thread() && fibers::on_host_stack() {
        fibers::guarded_call(inst, check_mailbox_body);
    }

    let mut ran = 0usize;
    for _ in 0..PUMP_LIMIT {
        let Some(item) = queue_pop() else {
            break;
        };
        if fibers::on_root() || !fibers::on_host_stack() {
            let mut ctx = RootCtx {
                inst,
                fn_index: item.0,
                arg: item.1,
                turn: false,
            };
            if fibers::guarded_raw(item_body, (&mut ctx as *mut RootCtx).cast())
                != sys::wasm_rt_trap_t_WASM_RT_TRAP_NONE
            {
                break;
            }
            ran += 1;
        } else if launch_root(inst, item, false) {
            ran += 1;
        } else {
            break;
        }
    }

    if SCHEDULED.load(Ordering::Relaxed) && TURNS_READY.load(Ordering::Acquire) {
        let start = START.get_or_init(Instant::now);
        let elapsed = start.elapsed().as_nanos() as u64;
        let last = LAST_TURN_NS.load(Ordering::Relaxed);
        let since = if last == 0 {
            u64::MAX
        } else {
            elapsed.saturating_sub(last)
        };
        if fibers::on_root() {
            // A nested pump must not re-enter a turn; the outer one schedules.
        } else if live_turn_root() {
            // The previous turn is parked inside main_loop_iteration.
            if verbose() {
                deflog!("[def] turn deferred: previous turn still parked\n");
            }
        } else if since >= TURN_FLOOR_NS {
            LAST_TURN_NS.store(elapsed, Ordering::Relaxed);
            if launch_root(inst, (0, 0), true) {
                ran += 1;
            }
        }
    }

    reap_roots();
    ran
}

pub fn local_mailbox_pending() -> bool {
    LOCAL_MAILBOX.with(|flag| flag.get())
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env_emscripten_async_call(
    _env: *mut c_void,
    fn_index: u32,
    arg: u32,
    _timeout: u32,
) {
    // The browser uses setTimeout for a non-zero delay; the host pump runs a
    // callback on the next turn, which is the same visible ordering.
    async_call(fn_index, arg);
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env_schedule_main_loop(_env: *mut c_void, scheduled: u32) {
    set_scheduled(scheduled != 0);
}
