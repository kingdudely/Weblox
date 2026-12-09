//! Minimal direct WebAssembly -> LLVM translator for Weblox.
//!
//! Design (see `docs/WASM2LLVM.md` in the Weblox tree):
//! - one crate inside Weblox at `tools/wasm2llvm`, standalone (not in the
//!   `rust/` host workspace, so host builds never inherit LLVM deps)
//! - `wasmparser` for parsing/visiting, inkwell for LLVM (added with the
//!   emission milestones), rayon for per-function parallel translation
//! - our own generated code carries pure wasm signatures: no vmctx or
//!   instance pointer, memory via one host-exported base symbol, imports
//!   as direct link-time `extern "C"` symbols
//!
//! Milestone 0 is this module: parse a module once and report a census
//! (sections, types, imports, operators actually used) plus a signature
//! manifest. The census *defines* the translator's implementation
//! checklist for the pinned module — nothing speculative (no GC,
//! memory64, multi-memory, or components) gets built.

pub mod parse;
pub mod plan;

#[cfg(any(feature = "llvm19", feature = "llvm23"))]
pub mod body;
#[cfg(any(feature = "llvm19", feature = "llvm23"))]
pub mod emit;

pub use parse::{census, manifest, Census, ImportInfo, ModuleInfo};
pub use plan::{parse_plan, render_plan_summary, render_stub_host, Plan};
