// Build script for the experimental Rust host.
//
// Strategy (incremental port):
//   1. Generate Rust FFI bindings from the pinned engine's WC.h via bindgen.
//   2. Compile the EXISTING C host modules (src/*.c except main.c) with the
//      `cc` crate, so the binary links today without a full port.
//   3. Compile src/main.c with `main` renamed to `weblox_c_main` so the Rust
//      `main` owns the entry point (incremental-port seam).
//   4. Link the prebuilt engine archive (libwebloxengine.a) with --whole-archive.
//   5. Link system deps via pkg-config (SDL3, libcurl, OpenSSL).
//
// Prerequisites: a completed CMake build in ../build (engine archive + stubs.c +
// yyjson).  Override the engine dir with WEBLOX_ENGINE_DIR.
//
// This does NOT port the host to Rust.  It makes cargo the build driver and
// Rust the owner of main(), so modules can be ported one at a time.

use std::env;
use std::path::{Path, PathBuf};

fn main() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let repo = manifest_dir.parent().unwrap().to_path_buf();

    let engine_dir = env::var("WEBLOX_ENGINE_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| repo.join("build").join("engine"));

    let wc_h = engine_dir.join("WC.h");
    if !wc_h.exists() {
        panic!(
            "WC.h not found at {} — run the CMake build first or set WEBLOX_ENGINE_DIR",
            wc_h.display()
        );
    }

    let wabt_dir = repo.join("deps").join("wabt");
    let src_dir = repo.join("src");
    let minicoro_dir = repo.join("deps").join("minicoro");
    let yyjson_dir = repo.join("build").join("assets").join("yyjson").join("src");

    // --- bindgen: engine FFI surface ---
    let mut builder = bindgen::Builder::default()
        .header(wc_h.to_string_lossy())
        .clang_arg(format!("-I{}", engine_dir.display()))
        .clang_arg(format!("-I{}", wabt_dir.display()))
        .clang_arg(format!("-I{}", src_dir.display()))
        .clang_arg(format!("-I{}", minicoro_dir.display()))
        .allowlist_type("w2c_.*")
        .allowlist_type("wasm_rt_.*")
        .allowlist_function("w2c_.*")
        .allowlist_function("wasm2c_.*")
        .allowlist_function("wasm_rt_.*")
        .allowlist_var("w2c_.*")
        .rustified_enum(".*")
        .derive_debug(true)
        .derive_default(true)
        .size_t_is_usize(true);
    if yyjson_dir.exists() {
        builder = builder.clang_arg(format!("-I{}", yyjson_dir.display()));
    }
    let bindings = builder.generate().expect("bindgen failed");
    let out = PathBuf::from(env::var("OUT_DIR").unwrap());
    bindings
        .write_to_file(out.join("bindings.rs"))
        .expect("write bindings");

    // --- cc: compile the existing C host modules (everything except main.c) ---
    let mut cc_build = cc::Build::new();
    cc_build
        .std("c11")
        .include(&engine_dir)
        .include(&wabt_dir)
        .include(&src_dir)
        .include(&minicoro_dir)
        .include(repo.join("deps"))
        .include(repo.join("build").join("assets").join("ngtcp2-src").join("ngtcp2-1.26.0").join("lib").join("includes"))
        .include(repo.join("build").join("assets").join("ngtcp2-build").join("lib").join("includes"))
        .include(repo.join("build").join("assets").join("ngtcp2-src").join("ngtcp2-1.26.0").join("crypto").join("includes"))
        .include(repo.join("build").join("assets").join("nghttp3-src").join("nghttp3-1.19.0").join("lib").join("includes"))
        .include(repo.join("build").join("assets").join("native-dawn-0.1.6-linux-x64").join("include"))
        .include(repo.join("build"))
        .define("WEBLOX_HAVE_SDL3", "1")
        .define("WEBLOX_USE_HTTP", "1")
        .define("_GNU_SOURCE", "1")
        .define("WEBLOX_HAVE_NGTCP2", "1")
        .define("WEBLOX_HAVE_NGHTTP3", "1")
        .define("WEBLOX_HAVE_NGTCP2_TLS", "1")
        .define("WEBLOX_HAVE_DAWN", "1")
        .define("WEBLOX_HAVE_DAWN_SURFACE", "1")
        .define("WEBLOX_SOURCE_DIR", format!("\"{}\"", repo.display()).as_str())
        .define("WEBLOX_ASSET_VERSION", "\"experimental\"");
    if yyjson_dir.exists() {
        cc_build.include(&yyjson_dir);
    }

    let engine_mode = env::var("WEBLOX_ENGINE_MODE").unwrap_or_else(|_| "prebuilt".into());
    if engine_mode == "source" {
        cc_build.define("WEBLOX_SOURCE_MODE", "1");
    }

    for entry in std::fs::read_dir(&src_dir).unwrap().flatten() {
        let p = entry.path();
        if p.extension().and_then(|e| e.to_str()) != Some("c") {
            continue;
        }
        let name = p.file_name().unwrap().to_string_lossy();
        if name == "main.c" {
            continue;
        }
        cc_build.file(&p);
    }
    let stubs = repo.join("build").join("stubs.c");
    if stubs.exists() {
        cc_build.file(&stubs);
    }
    // wasm-rt-impl*.c are already inside libwebloxengine.a; do not recompile.
    let yyjson_c = yyjson_dir.join("yyjson.c");
    if yyjson_c.exists() {
        cc_build.file(&yyjson_c);
    }
    cc_build.compile("webloxhost_c");

    // --- main.c compiled with main renamed -> weblox_c_main (port seam) ---
    let mut main_build = cc::Build::new();
    main_build
        .std("c11")
        .file(src_dir.join("main.c"))
        .include(&engine_dir)
        .include(&wabt_dir)
        .include(&src_dir)
        .include(&minicoro_dir)
        .include(repo.join("deps"))
        .include(repo.join("build").join("assets").join("ngtcp2-src").join("ngtcp2-1.26.0").join("lib").join("includes"))
        .include(repo.join("build").join("assets").join("ngtcp2-build").join("lib").join("includes"))
        .include(repo.join("build").join("assets").join("ngtcp2-src").join("ngtcp2-1.26.0").join("crypto").join("includes"))
        .include(repo.join("build").join("assets").join("nghttp3-src").join("nghttp3-1.19.0").join("lib").join("includes"))
        .include(repo.join("build").join("assets").join("native-dawn-0.1.6-linux-x64").join("include"))
        .include(repo.join("build"))
        .define("main", "weblox_c_main")
        .define("WEBLOX_HAVE_SDL3", "1")
        .define("WEBLOX_USE_HTTP", "1")
        .define("_GNU_SOURCE", "1")
        .define("WEBLOX_HAVE_NGTCP2", "1")
        .define("WEBLOX_HAVE_NGHTTP3", "1")
        .define("WEBLOX_HAVE_NGTCP2_TLS", "1")
        .define("WEBLOX_HAVE_DAWN", "1")
        .define("WEBLOX_HAVE_DAWN_SURFACE", "1")
        .define("WEBLOX_SOURCE_DIR", format!("\"{}\"", repo.display()).as_str())
        .define("WEBLOX_ASSET_VERSION", "\"experimental\"");
    if yyjson_dir.exists() {
        main_build.include(&yyjson_dir);
    }
    if engine_mode == "source" {
        main_build.define("WEBLOX_SOURCE_MODE", "1");
    }
    main_build.compile("weblox_main_c");

    // --- link engine archive (whole-archive) ---
    let engine_lib = engine_dir.join("lib").join("libwebloxengine.a");
    let engine_lib = if engine_lib.exists() {
        engine_lib
    } else {
        let alt = engine_dir.join("libwebloxengine.a");
        if alt.exists() {
            alt
        } else {
            panic!("engine archive not found in {}", engine_dir.display());
        }
    };
    println!("cargo:rustc-link-search=native={}", engine_lib.parent().unwrap().display());
    println!("cargo:rustc-link-arg=-Wl,--whole-archive");
    println!("cargo:rustc-link-arg={}", engine_lib.display());
    println!("cargo:rustc-link-arg=-Wl,--no-whole-archive");

    // --- system deps via pkg-config ---
    for pkg in ["sdl3", "libcurl", "openssl"] {
        let lib = pkg_config::Config::new()
            .atleast_version("0")
            .probe(pkg)
            .unwrap_or_else(|e| panic!("pkg-config {} failed: {}", pkg, e));
        for path in lib.include_paths {
            println!("cargo:include={}", path.display());
        }
    }

    println!("cargo:rustc-link-arg=-Wl,--start-group");
    // ngtcp2 / nghttp3 (built by CMake)
    let ngtcp2_lib = repo.join("build").join("assets").join("ngtcp2-build").join("lib");
    let ngtcp2_crypto = repo.join("build").join("assets").join("ngtcp2-build").join("crypto").join("ossl");
    let nghttp3_lib = repo.join("build").join("assets").join("nghttp3-build").join("lib");
    for d in [&ngtcp2_lib, &ngtcp2_crypto, &nghttp3_lib] {
        if d.exists() {
            println!("cargo:rustc-link-search=native={}", d.display());
        }
    }
    // Link the prebuilt static archives by full path so their symbols resolve
    // against the host code bundled into libweblox_host_rs (cargo does not
    // propagate -l for these reliably).
    for (dir, name) in [
        (ngtcp2_lib.clone(), "libngtcp2.a"),
        (ngtcp2_crypto.clone(), "libngtcp2_crypto_ossl.a"),
        (nghttp3_lib.clone(), "libnghttp3.a"),
    ] {
        let p = dir.join(name);
        if p.exists() {
            println!("cargo:rustc-link-arg={}", p.display());
        }
    }

    println!("cargo:rustc-link-lib=m");
    println!("cargo:rustc-link-lib=pthread");
    println!("cargo:rustc-link-lib=dl");
    println!("cargo:rustc-link-lib=SDL3");
    println!("cargo:rustc-link-lib=curl");
    println!("cargo:rustc-link-lib=ssl");
    println!("cargo:rustc-link-lib=crypto");

    println!("cargo:rustc-link-arg=-Wl,--end-group");
    let dawn_lib = repo.join("build").join("assets").join("native-dawn-0.1.6-linux-x64").join("lib");
    if dawn_lib.exists() {
        println!("cargo:rustc-link-search=native={}", dawn_lib.display());
        println!("cargo:rustc-link-lib=dylib=webgpu_dawn");
        println!("cargo:rustc-link-arg=-Wl,-rpath,{}", dawn_lib.display());
    }

    println!("cargo:rerun-if-changed={}", wc_h.display());
    println!("cargo:rerun-if-env-changed=WEBLOX_ENGINE_DIR");
    println!("cargo:rerun-if-env-changed=WEBLOX_ENGINE_MODE");
}

fn find_lib(base: &Path) -> Option<PathBuf> {
    if !base.exists() {
        return None;
    }
    for entry in walkdir(base) {
        let fname = entry.file_name().map(|s| s.to_string_lossy()).unwrap_or_default();
        if fname.starts_with("lib") && entry.extension().and_then(|e| e.to_str()) == Some("a") {
            return entry.parent().map(|p| p.to_path_buf());
        }
    }
    None
}

fn walkdir(root: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        if let Ok(rd) = std::fs::read_dir(&d) {
            for e in rd.flatten() {
                let p = e.path();
                if p.is_dir() {
                    stack.push(p);
                } else {
                    out.push(p);
                }
            }
        }
    }
    out
}
