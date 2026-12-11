//! Link the wasm2llvm engine object into the driver:
//! copy it, rename the libc-colliding exports (malloc/free/
//! realloc/memalign — the engine exports them as wasm symbols,
//! and a global `malloc` in the executable would interpose
//! libc process-wide; measured segfault-before-main), then
//! archive it as libwebloxengine.a for the linker.
//!
//! Requires WEBLOX_ENGINE_OBJ=<path to chunked/single .o>.

use std::path::PathBuf;
use std::process::Command;

fn run(cmd: &str, args: &[&str]) {
    let st = Command::new(cmd)
        .args(args)
        .status()
        .unwrap_or_else(|e| panic!("cannot run {cmd}: {e}"));
    assert!(st.success(), "{cmd} {args:?} failed: {st}");
}

fn main() {
    let obj = std::env::var("WEBLOX_ENGINE_OBJ")
        .expect("WEBLOX_ENGINE_OBJ must point at the engine .o (emit one with wasm2llvm emit)");
    println!("cargo:rerun-if-env-changed=WEBLOX_ENGINE_OBJ");
    println!("cargo:rerun-if-changed={obj}");
    let out_dir = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let copy = out_dir.join("engine-renamed.o");
    std::fs::copy(&obj, &copy).unwrap_or_else(|e| panic!("copy {obj}: {e}"));
    let defs = out_dir.join("redefine.txt");
    // Every engine export that collides with a libc/pthread
    // symbol the host process may call (measured: malloc/free
    // hijack the allocator; pthread_self hijacks Rust std's
    // stack-guard init via pthread_getattr_np).
    std::fs::write(
        &defs,
        "malloc wasm_malloc\nfree wasm_free\nrealloc wasm_realloc\nmemalign wasm_memalign\npthread_self wasm_pthread_self\nhtons wasm_htons\n",
    )
    .unwrap();
    // objcopy from binutils; fall back to llvm-objcopy.
    let objcopy = if Command::new("objcopy")
        .arg("--version")
        .stdout(std::process::Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
    {
        "objcopy"
    } else {
        "llvm-objcopy"
    };
    run(
        objcopy,
        &[
            "--redefine-syms",
            defs.to_str().unwrap(),
            copy.to_str().unwrap(),
        ],
    );
    let ar_out = out_dir.join("libwebloxengine.a");
    run(
        "ar",
        &[
            "crs",
            ar_out.to_str().unwrap(),
            copy.to_str().unwrap(),
        ],
    );
    println!("cargo:rustc-link-search=native={}", out_dir.display());
    println!("cargo:rustc-link-lib=static=webloxengine");
    println!("cargo:rustc-link-lib=m");
}
