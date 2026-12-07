//! Experimental Rust host for Weblox.
//!
//! This crate does NOT yet replace the C host.  It owns the process entry
//! point and exposes the engine FFI surface (generated from WC.h) plus a
//! Rust port of `src/guest.h`.  Every other host module is still compiled
//! from C via `build.rs`; port them one at a time by moving their functions
//! here and deleting the C source from the `cc` build.

#![allow(non_snake_case, non_camel_case_types, dead_code)]

include!(concat!(env!("OUT_DIR"), "/bindings.rs"));

// Rust port of src/mem.c: owns the `weblox_instance` global and exposes the
// guest linear-memory base/size.  Compiled out of the C build (see build.rs).
pub mod mem {
    use super::*;

    #[unsafe(no_mangle)]
    pub static mut weblox_instance: *mut w2c_WebClient = core::ptr::null_mut();

    unsafe extern "C" {
        static mut g_mem: wasm_rt_shared_memory_t;
    }

    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn weblox_mem_base() -> *mut u8 {
        g_mem.data
    }

    #[unsafe(no_mangle)]
    pub unsafe extern "C" fn weblox_mem_size() -> u64 {
        g_mem.size
    }
}

// Rust port of src/guest.h.  The C originals remain authoritative until this
// module is wired in; this is the template for how a module gets ported.
pub mod guest {
    use super::*;

    /// Bounds-checked view into guest linear memory.  Returns None on any
    /// out-of-range access, mirroring guest_ptr() in src/guest.h.
    pub fn guest_ptr(address: u32, need: usize) -> Option<*mut u8> {
        unsafe {
            let base = crate::mem::weblox_mem_base();
            let size = crate::mem::weblox_mem_size() as usize;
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
                let limit = (crate::mem::weblox_mem_size() as usize).saturating_sub(address as usize);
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
