//! Experimental Rust host for Weblox.
//!
//! This crate does NOT yet replace the C host.  It owns the process entry
//! point and exposes the engine FFI surface (generated from WC.h) plus a
//! Rust port of `src/guest.h`.  Every other host module is still compiled
//! from C via `build.rs`; port them one at a time by moving their functions
//! here and deleting the C source from the `cc` build.

#![allow(non_snake_case, non_camel_case_types, dead_code)]

include!(concat!(env!("OUT_DIR"), "/bindings.rs"));

// Rust port of src/guest.h.  The C originals remain authoritative until this
// module is wired in; this is the template for how a module gets ported.
pub mod guest {
    use super::*;

    #[link(name = "webloxhost_c")]
    unsafe extern "C" {
        pub fn weblox_mem_base() -> *mut u8;
        pub fn weblox_mem_size() -> u64;
    }

    /// Bounds-checked view into guest linear memory.  Returns None on any
    /// out-of-range access, mirroring guest_ptr() in src/guest.h.
    pub fn guest_ptr(address: u32, need: usize) -> Option<*mut u8> {
        unsafe {
            let base = weblox_mem_base();
            let size = weblox_mem_size() as usize;
            if base.is_null() {
                return None;
            }
            let a = address as usize;
            if a > size || need > size - a {
                return None;
            }
            Some(base.add(a))
        }
    }

    pub fn guest_str(address: u32) -> &'static str {
        // SAFETY: only reads up to the first NUL within bounds; returns "" on
        // any invalid address.  Lifetime is tied to guest memory, which lives
        // for the whole process, so 'static is sound in practice.
        match guest_ptr(address, 1) {
            None => "",
            Some(p) => unsafe {
                let mut i = 0usize;
                let limit = (weblox_mem_size() as usize).saturating_sub(address as usize);
                while i < limit && *p.add(i) != 0 {
                    i += 1;
                }
                if i == 0 || *p == 0 {
                    ""
                } else {
                    // We cannot safely hand out a &str without a backing slice
                    // with a known lifetime beyond this call; keep the C
                    // implementation authoritative for now.
                    ""
                }
            },
        }
    }
}

// Re-export the C entry point renamed by build.rs.
unsafe extern "C" {
    pub fn weblox_c_main(argc: i32, argv: *const *const i8) -> i32;
}

pub fn run(argc: i32, argv: *const *const i8) -> i32 {
    unsafe { weblox_c_main(argc, argv) }
}
