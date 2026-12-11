//! Cooperative fibre/worker execution for the wasm2llvm driver:
//! JSPI park/resume (corosensei roots) plus pthread workers as
//! fibres on the one OS thread, adapted from
//! `rust/crates/weblox-engine/src/fibers.rs` (which ports
//! `src/fibers.c` + `src/thread.c`) to this engine's
//! pure-signature ABI.
//!
//! The wasm2llvm object has ONE set of static globals (the C
//! host's per-instance fields), so a context switch snapshots
//! and restores, per fibre:
//! - all 15 guest i32 globals (`weblox_g0..g14`: stack ptr g0,
//!   stack end/base g6/g7, thread state g3/g4/g5 set by
//!   `__set_thread_state`, TLS g1/g2) — this is the whole
//!   per-instance state the guest can observe;
//! - the EH handler stack (`weblox_eh_head`/`weblox_eh_current`);
//! - the driver's trap-containment depth (jmp buffers live in
//!   `guarded` frames on each fibre's native stack, so the
//!   signal handler must longjmp into the running fibre's top).
//! Guest memory (incl. per-thread TLS blocks and the guest
//! stack windows) is shared, exactly as in the browser; guest
//! fibres get their own stack window from
//! `create_suspended_fiber_js`, workers theirs from their
//! pthread struct, roots share the main window (with the C
//! host's save/restore of live stack bytes across suspends,
//! main-thread roots only — workers are not copied back,
//! measured 2026-12-05 in src/fibers.c).
//!
//! Workers are separate instances in the wasm2c host; here a
//! worker is a fibre with its pristine-template globals plus
//! its own stack window + TLS installed by the guest's own
//! `_emscripten_thread_init`/`_emscripten_tls_init`, run
//! cooperatively at park/pump points. Deviations from the
//! browser/C host are documented in docs/WASM2LLVM.md.

use core::cell::{Cell, UnsafeCell};
use core::ffi::c_void;
use std::time::{Duration, Instant};

use corosensei::stack::DefaultStack;
use corosensei::{Coroutine, Yielder};

use crate::host;

// ---------------------------------------------------------------------------
// Guest globals / EH / trap-state snapshots
// ---------------------------------------------------------------------------

extern "C" {
    static mut weblox_g0: u32;
    static mut weblox_g1: u32;
    static mut weblox_g2: u32;
    static mut weblox_g3: u32;
    static mut weblox_g4: u32;
    static mut weblox_g5: u32;
    static mut weblox_g6: u32;
    static mut weblox_g7: u32;
    static mut weblox_g8: u32;
    static mut weblox_g9: u32;
    static mut weblox_g10: u32;
    static mut weblox_g11: u32;
    static mut weblox_g12: u32;
    static mut weblox_g13: u32;
    static mut weblox_g14: u32;
    static mut weblox_eh_head: *mut c_void;
    static mut weblox_eh_current: *mut c_void;
    // Guest exports called from fibre bodies.
    fn fiber_entry(create_resumption: u32, entry: u32, arg: u32);
    fn __main_argc_argv(argc: u32, argv: u32) -> i32;
    fn main_loop_iteration();
    fn _emscripten_thread_init(main_ptr: u32, a: u32, b: u32, c: u32, stack_size: u32, d: u32);
    fn _emscripten_tls_init() -> i32;
    fn _embind_initialize_bindings();
    fn _emscripten_check_mailbox();
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FState {
    Free,
    Running,
    WaitCreate,
    WaitTransfer,
    Parked,
    Dead,
    // Worker: init done, ready semaphore signalled, start routine
    // not yet run (creation returns to the caller here).
    WorkerReady,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Host,
    Root,
    Guest,
    Worker,
}

const FIBER_LIMIT: usize = 1024;
const GUEST_STACK_SIZE: usize = 128 * 1024 * 1024;
const ROOT_STACK_SIZE: usize = 64 * 1024 * 1024;
const MAX_SAVED_STACK: u32 = 16 << 20;

type Co = Coroutine<(), (), (), DefaultStack>;
type YielderRef = *const Yielder<(), ()>;

#[derive(Clone, Copy)]
struct Snapshot {
    globals: [u32; 15],
    eh_head: *mut c_void,
    eh_current: *mut c_void,
    jmp_depth: usize,
}

impl Snapshot {
    fn capture() -> Self {
        Self {
            globals: unsafe {
                [
                    weblox_g0, weblox_g1, weblox_g2, weblox_g3, weblox_g4, weblox_g5,
                    weblox_g6, weblox_g7, weblox_g8, weblox_g9, weblox_g10, weblox_g11,
                    weblox_g12, weblox_g13, weblox_g14,
                ]
            },
            eh_head: unsafe { weblox_eh_head },
            eh_current: unsafe { weblox_eh_current },
            jmp_depth: crate::jmp_depth(),
        }
    }
    fn restore(&self) {
        unsafe {
            weblox_g0 = self.globals[0];
            weblox_g1 = self.globals[1];
            weblox_g2 = self.globals[2];
            weblox_g3 = self.globals[3];
            weblox_g4 = self.globals[4];
            weblox_g5 = self.globals[5];
            weblox_g6 = self.globals[6];
            weblox_g7 = self.globals[7];
            weblox_g8 = self.globals[8];
            weblox_g9 = self.globals[9];
            weblox_g10 = self.globals[10];
            weblox_g11 = self.globals[11];
            weblox_g12 = self.globals[12];
            weblox_g13 = self.globals[13];
            weblox_g14 = self.globals[14];
            weblox_eh_head = self.eh_head;
            weblox_eh_current = self.eh_current;
        }
        crate::set_jmp_depth(self.jmp_depth);
    }
    const fn fresh() -> Self {
        Self {
            globals: [0; 15],
            eh_head: core::ptr::null_mut(),
            eh_current: core::ptr::null_mut(),
            jmp_depth: 0,
        }
    }
}

struct WorkerState {
    pthread_ptr: u32,
    start: u32,
    arg: u32,
    ready: bool,
    done: bool,
    sig: bool,
    stack_top: u32,
    stack_bottom: u32,
    last_service: Instant,
}

struct Fiber {
    co: Option<Co>,
    yielder: YielderRef,
    kind: Kind,
    key: u32,
    result: u32,
    state: FState,
    used: bool,
    dead: bool,
    done: bool,
    trap_pending: bool,
    create_resumption: u32,
    creator: *mut Fiber,
    prev_state: FState,
    prev_key: u32,
    park_key: u32,
    entry: u32,
    arg: u32,
    fn_ptr: Option<unsafe extern "C" fn(*mut c_void)>,
    fn_arg: *mut c_void,
    snap: Snapshot,
    saved_stack: Vec<u8>,
    saved_sp: u32,
    saved_len: u32,
    parked_since: Option<Instant>,
    parked_accum: Duration,
    worker: Option<Box<WorkerState>>,
    next: *mut Fiber,
}

impl Fiber {
    const fn new() -> Self {
        Self {
            co: None,
            yielder: core::ptr::null(),
            kind: Kind::Host,
            key: 0,
            result: 0,
            state: FState::Free,
            used: false,
            dead: false,
            done: false,
            trap_pending: false,
            create_resumption: 0,
            creator: core::ptr::null_mut(),
            prev_state: FState::Free,
            prev_key: 0,
            park_key: 0,
            entry: 0,
            arg: 0,
            fn_ptr: None,
            fn_arg: core::ptr::null_mut(),
            snap: Snapshot::fresh(),
            saved_stack: Vec::new(),
            saved_sp: 0,
            saved_len: 0,
            parked_since: None,
            parked_accum: Duration::ZERO,
            worker: None,
            next: core::ptr::null_mut(),
        }
    }
}

struct ThreadState {
    host: Fiber,
    current: *mut Fiber,
    next: *mut Fiber,
    list: *mut Fiber,
    root: *mut Fiber,
    initialized: bool,
    park_seq: u32,
    template: Snapshot,
    has_template: bool,
}

impl ThreadState {
    const fn new() -> Self {
        Self {
            host: Fiber::new(),
            current: core::ptr::null_mut(),
            next: core::ptr::null_mut(),
            list: core::ptr::null_mut(),
            root: core::ptr::null_mut(),
            initialized: false,
            park_seq: 0,
            template: Snapshot::fresh(),
            has_template: false,
        }
    }
}

thread_local! {
    static FT: UnsafeCell<ThreadState> = const { UnsafeCell::new(ThreadState::new()) };
    static LIVE_RUNTIME: Cell<bool> = const { Cell::new(false) };
}

fn ft() -> *mut ThreadState {
    FT.with(|s| s.get())
}

fn verbose() -> bool {
    static CACHED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *CACHED.get_or_init(|| std::env::var_os("WC_FIB").is_some())
}

macro_rules! fiblog {
    ($($arg:tt)*) => {{
        use std::io::Write;
        let _ = std::io::stderr().write_fmt(format_args!($($arg)*));
    }};
}

unsafe fn host_fiber() -> *mut Fiber {
    &raw mut (*ft()).host
}

unsafe fn current() -> *mut Fiber {
    let s = ft();
    if (*s).current.is_null() {
        host_fiber()
    } else {
        (*s).current
    }
}

pub fn on_host_stack() -> bool {
    unsafe {
        let s = ft();
        !(*s).initialized || (*s).current.is_null() || (*s).current == host_fiber()
    }
}

pub fn on_fibre() -> bool {
    !on_host_stack()
}

pub fn live_runtime() -> bool {
    LIVE_RUNTIME.with(|v| v.get())
}

/// Capture the pristine guest-globals template for worker
/// fibres. Call before `weblox_init`/ctors (main does).
pub fn capture_template() {
    let s = ft();
    unsafe {
        (*s).template = Snapshot::capture();
        (*s).has_template = true;
    }
}

unsafe fn init_if_needed() {
    let s = ft();
    if (*s).initialized {
        return;
    }
    (*s).initialized = true;
    (*s).current = host_fiber();
    (*s).host.kind = Kind::Host;
    (*s).host.used = true;
    (*s).host.state = FState::Running;
    (*s).host.snap = Snapshot::capture();
    (*s).list = host_fiber();
    if !(*s).has_template {
        (*s).template = (*s).host.snap;
        (*s).has_template = true;
    }
}

// ---------------------------------------------------------------------------
// Trap re-raise: a guest fibre that trapped/returned delivers the
// trap to its creator; resuming the creator re-raises it into the
// creator's own guard (the signal handler longjmps to the top
// jmp buffer of the running fibre), mirroring fibers.rs's
// wasm_rt_trap(trap) delivery in the Rust host.
// ---------------------------------------------------------------------------

fn host_trap() -> ! {
    unsafe {
        core::ptr::null::<u8>().read_volatile();
        std::process::abort();
    }
}

// ---------------------------------------------------------------------------
// Guest stack save/restore for main-thread roots (src/fibers.c):
// host callbacks run engine code on the host stack while a root
// is parked and would overwrite its live frames. Workers are
// excluded (the engine writes into parked worker frames;
// copying back over those writes trapped, measured 2026-12-05).
// ---------------------------------------------------------------------------

fn stack_save_enabled() -> bool {
    static CACHED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *CACHED.get_or_init(|| std::env::var_os("WC_NO_FIB_STACK_SAVE").is_none())
}

unsafe fn save_guest_stack(fiber: *mut Fiber) {
    if !stack_save_enabled() || fiber.is_null() {
        return;
    }
    let f = &mut *fiber;
    if f.kind != Kind::Root || f.worker.is_some() || f.dead || f.state == FState::Dead {
        return;
    }
    let sp = f.snap.globals[0];
    let base = if f.snap.globals[7] != 0 {
        f.snap.globals[7]
    } else {
        return;
    };
    if sp >= base {
        return;
    }
    let len = base - sp;
    if len > MAX_SAVED_STACK {
        return;
    }
    let Some(src) = host::guest_ptr_pub(sp, len as usize) else {
        return;
    };
    f.saved_stack.resize(len as usize, 0);
    core::ptr::copy_nonoverlapping(src, f.saved_stack.as_mut_ptr(), len as usize);
    f.saved_sp = sp;
    f.saved_len = len;
}

unsafe fn restore_guest_stack(fiber: *mut Fiber) {
    if !stack_save_enabled() || fiber.is_null() {
        return;
    }
    let f = &mut *fiber;
    if f.kind != Kind::Root || f.saved_len == 0 {
        return;
    }
    if let Some(dst) = host::guest_ptr_pub(f.saved_sp, f.saved_len as usize) {
        core::ptr::copy_nonoverlapping(f.saved_stack.as_ptr(), dst, f.saved_len as usize);
    }
    f.saved_len = 0;
}

// ---------------------------------------------------------------------------
// Registry
// ---------------------------------------------------------------------------

unsafe fn lookup(key: u32) -> *mut Fiber {
    if key == 0 {
        return core::ptr::null_mut();
    }
    let mut f = (*ft()).list;
    while !f.is_null() {
        let cand = f;
        f = (*cand).next;
        if (*cand).used
            && (*cand).state != FState::Running
            && (*cand).state != FState::Free
            && (*cand).state != FState::Parked
            && (*cand).key == key
        {
            return cand;
        }
    }
    core::ptr::null_mut()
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
    let mut w = (*ft()).list;
    while !w.is_null() {
        count += 1;
        w = (*w).next;
    }
    if count >= FIBER_LIMIT {
        return core::ptr::null_mut();
    }
    let fiber = Box::into_raw(Box::new(Fiber::new()));
    (*fiber).next = (*ft()).list;
    (*ft()).list = fiber;
    (*fiber).used = true;
    (*fiber).state = FState::Running;
    fiber
}

unsafe fn reap(fiber: *mut Fiber) {
    if let Some(mut co) = (*fiber).co.take() {
        if co.started() && !co.done() {
            co.force_reset();
        }
    }
}

// ---------------------------------------------------------------------------
// Switching
// ---------------------------------------------------------------------------

unsafe fn capture_into(fiber: *mut Fiber) {
    if !fiber.is_null() {
        (*fiber).snap = Snapshot::capture();
    }
}

unsafe fn install_fiber(fiber: *mut Fiber) {
    (*fiber).snap.restore();
    restore_guest_stack(fiber);
    (*ft()).current = fiber;
}

unsafe fn install_host() {
    let s = ft();
    let h = host_fiber();
    (*h).snap.restore();
    (*s).current = h;
}

unsafe fn suspend_current_to_host() {
    let me = current();
    (*ft()).next = host_fiber();
    let y = (*me).yielder;
    if !y.is_null() {
        (*y).suspend(());
    }
}

unsafe fn host_dispatch(first: *mut Fiber) {
    let mut next = first;
    while !next.is_null() && next != host_fiber() {
        let fiber = next;
        // The host snapshot must only ever hold the HOST stack's
        // globals (the main-thread context roots are captured
        // from). A nested dispatch (worker creation from inside
        // a fibre, pthread_create_js) reaches this loop with the
        // CREATOR fibre's globals installed; capturing those into
        // host.snap permanently poisons every later turn root
        // (measured 2026-12-11: turns ran with worker #1's
        // g3/TLS/stack and panicked 4472ae0-Event,10 in
        // launchUGCGame). The outermost dispatch already saved
        // the true host state; leave it alone when nested.
        if current() == host_fiber() {
            capture_into(host_fiber());
        }
        install_fiber(fiber);
        let Some(co) = (*fiber).co.as_mut() else {
            fiblog!("[fib] host dispatch reached a fibre without a coroutine\n");
            install_host();
            break;
        };
        if !co.done() {
            let _ = co.resume(());
        }
        next = (*ft()).next;
        (*ft()).next = core::ptr::null_mut();
        install_host();
    }
}

unsafe fn switch_away(target_in: *mut Fiber, key: u32, state: FState, incoming: u32) -> u32 {
    let self_ = current();
    let mut target = target_in;
    if !target.is_null() && ((*target).done || (*target).dead || target == self_) {
        fiblog!("[fib] stale resume target, falling back to host\n");
        target = host_fiber();
    }
    if !target.is_null() && (*target).co.is_some() {
        let done = (*target).co.as_ref().map(|c| c.done()).unwrap_or(false);
        if done {
            fiblog!("[fib] resume target is not suspended\n");
            target = host_fiber();
        }
    }
    capture_into(self_);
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
    if (*self_).co.is_some() {
        (*ft()).next = target;
        let y = (*self_).yielder;
        if !y.is_null() {
            (*y).suspend(());
        }
    } else {
        host_dispatch(target);
    }
    if (*self_).trap_pending {
        (*self_).trap_pending = false;
        host_trap();
    }
    (*self_).result
}

/// Suspend the calling fibre at an async futex/atomic wait.
/// Control returns to the host scheduler; `resume_parked`
/// re-enters with the JS Atomics.wait result code.
pub unsafe fn park() -> u32 {
    init_if_needed();
    let self_ = current();
    if (*self_).co.is_none() {
        return 0;
    }
    capture_into(self_);
    save_guest_stack(self_);
    (*self_).prev_state = (*self_).state;
    (*self_).prev_key = (*self_).key;
    (*self_).state = FState::Parked;
    (*self_).key = 0;
    (*self_).result = 0;
    (*self_).parked_since = Some(Instant::now());
    let s = ft();
    (*s).park_seq += 1;
    (*self_).park_key = 0xF000_0000 | (*s).park_seq;
    suspend_current_to_host();
    if let Some(t) = (*self_).parked_since.take() {
        (*self_).parked_accum += t.elapsed();
    }
    if (*self_).trap_pending {
        (*self_).trap_pending = false;
        host_trap();
    }
    (*self_).result
}

/// Resume a fibre parked by [`park`] with a wait result code.
/// Must be called from the host stack.
pub unsafe fn resume_parked(handle: *mut c_void, code: u32) {
    if handle.is_null() || !on_host_stack() {
        return;
    }
    let fiber = handle as *mut Fiber;
    if (*fiber).co.is_none() || (*fiber).state != FState::Parked {
        return;
    }
    (*fiber).result = code;
    (*fiber).state = (*fiber).prev_state;
    (*fiber).key = (*fiber).prev_key;
    host_dispatch(fiber);
}

pub fn current_handle() -> *mut c_void {
    unsafe { current().cast() }
}

/// Total time this fibre spent parked in futex/atomic waits
/// (for turn-cost accounting: a parked turn's wait time is not
/// engine time).
pub fn parked_accum(handle: *mut c_void) -> Duration {
    if handle.is_null() {
        return Duration::ZERO;
    }
    unsafe { (*(handle as *mut Fiber)).parked_accum }
}

// ---------------------------------------------------------------------------
// Fibre bodies
// ---------------------------------------------------------------------------

unsafe fn deliver_trap_to_creator(fiber: *mut Fiber) {
    let creator = (*fiber).creator;
    if !creator.is_null() {
        (*creator).trap_pending = true;
    }
    switch_away(creator, 0, FState::Dead, 1);
}

unsafe extern "C" fn guest_body(arg: *mut c_void) {
    let fiber = arg as *mut Fiber;
    (*ft()).current = fiber;
    // Snapshot was installed by host_dispatch before first resume.
    let ok = crate::guarded("fiber_entry", || unsafe {
        fiber_entry(
            (*fiber).create_resumption,
            (*fiber).entry,
            (*fiber).arg,
        );
    });
    if ok {
        fiblog!("[fib] fiber returned without transferring control\n");
    }
    (*fiber).dead = true;
    (*fiber).state = FState::Dead;
    deliver_trap_to_creator(fiber);
    fiblog!("[fib] guest body fell through\n");
}

unsafe extern "C" fn root_body(arg: *mut c_void) {
    let fiber = arg as *mut Fiber;
    (*ft()).current = fiber;
    if let Some(body) = (*fiber).fn_ptr {
        body((*fiber).fn_arg);
    }
    (*fiber).done = true;
    suspend_current_to_host();
}

/// Root body for `__main_argc_argv(0,0)` (main turnaround).
pub unsafe extern "C" fn main_entry(_arg: *mut c_void) {
    crate::guarded("main_argc_argv", || unsafe {
        let _ = __main_argc_argv(0, 0);
    });
}

/// Root body for one `main_loop_iteration` turn.
pub unsafe extern "C" fn turn_entry(_arg: *mut c_void) {
    crate::guarded("main_loop_iteration", || unsafe {
        main_loop_iteration();
    });
}

// ---------------------------------------------------------------------------
// Roots
// ---------------------------------------------------------------------------

/// Run `body(arg)` on a fresh root fibre from the host stack.
/// Returns a handle valid until [`root_free`], or null when
/// called from inside another fibre (nested roots are refused,
/// exactly as in fibers.rs: a coroutine may only yield).
pub unsafe fn run_on_root(
    body: unsafe extern "C" fn(*mut c_void),
    arg: *mut c_void,
) -> *mut c_void {
    init_if_needed();
    if !on_host_stack() {
        fiblog!("[fib] nested root refused\n");
        return core::ptr::null_mut();
    }
    let root = alloc_fiber();
    if root.is_null() {
        return core::ptr::null_mut();
    }
    (*root).kind = Kind::Root;
    (*root).fn_ptr = Some(body);
    (*root).fn_arg = arg;
    (*root).snap = Snapshot::capture();
    (*ft()).root = root;
    let stack = match DefaultStack::new(ROOT_STACK_SIZE) {
        Ok(s) => s,
        Err(e) => {
            fiblog!("[fib] root stack allocation failed: {e}\n");
            unlink_fiber(root);
            drop(Box::from_raw(root));
            return core::ptr::null_mut();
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
    handle.is_null() || (*(handle as *mut Fiber)).done
}

pub unsafe fn root_free(handle: *mut c_void) {
    if handle.is_null() {
        return;
    }
    let root = handle as *mut Fiber;
    unlink_fiber(root);
    reap(root);
    let s = ft();
    if (*s).root == root {
        (*s).root = core::ptr::null_mut();
    }
    (*root).used = false;
    (*root).saved_stack = Vec::new();
    (*root).saved_len = 0;
    drop(Box::from_raw(root));
}

// ---------------------------------------------------------------------------
// Workers (pthread realms as fibres; src/thread.c worker_main)
// ---------------------------------------------------------------------------

unsafe fn guest_read_u32(addr: u32) -> u32 {
    match host::guest_ptr_pub(addr, 4) {
        Some(p) => core::ptr::read_unaligned(p as *const u32),
        None => 0,
    }
}

unsafe fn worker_yield(fiber: *mut Fiber) {
    capture_into(fiber);
    (*fiber).state = FState::WorkerReady;
    suspend_current_to_host();
}

unsafe extern "C" fn worker_body(arg: *mut c_void) {
    let fiber = arg as *mut Fiber;
    (*ft()).current = fiber;
    // Install the pristine template + this thread's stack window
    // (host_dispatch already restored the snapshot; apply the
    // window from the pthread struct now that we run as worker).
    let w = &mut *((*fiber).worker.as_mut().expect("worker state"));
    let pthread_ptr = w.pthread_ptr;
    host::fill_funcrefs();
    let top = guest_read_u32(pthread_ptr + 48);
    let bottom = guest_read_u32(pthread_ptr + 52);
    w.stack_top = top;
    w.stack_bottom = bottom;
    if top != 0 && top > bottom {
        // set_stack_limits(top, top-bottom): g7=top, g6=bottom.
        unsafe {
            weblox_g7 = top;
            weblox_g6 = bottom;
            weblox_g0 = top;
        }
    }
    let _ = host::guest_write_pub(pthread_ptr + 112, &1u32.to_le_bytes());
    crate::guarded("worker_thread_init", || unsafe {
        _emscripten_thread_init(pthread_ptr, 0, 0, 1, 0, 0);
    });
    crate::guarded("worker_tls_init", || unsafe {
        let _ = _emscripten_tls_init();
    });
    host::worker_mailbox_arm(pthread_ptr);
    crate::guarded("worker_embind_init", || unsafe {
        _embind_initialize_bindings();
    });
    let w = &mut *((*fiber).worker.as_mut().expect("worker state"));
    w.ready = true;
    eprintln!("[thread] worker ready ptr={pthread_ptr} start={}", w.start);
    // Suspending create: the creator resumes here (C host signals
    // its ready semaphore at exactly this point, before the
    // start routine). The start routine runs when the scheduler
    // next pumps this worker (typically while the creator is
    // parked in a futex wait).
    worker_yield(fiber);
    let w = &mut *((*fiber).worker.as_mut().expect("worker state"));
    let start = w.start;
    let warg = w.arg;
    match host::table_desc_fn(start) {
        Some(fn_ptr) => {
            let f: unsafe extern "C" fn(u32) = core::mem::transmute(fn_ptr);
            crate::guarded("worker_start", || unsafe {
                f(warg);
            });
        }
        None => {
            eprintln!("[thread] worker bad start index {start} ptr={pthread_ptr}");
        }
    }
    let w = &mut *((*fiber).worker.as_mut().expect("worker state"));
    w.done = true;
    (*fiber).done = true;
    eprintln!("[thread] worker start returned ptr={pthread_ptr} start={start}");
    // Mailbox-only mode: stay suspended forever; the scheduler
    // services this worker's mailbox from the host stack with
    // its snapshot installed (src/thread.c keeps the instance
    // alive for exactly this reason).
    loop {
        capture_into(fiber);
        suspend_current_to_host();
    }
}

/// `__pthread_create_js(pthread, attr, start, arg)`:
/// synchronously bring the worker to its ready point (thread/
/// TLS init, mailbox arm, embind init), then return 0. Returns
/// 11 (EAGAIN) only when the fibre table/stack allocation fails
/// or init died before ready.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env___pthread_create_js(
    pthread_ptr: u32,
    _attr: u32,
    start: u32,
    arg: u32,
) -> u32 {
    init_if_needed();
    if !on_host_stack() && current() == host_fiber() {
        // Called from host-stack guest code (callback): still
        // fine — creator is the host pseudo-fibre.
        init_if_needed();
    }
    let fiber = alloc_fiber();
    if fiber.is_null() {
        eprintln!("[thread] spawn failed (fibre table full) ptr={pthread_ptr}");
        return 11;
    }
    (*fiber).kind = Kind::Worker;
    (*fiber).snap = (*ft()).template;
    (*fiber).worker = Some(Box::new(WorkerState {
        pthread_ptr,
        start,
        arg,
        ready: false,
        done: false,
        sig: false,
        stack_top: 0,
        stack_bottom: 0,
        last_service: Instant::now(),
    }));
    let stack = match DefaultStack::new(ROOT_STACK_SIZE) {
        Ok(s) => s,
        Err(e) => {
            fiblog!("[fib] worker stack allocation failed: {e}\n");
            unlink_fiber(fiber);
            drop(Box::from_raw(fiber));
            return 11;
        }
    };
    let ptr = fiber;
    let co = Coroutine::with_stack(stack, move |yielder, ()| unsafe {
        (*ptr).yielder = yielder as *const _;
        worker_body(ptr.cast());
    });
    (*fiber).co = Some(co);
    eprintln!("[thread] spawn ptr={pthread_ptr} start={start}");
    // Run init synchronously to the ready yield. When called
    // from a fibre this switches away via host_dispatch from
    // the current stack, mirroring fibers.rs switch_away for a
    // host-creator create; when from a fibre, suspend the
    // creator first by dispatching through switch_away.
    let me = current();
    if (*me).co.is_some() {
        // Creator is a fibre: file it as WaitCreate on a
        // synthetic key 0 is invalid, so dispatch directly:
        // capture creator, run worker to ready, restore creator.
        capture_into(me);
        (*me).state = FState::WaitCreate;
        (*me).key = 0;
        host_dispatch(fiber);
        install_fiber(me);
        (*me).state = FState::Running;
    } else {
        host_dispatch(fiber);
    }
    let w = &*((*fiber).worker.as_ref().expect("worker state"));
    if w.ready {
        0
    } else {
        eprintln!("[thread] spawn init died before ready ptr={pthread_ptr}");
        11
    }
}

/// Snapshot of worker fibres needing a start-routine dispatch.
unsafe fn collect_workers<F: Fn(&WorkerState) -> bool>(pred: F) -> Vec<*mut Fiber> {
    let mut out = Vec::new();
    let mut f = (*ft()).list;
    while !f.is_null() {
        let cand = f;
        f = (*cand).next;
        if (*cand).kind == Kind::Worker {
            if let Some(w) = (*cand).worker.as_ref() {
                if pred(w) {
                    out.push(cand);
                }
            }
        }
    }
    out
}

/// Dispatch every worker whose init completed but whose start
/// routine has not run yet. Returns how many were dispatched
/// (a dispatch ends at the worker's first park/yield/done).
pub fn pump_worker_starts() -> usize {
    unsafe {
        init_if_needed();
        let todo = collect_workers(|w| w.ready && !w.done);
        let mut n = 0;
        for f in todo {
            // Skip workers parked mid-start-routine: those are
            // resumed by the futex pump, not here.
            if (*f).state == FState::Parked {
                continue;
            }
            host_dispatch(f);
            n += 1;
        }
        n
    }
}

/// Mark a worker's mailbox signalled (postmessage target).
pub fn signal_worker(pthread_ptr: u32) -> bool {
    unsafe {
        init_if_needed();
        let mut f = (*ft()).list;
        while !f.is_null() {
            let cand = f;
            f = (*cand).next;
            if (*cand).kind == Kind::Worker {
                if let Some(w) = (*cand).worker.as_mut() {
                    if w.pthread_ptr == pthread_ptr {
                        w.sig = true;
                        return true;
                    }
                }
            }
        }
        false
    }
}

/// Service signalled (or periodically polled) worker mailboxes:
/// install the worker's snapshot with a fresh stack top, run
/// `_emscripten_check_mailbox` under a guard, save back every
/// global except the stack pointer (restored to the parked
/// value), and restore the host snapshot.
pub fn pump_worker_mailboxes() -> usize {
    unsafe {
        init_if_needed();
        if on_host_stack() == false {
            return 0;
        }
        let mut serviced = 0usize;
        let mut f = (*ft()).list;
        while !f.is_null() {
            let cand = f;
            f = (*cand).next;
            if (*cand).kind != Kind::Worker {
                continue;
            }
            let due = {
                let w = (*cand).worker.as_ref().expect("worker");
                w.sig || w.last_service.elapsed() >= Duration::from_millis(4)
            };
            if !due {
                continue;
            }
            let host_snap = Snapshot::capture();
            let parked_snap = (*cand).snap;
            let mut install = parked_snap;
            let w = (*cand).worker.as_ref().expect("worker");
            if w.stack_top != 0 {
                install.globals[0] = w.stack_top;
            }
            install.restore();
            let ok = crate::guarded("worker_check_mailbox", || unsafe {
                _emscripten_check_mailbox();
            });
            // Worker's own fetch completions run here, against the
            // worker snapshot (src/deferred.c weblox_worker_service:
            // check_mailbox, then weblox_http_pump). Outcomes fold
            // into the save-back below: the pump captures/restores
            // around its own guarded callbacks, and `after` still
            // reads the installed worker globals.
            let worker_ptr = (*cand).worker.as_ref().expect("worker").pthread_ptr;
            let _ = crate::fetch::pump_fetch_for(worker_ptr);
            let after = Snapshot::capture();
            host_snap.restore();
            // Save back worker globals except the stack pointer,
            // which returns to the parked depth (the service ran
            // on a fresh window above the parked frames).
            let mut saved = after;
            saved.globals[0] = parked_snap.globals[0];
            saved.jmp_depth = parked_snap.jmp_depth;
            (*cand).snap = saved;
            let w = (*cand).worker.as_mut().expect("worker");
            w.last_service = Instant::now();
            if ok {
                w.sig = false;
            }
            serviced += 1;
        }
        serviced
    }
}

// ---------------------------------------------------------------------------
// JSPI fibre imports
// ---------------------------------------------------------------------------

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env___asyncjs__create_suspended_fiber_js(
    creator: u32,
    sp: u32,
    limit: u32,
    entry: u32,
    arg: u32,
) -> u32 {
    init_if_needed();
    if creator == 0 || !lookup(creator).is_null() {
        fiblog!("[fib] invalid creator continuation {creator}\n");
        host_trap();
    }
    if sp <= limit || sp as u64 > host::mem_len() {
        fiblog!("[fib] bad guest stack window sp={sp} limit={limit}\n");
        host_trap();
    }
    let fiber = alloc_fiber();
    if fiber.is_null() {
        fiblog!("[fib] fiber table full\n");
        host_trap();
    }
    (*fiber).kind = Kind::Guest;
    (*fiber).creator = current();
    (*fiber).create_resumption = creator;
    (*fiber).entry = entry;
    (*fiber).arg = arg;
    (*fiber).snap = Snapshot::capture();
    (*fiber).snap.globals[0] = sp;
    (*fiber).snap.globals[7] = sp;
    (*fiber).snap.globals[6] = limit;
    let stack = match DefaultStack::new(GUEST_STACK_SIZE) {
        Ok(s) => s,
        Err(e) => {
            fiblog!("[fib] guest stack allocation failed: {e}\n");
            unlink_fiber(fiber);
            drop(Box::from_raw(fiber));
            host_trap();
        }
    };
    let ptr = fiber;
    let co = Coroutine::with_stack(stack, move |yielder, ()| unsafe {
        (*ptr).yielder = yielder as *const _;
        guest_body(ptr.cast());
    });
    (*fiber).co = Some(co);
    if verbose() {
        fiblog!("[fib] create key={creator} sp={sp} limit={limit} fn={entry}\n");
    }
    let result = switch_away(fiber, creator, FState::WaitCreate, 0);
    if (*fiber).dead {
        reap(fiber);
        unlink_fiber(fiber);
        (*fiber).saved_stack = Vec::new();
        (*fiber).saved_len = 0;
        drop(Box::from_raw(fiber));
    }
    result
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env___asyncjs__fiber_transfer_js(from: u32, to: u32) -> u32 {
    init_if_needed();
    if from == to {
        return 0;
    }
    let self_ = current();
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
        let s = ft();
        if dest == 0 && !(*s).root.is_null() && (*s).root != self_ && (*(*s).root).key != 0 {
            dest = (*(*s).root).key;
        }
        if dest == 0 && host_fiber() != self_ && (*host_fiber()).key != 0 {
            dest = (*host_fiber()).key;
        }
    }
    let target = lookup(dest);
    if target.is_null() {
        fiblog!("[fib] unknown destination continuation {dest} (to={to} from={from})\n");
        host_trap();
    }
    if !lookup(from).is_null() {
        fiblog!("[fib] duplicate source continuation {from}\n");
        host_trap();
    }
    if verbose() {
        fiblog!("[fib] transfer {from} -> {dest}\n");
    }
    switch_away(target, from, FState::WaitTransfer, from)
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env_fiber_destroy_js(handle: u32) {
    let fiber = lookup(handle);
    if fiber.is_null() || (*fiber).kind == Kind::Root || (*fiber).state != FState::WaitTransfer {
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
    (*fiber).saved_stack = Vec::new();
    (*fiber).saved_len = 0;
    drop(Box::from_raw(fiber));
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env_emscripten_unwind_to_js_event_loop() {
    init_if_needed();
    let self_ = current();
    fiblog!("[fib] unwind_to_js_event_loop\n");
    if (*self_).kind == Kind::Guest && !(*self_).creator.is_null() {
        switch_away(
            (*self_).creator,
            (*self_).create_resumption,
            FState::WaitTransfer,
            0,
        );
    } else if (*self_).co.is_some() {
        capture_into(self_);
        save_guest_stack(self_);
        suspend_current_to_host();
        if (*self_).trap_pending {
            (*self_).trap_pending = false;
            host_trap();
        }
    }
}

/// Emscripten leaves wasm through this import. A no-op lets
/// `main()` keep running in a state the engine considers
/// finished; hand control back to the host event loop instead
/// (port of src/fibers.c).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env_emscripten_exit_with_live_runtime() {
    fiblog!("[fib] exit_with_live_runtime\n");
    LIVE_RUNTIME.with(|v| v.set(true));
    w2c_env_emscripten_unwind_to_js_event_loop();
}
