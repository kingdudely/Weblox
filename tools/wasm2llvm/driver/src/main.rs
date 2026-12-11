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

mod fetch;
mod fibers;
mod host;
mod imports_gen;
mod opfs;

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

extern "C" fn on_trap(sig: i32) {
    unsafe {
        TRAPS += 1;
        if JMP_DEPTH == 0 {
            let tid = libc::syscall(libc::SYS_gettid);
            eprintln!("[driver] trap sig={sig} tid={tid} with no guarded frame; aborting");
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

/// Current trap-containment nesting depth (fibers.rs snapshots
/// it per fibre: jmp buffers live in `guarded` frames on each
/// fibre's native stack, so the handler must longjmp into the
/// running fibre's top buffer).
pub fn jmp_depth() -> usize {
    unsafe { JMP_DEPTH }
}

pub fn set_jmp_depth(depth: usize) {
    unsafe { JMP_DEPTH = depth };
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
    host::init_clock();
    // Pinned module memory: memory32, initial 4096 pages (256 MiB),
    // max 65536 pages (4 GiB), shared. Like the C host
    // (src/main.c allocate_memory, initial_pages == max_pages),
    // the LOGICAL length is the full 4 GiB from the start: the
    // reservation covers the whole address space, the first 4 GiB
    // is RW (pages fault in on touch) and one guard page follows.
    // A growing logical size changed memory.size() under the guest
    // allocator and diverged heap layout from the C host (measured
    // 2026-12-11: heap chased 256 MiB -> 584 MiB during ctors and
    // initialize() then futex-waited on a garbage word).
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
    let initial = 1u64 << 32;
    if unsafe { libc::mprotect(base, initial as usize, libc::PROT_READ | libc::PROT_WRITE) } != 0 {
        eprintln!("mprotect initial failed");
        std::process::exit(1);
    }
    unsafe {
        host::weblox_memory_base = base as *mut u8;
        host::weblox_memory_len = initial;
    }
    eprintln!("stage: reservation ok (4 GiB logical, RW overcommit + guard page)");

    // Pristine guest-globals template for worker fibres, before
    // any guest code runs (workers start from these values).
    fibers::capture_template();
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
        // NOTE: no explicit _embind_initialize_bindings here. The C
        // host (src/main.c) never calls it after ctors — guest
        // __wasm_call_ctors already ran it once (35 registrations).
        // Measured 2026-12-11: calling it again registered a second
        // identical set (70 bindings) and mutated a guest registry
        // region (~15.95 MB) that then diverged from the C host;
        // __main_argc_argv proceeded to futex-wait on a garbage word
        // there instead of spawning pthread #1 as in the C host.
        let t0 = Instant::now();
        eprintln!(
            "stage: embind_initialize_bindings skipped (ctors ran it; C-host parity)"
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

    // Engine main on a root fibre (src/main.c main_turn), then
    // the cooperative scheduler pumps turns/workers/mailboxes.
    // DRIVER_MAIN_ARGV=0 selects the legacy direct-turn loop
    // (main never entered; kept only as a diagnostic baseline —
    // its "turns" measure an unstarted client and are NOT
    // comparable to the C host).
    let use_main = std::env::var_os("DRIVER_MAIN_ARGV").map(|v| v != "0").unwrap_or(true);
    if use_main {
        run_scheduler(warmup, total, drain);
        fetch::shutdown();
        return;
    }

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
    print_turn_stats(&times, drain);
    fetch::shutdown();
}

/// Cooperative scheduler after engine main starts (port of the
/// C host's deferred pump loop, src/deferred.c
/// weblox_deferred_pump + src/main.c loop, minus window/present):
/// resume parked futex waiters, drain the deferred queue,
/// dispatch ready workers, service worker mailboxes, and launch
/// `main_loop_iteration` turn roots when scheduled+ready and no
/// turn root is live. A turn's sample is its wall time from
/// launch to completion minus time parked in futex waits.
fn run_scheduler(warmup: usize, total: usize, drain: bool) {
    let t0 = Instant::now();
    let main_handle = unsafe {
        fibers::run_on_root(fibers::main_entry, core::ptr::null_mut())
    };
    eprintln!(
        "stage: main root dispatched in {:.1} us (handle={main_handle:p}, done={})",
        t0.elapsed().as_secs_f64() * 1e6,
        unsafe { fibers::root_done(main_handle) }
    );
    let deadline_ms = env_u64("DRIVER_DEADLINE_MS", 0);
    let started = Instant::now();
    let mut turn_handle: *mut core::ffi::c_void = core::ptr::null_mut();
    let mut turn_birth: Option<Instant> = None;
    let mut completed = 0usize;
    let mut times: Vec<f64> = Vec::with_capacity(total);
    let mut main_done_logged = false;
    loop {
        if completed >= warmup + total {
            break;
        }
        if deadline_ms > 0 && started.elapsed().as_millis() as u64 >= deadline_ms {
            eprintln!(
                "[sched] deadline {deadline_ms}ms reached after {completed} turns; stopping"
            );
            break;
        }
        let mut progress = false;
        if host::pump_parked() > 0 {
            progress = true;
        }
        if drain {
            let mut ran = 0usize;
            guarded("drain", || {
                ran = host::drain_queue();
            });
            if ran > 0 {
                progress = true;
            }
        }
        // Main-thread fetch completions (src/main.c pumps
        // weblox_http_pump after the deferred pump each iteration).
        if fetch::pump_fetch_main() > 0 {
            progress = true;
        }
        if fibers::pump_worker_starts() > 0 {
            progress = true;
        }
        if fibers::pump_worker_mailboxes() > 0 {
            progress = true;
        }
        if !main_handle.is_null()
            && !main_done_logged
            && unsafe { fibers::root_done(main_handle) }
        {
            main_done_logged = true;
            eprintln!("[sched] engine main root finished (see log above)");
        }
        if !turn_handle.is_null() && unsafe { fibers::root_done(turn_handle) } {
            let wall = turn_birth.map(|b| b.elapsed()).unwrap_or_default();
            let parked = fibers::parked_accum(turn_handle);
            let cpu = wall.saturating_sub(parked);
            if completed >= warmup {
                times.push(cpu.as_secs_f64() * 1e6);
            }
            completed += 1;
            if completed <= 3 || completed % 100 == 0 {
                eprintln!(
                    "turn {} done wall={:.1}us parked={:.1}us cpu={:.1}us",
                    completed - 1,
                    wall.as_secs_f64() * 1e6,
                    parked.as_secs_f64() * 1e6,
                    cpu.as_secs_f64() * 1e6
                );
            }
            unsafe { fibers::root_free(turn_handle) };
            turn_handle = core::ptr::null_mut();
            turn_birth = None;
            progress = true;
        }
        if turn_handle.is_null() && host::scheduled() && host::turns_ready() {
            turn_handle = unsafe {
                fibers::run_on_root(fibers::turn_entry, core::ptr::null_mut())
            };
            if turn_handle.is_null() {
                eprintln!("[sched] turn root allocation failed; stopping");
                break;
            }
            turn_birth = Some(Instant::now());
            progress = true;
        }
        if !progress {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
    }
    eprintln!(
        "[sched] completed={completed} sampled={} main_done={}",
        times.len(),
        main_done_logged
    );
    print_turn_stats(&times, drain);
}

fn print_turn_stats(times: &[f64], drain: bool) {
    if times.is_empty() {
        println!("RUN_TURNS=0");
        println!(
            "engine_us_median=0 engine_us_p95=0 (driver, drain={}, contained_traps={})",
            drain,
            unsafe { TRAPS }
        );
        return;
    }
    let mut sorted = times.to_vec();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let median = sorted[sorted.len() / 2];
    let p95 = sorted[(sorted.len() as f64 * 0.95) as usize];
    println!("RUN_TURNS={}", sorted.len());
    println!("engine_us_median={:.0} engine_us_p95={:.0} (driver, drain={}, contained_traps={})", median, p95, drain, unsafe { TRAPS });
}
