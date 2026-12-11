//! Minimal turn driver for the wasm2llvm engine (milestone 10
//! spike → host-integration driver).
//!
//! Maps the same reservation contract the engine expects
//! (full memory32 space PROT_NONE, initial pages RW), points
//! `weblox_memory_base`/`weblox_memory_len` at it, runs
//! `weblox_init` + constructors, then times
//! `main_loop_iteration` turns (the export the host pump
//! drives per rAF). Mirrors the host harness knobs:
//! WEBLOX_RUN_TURNS (default 600), WEBLOX_WARMUP_TURNS
//! (default 60), DRIVER_LOG=1 for per-import logging.
//! DRIVER_DRAIN=0 disables deferred-queue draining between
//! turns (default: drain, like the host pump).

#![allow(non_snake_case)]

mod host;
mod imports_gen;

use std::time::Instant;

extern "C" {
    fn weblox_init();
    fn __wasm_call_ctors();
    fn _embind_initialize_bindings();
    fn __main_argc_argv(argc: u32, argv: u32) -> i32;
    fn main_loop_iteration();
    // Pure wasm signatures: guest offsets, not host pointers.
    fn wasm_malloc(size: u32) -> u32;
    fn wasm_free(ptr: u32);
    fn get_stack_ptr() -> u32;
    fn set_stack_ptr(v: u32);
}

// Trap containment, mirroring the Rust host's fibres::guarded_call:
// a guest trap (llvm.trap SIGILL, or a guard-page SIGSEGV from an
// elided access) longjmps back here and the guest stack pointer
// is reset to its pre-call value, so one trapping call does not
// kill the driver. Deviations (no fibre isolation) are documented
// in docs/WASM2LLVM.md milestone-10 status.
extern "C" {
    #[link_name = "__sigsetjmp"]
    fn sigsetjmp(env: *mut u8, savesigs: i32) -> i32;
    fn siglongjmp(env: *mut u8, val: i32) -> !;
}
/// Nesting stack of jmp buffers: host imports (e.g. thread init)
/// call back into guest code under their own guard while an outer
/// guarded call (ctors/turn) is still on the stack, so a single
/// buffer would be overwritten by the inner setjmp. Each guarded
/// frame keeps its buffer in its own stack frame, which outlives
/// the call it guards; the stack holds pointers to those frames.
static mut JMP_STACK: [*mut u8; 64] = [core::ptr::null_mut(); 64];
static mut JMP_DEPTH: usize = 0;
static mut TRAPS: u64 = 0;

extern "C" fn on_trap(_sig: i32) {
    unsafe {
        TRAPS += 1;
        if JMP_DEPTH == 0 {
            eprintln!("[driver] trap with no guarded frame; aborting");
            std::process::abort();
        }
        let buf = JMP_STACK[JMP_DEPTH - 1];
        siglongjmp(buf, 1);
    }
}

fn install_trap_handler() {
    unsafe {
        let mut sa: libc::sigaction = core::mem::zeroed();
        sa.sa_sigaction = on_trap as usize;
        sa.sa_flags = libc::SA_RESTART;
        libc::sigemptyset(&mut sa.sa_mask);
        libc::sigaction(libc::SIGILL, &sa, core::ptr::null_mut());
        libc::sigaction(libc::SIGSEGV, &sa, core::ptr::null_mut());
        libc::sigaction(libc::SIGBUS, &sa, core::ptr::null_mut());
    }
}

/// Run `f` (guest code) with trap containment; returns false if
/// the guest trapped (and the stack pointer was reset). Nestable:
/// host imports call this to re-enter guest code (thread/TLS
/// init, mailbox check, embind init) while an outer guarded call
/// is active, mirroring the C host's `guarded_call` capture/restore.
pub fn guarded<F: FnOnce()>(stage: &str, f: F) -> bool {
    let mut jmp = [0u8; 512];
    let saved_stack = unsafe { get_stack_ptr() };
    let depth = unsafe { JMP_DEPTH };
    assert!(depth < 64, "guarded nesting overflow");
    unsafe {
        JMP_STACK[depth] = jmp.as_mut_ptr();
        JMP_DEPTH = depth + 1;
    }
    if unsafe { sigsetjmp(jmp.as_mut_ptr(), 1) } != 0 {
        unsafe {
            JMP_DEPTH = depth;
            set_stack_ptr(saved_stack);
        }
        eprintln!("[driver] guest trap contained in {stage} (total {})", unsafe { TRAPS });
        return false;
    }
    f();
    unsafe { JMP_DEPTH = depth };
    true
}

fn env_u64(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

fn main() {
    // Pinned module memory: memory32, initial 4096 pages (256 MiB),
    // max 65536 pages (4 GiB), shared. Reservation covers the whole
    // address space PROT_NONE; only the initial pages are RW
    // (grow commits more via mprotect in host::weblox_memory_grow).
    let reserve = (1usize << 32) + 65536;
    let base = unsafe {
        libc::mmap(
            core::ptr::null_mut(),
            reserve,
            libc::PROT_NONE,
            libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE,
            -1,
            0,
        )
    };
    if base == libc::MAP_FAILED {
        eprintln!("mmap reserve failed");
        std::process::exit(1);
    }
    let initial = 4096u64 * 65536;
    if unsafe { libc::mprotect(base, initial as usize, libc::PROT_READ | libc::PROT_WRITE) } != 0 {
        eprintln!("mprotect initial failed");
        std::process::exit(1);
    }
    unsafe {
        host::weblox_memory_base = base as *mut u8;
        host::weblox_memory_len = initial;
    }
    eprintln!("stage: reservation ok (4096 pages RW)");

    install_trap_handler();
    let t0 = Instant::now();
    guarded("weblox_init", || unsafe { weblox_init() });
    eprintln!("stage: weblox_init done in {:.1} us", t0.elapsed().as_secs_f64() * 1e6);
    let t0 = Instant::now();
    let ctors_ok = guarded("ctors", || unsafe { __wasm_call_ctors() });
    eprintln!("stage: ctors done in {:.1} us", t0.elapsed().as_secs_f64() * 1e6);
    // src/main.c order after ctors: fill funcref holes, then the
    // deferred main-thread init fallback. Both are no-ops when
    // the init_main_thread_js import already inlined them during
    // ctors (the driver's normal path). Ctor trapping means guest
    // state is not trustworthy, so the embind bindings call (the
    // Rust host's post-ctors step) is skipped in that case.
    host::fill_funcrefs();
    host::maybe_init_main();
    if ctors_ok {
        let t0 = Instant::now();
        guarded("embind_initialize_bindings", || unsafe {
            _embind_initialize_bindings()
        });
        eprintln!(
            "stage: embind_initialize_bindings done in {:.1} us",
            t0.elapsed().as_secs_f64() * 1e6
        );
        // prepare.c's config portion (embind set_* calls by name):
        // without it main_loop_iteration runs an unconfigured
        // client, and its turn cost measures nothing. The C host
        // refuses to run on prepare failure; the driver logs the
        // failure count and still turns, so the harness stays
        // usable as a diagnostic.
        let t0 = Instant::now();
        let failures = host::prepare_min_config();
        eprintln!(
            "stage: prepare done in {:.1} us (failures={failures})",
            t0.elapsed().as_secs_f64() * 1e6
        );
    }

    // Engine main entry (the C host runs __main_argc_argv(0, 0)
    // on a root fibre before pumping turns; see src/main.c
    // main_turn). The driver has no fibres, so this is opt-in
    // (DRIVER_MAIN_ARGV=1). Measured 2026-12-11: with the futex
    // import implemented as the C host's blocking fallback,
    // __main_argc_argv enters initialize() and blocks forever on
    // an infinite futex wait while the wait loop services the
    // deferred queue and the guest mailbox — in the C host that
    // wait is signalled by worker roots this single-instance
    // driver does not have (compare _pthread_create_js below).
    // Keep it opt-in and probe it only under an external timeout
    // until the fibre/worker model lands. The exit/unwind
    // imports are likewise still generated stubs that return,
    // which the engine does not expect.
    if std::env::var_os("DRIVER_MAIN_ARGV").is_some_and(|v| v != "0") {
        let t0 = Instant::now();
        let mut rc = 0i32;
        guarded("main_argc_argv", || unsafe {
            rc = __main_argc_argv(0, 0);
        });
        eprintln!(
            "stage: __main_argc_argv(0,0) rc={rc} done in {:.1} us",
            t0.elapsed().as_secs_f64() * 1e6
        );
    }

    // Allocator sanity/timing (renamed exports: the engine's
    // malloc/free would interpose libc process-wide).
    let n = 100_000u64;
    let t0 = Instant::now();
    for _ in 0..n {
        let p = unsafe { wasm_malloc(64) };
        unsafe { wasm_free(p) };
    }
    eprintln!(
        "malloc/free pair: {:.3} us",
        t0.elapsed().as_secs_f64() * 1e6 / n as f64
    );

    let total = env_u64("WEBLOX_RUN_TURNS", 600) as usize;
    let warmup = env_u64("WEBLOX_WARMUP_TURNS", 60) as usize;
    let drain = std::env::var_os("DRIVER_DRAIN").map(|v| v != "0").unwrap_or(true);
    let mut times: Vec<f64> = Vec::with_capacity(total);
    for i in 0..(warmup + total) {
        let a = Instant::now();
        guarded("main_loop_iteration", || unsafe { main_loop_iteration() });
        let dt = a.elapsed().as_secs_f64() * 1e6;
        if drain {
            host::drain_queue();
        }
        if i >= warmup {
            times.push(dt);
        }
        if i < 3 || (i + 1) % 100 == 0 {
            eprintln!("iter {} {:.1} us", i, dt);
        }
    }
    times.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let median = times[times.len() / 2];
    let p95 = times[(times.len() as f64 * 0.95) as usize];
    println!("RUN_TURNS={}", times.len());
    println!("engine_us_median={:.0} engine_us_p95={:.0} (driver, drain={}, contained_traps={})", median, p95, drain, unsafe { TRAPS });
}
