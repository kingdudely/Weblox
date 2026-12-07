// Rust owns the process entry point.  For now it delegates to the (unchanged)
// C main, renamed to weblox_c_main by build.rs.  Port main.c incrementally by
// moving pieces of weblox_c_main's logic into this file and deleting them from
// src/main.c (guarded by cfg so both sides don't define the same symbol).
//
// The guest module in lib.rs is the template for porting a host module.

use std::env;

fn main() {
    let args: Vec<*const i8> = env::args()
        .map(|s| {
            // Leak the string so its pointer stays valid for the whole process;
            // matches the lifetime C's argv has.
            let b = s.into_bytes();
            let ptr = b.as_ptr() as *const i8;
            std::mem::forget(b);
            ptr
        })
        .collect();
    let argc = args.len() as i32;
    // Keep a stable backing array for argv (args vec may reallocate on push,
    // but we're done pushing).  Re-point is fine.
    let argv = args.as_ptr();
    let code = weblox_host_rs::run(argc, argv);
    std::process::exit(code);
}

// Pull in the library crate (same package) for the FFI run() helper.
use weblox_host_rs as weblox_host_rs;
