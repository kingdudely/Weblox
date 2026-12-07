//! Link the prebuilt wasm2c archive into the pure-Rust host.
//!
//! The archive is per-target (see `deps/pins.env`); the Linux x64 build is the
//! only one present locally today.  `WEBLOX_ENGINE_DIR` overrides the path.

use std::env;
use std::path::PathBuf;

fn main() {
    let manifest = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    // rust/crates/weblox -> rust/crates -> rust -> repo root
    let repo = manifest
        .parent()
        .and_then(|p| p.parent())
        .and_then(|p| p.parent())
        .expect("crate is inside rust/crates/")
        .to_path_buf();

    let engine_dir = env::var("WEBLOX_ENGINE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| repo.join("build").join("engine"));

    let candidates = [
        engine_dir.join("lib").join("libwebloxengine.a"),
        engine_dir.join("lib").join("webloxengine.lib"),
        engine_dir.join("libwebloxengine.a"),
        engine_dir.join("webloxengine.lib"),
    ];
    let archive = candidates
        .iter()
        .find(|p| p.exists())
        .unwrap_or_else(|| panic!("engine archive not found under {}", engine_dir.display()));

    // Whole-archive keeps every wasm-rt entry point the archive carries; a
    // plain -l would drop members the host has not referenced yet.  The flag
    // spelling is linker-specific, and MSVC has no libm/pthread/dl.
    match env::var("CARGO_CFG_TARGET_OS").as_deref() {
        Ok("linux") => {
            println!("cargo:rustc-link-arg=-Wl,--whole-archive");
            println!("cargo:rustc-link-arg={}", archive.display());
            println!("cargo:rustc-link-arg=-Wl,--no-whole-archive");
            println!("cargo:rustc-link-lib=m");
            println!("cargo:rustc-link-lib=pthread");
            println!("cargo:rustc-link-lib=dl");
        }
        Ok("macos") => {
            println!("cargo:rustc-link-arg=-Wl,-force_load,{}", archive.display());
        }
        Ok("windows") => {
            println!("cargo:rustc-link-arg=/WHOLEARCHIVE:{}", archive.display());
        }
        other => panic!("unsupported engine link target: {other:?}"),
    }

    println!("cargo:rerun-if-changed={}", archive.display());
    println!("cargo:rerun-if-env-changed=WEBLOX_ENGINE_DIR");
}
