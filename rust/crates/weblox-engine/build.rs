//! Generate the Rust ABI surface from the pinned `WC.h`.
//!
//! Only engine-owned symbols are generated (`wasm2c_*`, `wasm_rt_*` and the
//! `w2c_WebClient` struct).  The `w2c_env_*` imports are deliberately blocked:
//! the pure-Rust host defines them itself (see `tools/gen_rust_stubs.py`).

use std::env;
use std::path::PathBuf;

fn main() {
    let manifest = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    // rust/crates/weblox-engine -> rust/crates -> rust -> repo root
    let repo = manifest
        .parent()
        .and_then(|p| p.parent())
        .and_then(|p| p.parent())
        .expect("crate is inside rust/crates/")
        .to_path_buf();

    let engine_dir = env::var("WEBLOX_ENGINE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| repo.join("build").join("engine"));
    // CMake copies the header to the root; a release tarball keeps it under
    // include/.
    let wc_h = [
        engine_dir.join("WC.h"),
        engine_dir.join("include").join("WC.h"),
    ]
    .into_iter()
    .find(|p| p.exists())
    .unwrap_or_else(|| {
        panic!(
            "WC.h not found under {} — run the CMake build first or set WEBLOX_ENGINE_DIR",
            engine_dir.display()
        )
    });
    let wabt = repo.join("deps").join("wabt");

    let bindings = bindgen::Builder::default()
        .header(wc_h.to_string_lossy())
        .clang_arg(format!("-I{}", engine_dir.display()))
        .clang_arg(format!("-I{}", wabt.display()))
        .allowlist_type("w2c_WebClient")
        .allowlist_type("w2c_env")
        .allowlist_type("w2c_wasi__snapshot__preview1")
        .allowlist_type("wasm_rt_.*")
        .allowlist_function("wasm2c_.*")
        .allowlist_function("w2c_WebClient_.*")
        .allowlist_function("wasm_rt_.*")
        .allowlist_var("wasm2c_.*")
        .blocklist_function("w2c_env_.*")
        .size_t_is_usize(true)
        .derive_debug(true)
        .derive_default(true)
        .generate()
        .expect("bindgen failed");

    let out = PathBuf::from(env::var("OUT_DIR").unwrap());
    bindings
        .write_to_file(out.join("bindings.rs"))
        .expect("write bindings");

    println!("cargo:rerun-if-changed={}", wc_h.display());
    println!("cargo:rerun-if-env-changed=WEBLOX_ENGINE_DIR");

    // The trap buffer is thread-local and only C can address it on stable
    // Rust; see rt-shim.c.  `cc` follows the target and honours CC_<target>,
    // which is how cargo-xwin and the osxcross step provide a cross compiler.
    let shim = manifest.join("rt-shim.c");
    cc::Build::new()
        .file(&shim)
        .include(&wabt)
        .warnings(true)
        .compile("weblox_rt_shim");
    println!("cargo:rerun-if-changed={}", shim.display());
}
