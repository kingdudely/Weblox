//! `weblox` — pure-Rust host for the Roblox WebClient wasm engine.
//!
//! This is the rewrite scaffold.  It owns the process entry point and the
//! guest-memory layer; every other host module is ported here one at a time.
//! The old `host-rs` crate (C modules via `cc`) is reference only.

use clap::Parser;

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
    settings: Option<std::path::PathBuf>,
}

fn main() -> anyhow::Result<()> {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .try_init();

    let args = Args::parse();

    if args.self_test {
        return weblox_host::self_test();
    }

    tracing::info!(
        version = env!("CARGO_PKG_VERSION"),
        place_id = ?args.place_id,
        settings = ?args.settings,
        "weblox rewrite scaffold: engine and host modules not wired yet"
    );
    println!(
        "weblox {} (pure-Rust rewrite scaffold)",
        env!("CARGO_PKG_VERSION")
    );
    Ok(())
}
