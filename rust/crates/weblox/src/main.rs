//! `weblox` — pure-Rust host for the Roblox WebClient wasm engine.
//!
//! This is the rewrite scaffold.  It owns the process entry point, the
//! guest-memory layer and the generated `w2c_env_*` import surface.  The old
//! `host-rs` crate (C modules via `cc`) is reference only.
//!
//! The engine is still the pinned wasm2c archive; that is the only C left in
//! the process and is temporary until wasm2rs replaces it.

#[allow(warnings)]
mod imports;
mod time_js;

use std::path::PathBuf;

use clap::Parser;
use weblox_engine as engine;

#[derive(Debug, Parser)]
#[command(
    name = "weblox",
    version,
    about = "Pure-Rust host for the Roblox WebClient wasm engine"
)]
struct Args {
    /// Run the startup smoke test and exit.
    #[arg(long)]
    self_test: bool,

    /// Place id to join (not wired yet).
    #[arg(long)]
    place_id: Option<u64>,

    /// Path to a settings blob (not wired yet).
    #[arg(long)]
    settings: Option<PathBuf>,

    /// Run the engine constructors after instantiate (debug probe).
    #[arg(long)]
    ctors: bool,

    /// Run one main_loop_iteration after the constructors (debug probe).
    #[arg(long)]
    turn: bool,
}

fn main() -> anyhow::Result<()> {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .try_init();

    let args = Args::parse();

    if args.self_test {
        return self_test(args.ctors, args.turn);
    }

    tracing::info!(
        version = env!("CARGO_PKG_VERSION"),
        place_id = ?args.place_id,
        settings = ?args.settings,
        "weblox rewrite scaffold: window/network modules not wired yet"
    );
    println!(
        "weblox {} (pure-Rust rewrite scaffold)",
        env!("CARGO_PKG_VERSION")
    );
    Ok(())
}

fn self_test(ctors: bool, turn: bool) -> anyhow::Result<()> {
    // Pure-Rust unit gate for the guest-memory boundary; independent of the
    // engine so a broken archive cannot hide a bad pointer check.
    weblox_host::self_test()?;

    println!("CPP_BEGIN");
    engine::init_runtime();
    println!("RT_INIT");

    // SAFETY: the runtime was initialised above and this is the only
    // allocation of the process-wide guest memory.
    unsafe { engine::allocate_memory() };
    println!("MEM={}", engine::memory_size());

    // SAFETY: `w2c_WebClient` is a plain C struct; zero is the C host's
    // `memset` initial state.
    let mut inst: engine::w2c_WebClient = unsafe { core::mem::zeroed() };
    // SAFETY: `inst` is valid, zeroed storage and the memory is allocated.
    unsafe { engine::instantiate(&mut inst as *mut _) };
    println!("SMOKE_OK mem={}", engine::memory_size());

    // The C host called `weblox_fibers_init()` here, before the first wasm
    // call: the JSPI imports file continuation keys in this thread's registry.
    unsafe { engine::fibers::init() };
    // Scheduler imports live in other codegen units; keep them in the link.
    engine::retain_scheduler_imports();

    if ctors || turn {
        unsafe { engine::sys::w2c_WebClient_0x5F_wasm_call_ctors(&mut inst) };
        unsafe { engine::sys::w2c_WebClient_0x5Fembind_initialize_bindings(&mut inst) };
        println!("CTORS_OK");
        if turn {
            unsafe { engine::sys::w2c_WebClient_main_loop_iteration(&mut inst) };
            println!("TURN_OK");
        }
    }

    let Some(meta) = manifest_path() else {
        eprintln!(
            "[host] self-test: no asset metadata (data/meta.json belongs beside the executable)"
        );
        std::process::exit(3);
    };
    if !weblox_host::webtransport::datagram_selftest() {
        eprintln!("[host] self-test: datagram prefix framing failed");
        std::process::exit(3);
    }
    println!("SELFTEST datagram_prefix=ok");
    println!("SELFTEST meta={}", meta.display());
    Ok(())
}

/// `data/meta.json` beside the executable, then in the working directory.
fn manifest_path() -> Option<PathBuf> {
    let mut roots = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            roots.push(dir.to_path_buf());
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        roots.push(cwd);
    }
    for start in roots {
        let mut dir = Some(start.as_path());
        for _ in 0..4 {
            let Some(current) = dir else { break };
            let candidate = current.join("data").join("meta.json");
            if candidate.exists() {
                return Some(candidate);
            }
            dir = current.parent();
        }
    }
    None
}
