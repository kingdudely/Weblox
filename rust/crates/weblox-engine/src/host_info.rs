//! Host capability imports (the parts of `src/host_info.c` the engine needs
//! before the first turn).

use crate::g_mem;
use core::ffi::c_void;

/// The shared memory is reserved at the module's declared maximum, so a resize
/// request is granted exactly when it already fits.  The C host denies the
/// rest and logs the size; the guest treats 0 as failure and reports it.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn w2c_env_emscripten_resize_heap(
    _env: *mut c_void,
    want: u32,
) -> u32 {
    let ok = want as u64 <= g_mem.size;
    if !ok {
        use std::io::Write;
        let _ = writeln!(std::io::stderr(), "[host] resize_heap({want}) denied");
    }
    ok as u32
}
