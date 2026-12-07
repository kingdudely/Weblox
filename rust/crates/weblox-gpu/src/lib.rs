//! WebGPU backend for the rewrite.
//!
//! `wgpu` replaces Dawn and the C `webgpu.c` facade.  The descriptor decoder
//! (emdawnwebgpu wasm32 structs -> wgpu descriptors) lives here as it is
//! ported; this crate exists now so the cross-compile matrix builds the real
//! dependency stack instead of an empty placeholder.

pub use wgpu;

/// The backend name reported by the scaffold.
pub fn backend_name() -> &'static str {
    "wgpu"
}
