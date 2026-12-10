//! Skeleton + body emission over inkwell (milestones 2–8
//! bodies; chunked parallel emission for the pinned module).
//!
//! Shape (see `docs/WASM2LLVM.md`): pure wasm signatures (no vmctx,
//! no hidden arguments) except multi-result functions, which return
//! an LLVM struct of their results — the standard single-value
//! encoding, identical for internal calls and host imports.
//! Imports are external declarations named by
//! [`crate::parse::host_symbol_for`]; the single memory (imported
//! or defined) lives behind `weblox_memory_base`, a `ptr` variable
//! defined (null) in the engine object that the host declares
//! `extern` and assigns its mapping to before `weblox_init`.
//! Defined functions are external (`weblox_f<index>` — external
//! so chunk objects link across `ld -r`): milestones 2–8
//! translate numeric/control bodies, checked memory + bulk
//! ops, tables/`call_indirect`, the regular SIMD set, atomics,
//! and EH for real (see `body.rs`); a body containing an
//! unsupported operator keeps its trapping stub and is counted
//! in `BuildStats`. Export wrappers forward to the real
//! body/import.
//!
//! Milestone 4 (tables): a funcref value is a pointer to a
//! per-function descriptor `weblox_desc<index>` holding
//! `{ fn_ptr, canonical_type_id }` (type ids canonicalize
//! structurally identical signatures, so duplicate type-section
//! entries match). Tables are mutable descriptor-pointer arrays
//! sized to their declared maximum when bounded (else their
//! initial size), with an `i64` length variable per table;
//! `call_indirect` checks bounds + null + descriptor type id
//! before calling through the descriptor.
//!
//! Host memory contract (milestone 3): besides `weblox_memory_base`
//! the host assigns `weblox_memory_len` (current length in *bytes*,
//! engine-defined `u64` defined alongside the base) before
//! `weblox_init`. `memory.grow` calls the host function
//! `weblox_memory_grow(delta_pages) -> prev_pages | -1` (address
//! type follows the memory's index type); a successful grow must
//! update base/len before returning, a failed one must leave both
//! unchanged. Bounds checks read the len variable, so no call is
//! needed per access.
//!
//! Guard-page elision (memory32 only): per-access bounds
//! checks are omitted for scalar/atomic accesses when
//! the memory is memory32 (SIMD memory ops keep theirs —
//! measured backend narrowing of v128 loads feeding lane
//! extracts would otherwise silently succeed on
//! partially-OOB accesses). The host contract then requires
//! `weblox_memory_base` to point at a reservation covering
//! the full 4 GiB address space with PROT_NONE guard pages
//! after it, so out-of-bounds accesses fault (SIGSEGV)
//! instead of trapping via `llvm.trap`. Bulk operators
//! (`memory.copy/fill/init`) keep explicit checks, atomic
//! alignment guards stay, and memory64 keeps all checks
//! (no feasible reservation). `weblox_memory_len` is still
//! maintained for `memory.size` and the bulk checks.
//!
//! Host atomic contract (milestone 6): `memory.atomic.wait32/
//! wait64/notify` forward to host functions (address is always
//! `u64` — the engine has already bounds/alignment-checked the
//! effective address in its own memory):
//! - `weblox_mem_atomic_notify(addr, count) -> woken_count`
//! - `weblox_mem_atomic_wait32(addr, expected_i32, timeout_ns)`
//!   and `..._wait64(addr, expected_i64, timeout_ns)` ->
//!   `0` woken, `1` not-equal, `2` timed out
//!
//! `timeout_ns` is a signed nanosecond count, negative =
//! infinite; the host re-reads the word at `addr` via
//! `weblox_memory_base` and parks per its own fibre/thread
//! policy). Wait on a non-shared memory never reaches the
//! host — the engine traps first.
//!
//! Host EH contract (milestone 8): none beyond libc. `try_table`
//! registers a handler node (previous-handler pointer + setjmp
//! buffer) on the engine-internal `weblox_eh_head` stack and
//! snapshots the operand stack to a malloc'd buffer; `throw`
//! mallocs an exnref object `{ tag, nargs, 16-byte slots }`,
//! publishes it in `weblox_eh_current`, and longjmps to the
//! nearest handler, whose landing block matches the tag against
//! its catch clauses (restoring the snapshot prefix below the
//! target label plus the tag operands) or re-longjmps outward.
//! Uncaught exceptions trap. The whole mechanism is
//! setjmp/longjmp/malloc/free — no personality routine and no
//! C++ runtime in the final link. (Snapshot buffers of handler
//! frames that a longjmp skips over are leaked; handler-stack
//! pops run on every structured exit — br/br_if/br_table/return/
//! fall-through — via trampolines where the exit is conditional.)
//!
//! Emission shape (chunked, since the single-module emit died
//! under memory pressure on the pinned module in CI): a
//! skeleton object defines all shared state (memory vars,
//! descriptors, tables, data/elem blobs, EH globals, export
//! wrappers/aliases, `weblox_init`, import declarations) and
//! one object per defined-function range defines those bodies
//! (declaring the shared state extern); `ld -r` links them.
//! Chunks build in parallel threads, each with its own LLVM
//! context — peak RSS is one chunk, not the whole module.
//! The single-module builder (`build_module_with_bodies`)
//! remains for fixture tests and `--ir` dumps. There is no
//! `weblox_import_refs` scaffold anymore (removed when
//! milestone 8 translated the last stubbed bodies): an import
//! with no call site legitimately emits no relocation, so the
//! CI undefined-symbol gate is subset-, not equality-based.
//!
//! `weblox_init` performs the active-data `memcpy`s and calls the
//! start function. Table contents are a static initializer composed
//! from the table init expression plus active elem segments, so
//! init needs no per-element stores. Active data segments start
//! (statically) with length 0 in `weblox_data_len`, their dropped
//! post-instantiation state; passive lengths are the segment sizes
//! until `data.drop` stores 0.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::error::Error;
use std::ffi::CString;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use inkwell::builder::Builder;
use inkwell::context::Context;
use inkwell::module::{Linkage, Module};
use inkwell::passes::PassBuilderOptions;
use inkwell::targets::{
    CodeModel, FileType, InitializationConfig, RelocMode, Target, TargetMachine, TargetTriple,
};
use inkwell::types::{AsTypeRef, BasicMetadataTypeEnum, BasicTypeEnum, FunctionType, VectorType};
use inkwell::values::{
    AsValueRef, BasicValue, BasicValueEnum, FunctionValue, GlobalValue, PointerValue, ValueKind,
};
use inkwell::{AddressSpace, OptimizationLevel};
use wasmparser::{ExternalKind, FunctionBody, Operator, Parser, Payload, ValType};

use crate::body;

use crate::plan::{ConstVal, DataSegKind, ElemItem, ElemSegKind, Plan, PlanImportKind, Sig};

#[cfg(all(feature = "llvm19", feature = "llvm23"))]
compile_error!("enable exactly one of the llvm19 / llvm23 features");

pub type Result<T> = std::result::Result<T, Box<dyn Error>>;

#[derive(Debug, Clone, Default)]
pub struct EmitOpts {
    /// Target triple; host triple when `None`.
    pub triple: Option<String>,
    /// LLVM optimization level 0..=3 for object emission (0 = None;
    /// the skeleton is not the place to spend minutes optimizing
    /// stubs — milestone 9 owns full O3).
    pub opt_level: u32,
}

fn addr0() -> AddressSpace {
    AddressSpace::from(0u16)
}

pub(crate) fn llvm_type<'ctx>(ctx: &'ctx Context, ty: &ValType) -> BasicTypeEnum<'ctx> {
    match ty {
        ValType::I32 => ctx.i32_type().into(),
        ValType::I64 => ctx.i64_type().into(),
        ValType::F32 => ctx.f32_type().into(),
        ValType::F64 => ctx.f64_type().into(),
        ValType::V128 => ctx.i8_type().vec_type(16).into(),
        // funcref / externref / exnref / typed refs: opaque pointers.
        ValType::Ref(_) => ctx.ptr_type(addr0()).into(),
    }
}

pub(crate) fn wasm_func_type<'ctx>(ctx: &'ctx Context, sig: &Sig) -> FunctionType<'ctx> {
    let params: Vec<BasicMetadataTypeEnum<'ctx>> = sig
        .params
        .iter()
        .map(|t| llvm_type(ctx, t).into())
        .collect();
    if sig.results.is_empty() {
        return ctx.void_type().fn_type(&params, false);
    }
    let ret = if sig.results.len() == 1 {
        llvm_type(ctx, &sig.results[0])
    } else {
        let tys: Vec<BasicTypeEnum<'ctx>> = sig.results.iter().map(|t| llvm_type(ctx, t)).collect();
        ctx.struct_type(&tys, false).into()
    };
    match ret {
        BasicTypeEnum::IntType(t) => t.fn_type(&params, false),
        BasicTypeEnum::FloatType(t) => t.fn_type(&params, false),
        BasicTypeEnum::PointerType(t) => t.fn_type(&params, false),
        BasicTypeEnum::VectorType(t) => t.fn_type(&params, false),
        BasicTypeEnum::ArrayType(t) => t.fn_type(&params, false),
        BasicTypeEnum::StructType(t) => t.fn_type(&params, false),
        BasicTypeEnum::ScalableVectorType(t) => t.fn_type(&params, false),
    }
}

/// Canonical type id per type-section index: structurally
/// identical signatures share an id (first occurrence wins), so
/// `call_indirect` type checks are structural, not index-based.
fn canonical_type_ids(types: &[Sig]) -> Vec<u32> {
    let mut uniq: Vec<&Sig> = Vec::new();
    types
        .iter()
        .map(|sig| {
            if let Some(pos) = uniq.iter().position(|u| *u == sig) {
                pos as u32
            } else {
                uniq.push(sig);
                (uniq.len() - 1) as u32
            }
        })
        .collect()
}

fn const_pointer<'ctx>(
    ctx: &'ctx Context,
    v: &ConstVal,
    descs: &[PointerValue<'ctx>],
) -> Result<PointerValue<'ctx>> {
    match v {
        ConstVal::NullRef => Ok(ctx.ptr_type(addr0()).const_null()),
        // A funcref const is the function's descriptor pointer.
        ConstVal::FuncRef(i) => descs
            .get(*i as usize)
            .copied()
            .ok_or_else(|| format!("func index {i} out of range").into()),
        other => Err(format!("expected ref const, got {}", other.kind_name()).into()),
    }
}

fn const_value<'ctx>(
    ctx: &'ctx Context,
    v: &ConstVal,
    descs: &[PointerValue<'ctx>],
) -> Result<BasicValueEnum<'ctx>> {
    Ok(match v {
        ConstVal::I32(x) => ctx
            .i32_type()
            .const_int(*x as u32 as u64, false)
            .as_basic_value_enum(),
        ConstVal::I64(x) => ctx
            .i64_type()
            .const_int(*x as u64, false)
            .as_basic_value_enum(),
        ConstVal::F32(bits) => ctx
            .f32_type()
            .const_float(f32::from_bits(*bits) as f64)
            .as_basic_value_enum(),
        ConstVal::F64(bits) => ctx
            .f64_type()
            .const_float(f64::from_bits(*bits))
            .as_basic_value_enum(),
        ConstVal::V128(bytes) => {
            let elems: Vec<_> = bytes
                .iter()
                .map(|b| ctx.i8_type().const_int(*b as u64, false))
                .collect();
            VectorType::const_vector(&elems).as_basic_value_enum()
        }
        ConstVal::NullRef | ConstVal::FuncRef(_) => {
            const_pointer(ctx, v, descs)?.as_basic_value_enum()
        }
    })
}

/// inkwell 0.11 has no alias constructor; `LLVMAddAlias2` is stable
/// across LLVM 19/23 and inkwell re-exports `llvm_sys`.
fn add_alias(module: &Module, ty: BasicTypeEnum, aliasee: &GlobalValue, name: &str) -> Result<()> {
    let cname =
        CString::new(name).map_err(|_| format!("export name {name:?} contains a NUL byte"))?;
    let v = unsafe {
        inkwell::llvm_sys::core::LLVMAddAlias2(
            module.as_mut_ptr(),
            ty.as_type_ref(),
            0,
            aliasee.as_value_ref(),
            cname.as_ptr(),
        )
    };
    if v.is_null() {
        return Err(format!("failed to create alias for export {name:?}").into());
    }
    Ok(())
}

fn map_builder<T, E: std::fmt::Display>(r: std::result::Result<T, E>) -> Result<T> {
    r.map_err(|e| e.to_string()).map_err(Into::into)
}

/// Per-build body-translation tally: how many defined functions
/// got real bodies, how many kept trapping stubs, and which
/// unsupported operators caused the stubs (first unsupported
/// operator per stubbed function, plus `translate-error`).
#[derive(Debug, Default)]
pub struct BuildStats {
    pub translated: u32,
    pub stubbed: u32,
    /// (operator name, stubbed-function count), sorted by count
    /// descending then name.
    pub unsupported: Vec<(String, u32)>,
}

/// Collect raw function bodies from module bytes, in defined order.
pub fn collect_bodies(bytes: &[u8]) -> Result<Vec<FunctionBody<'_>>> {
    let mut bodies = Vec::new();
    for payload in Parser::new(0).parse_all(bytes) {
        if let Payload::CodeSectionEntry(body) = payload? {
            bodies.push(body);
        }
    }
    Ok(bodies)
}

fn make_stub<'ctx>(ctx: &'ctx Context, builder: &Builder<'ctx>, f: FunctionValue<'ctx>) {
    for bb in f.get_basic_blocks() {
        unsafe {
            let _ = bb.delete();
        }
    }
    let entry = ctx.append_basic_block(f, "entry");
    builder.position_at_end(entry);
    let _ = builder.build_unreachable();
}

/// Build the skeleton LLVM module for a plan (every defined
/// function is a trapping stub; no bodies). The returned module
/// borrows `ctx`; verify() has already run.
pub fn build_module<'ctx>(ctx: &'ctx Context, plan: &Plan) -> Result<Module<'ctx>> {
    Ok(build_module_inner(ctx, plan, None, &host_triple())?.0)
}

/// Build with real body translation for supported operators.
/// Returns the module and the translation tally.
pub fn build_module_with_bodies<'ctx, 'b>(
    ctx: &'ctx Context,
    plan: &Plan,
    bytes: &'b [u8],
) -> Result<(Module<'ctx>, BuildStats)>
where
    'b: 'ctx,
{
    build_module_with_bodies_triple(ctx, plan, bytes, &host_triple())
}

/// As `build_module_with_bodies` with an explicit target
/// triple (drives EH allocator symbol naming).
pub fn build_module_with_bodies_triple<'ctx, 'b>(
    ctx: &'ctx Context,
    plan: &Plan,
    bytes: &'b [u8],
    triple: &str,
) -> Result<(Module<'ctx>, BuildStats)>
where
    'b: 'ctx,
{
    let bodies = collect_bodies(bytes)?;
    build_module_inner(ctx, plan, Some(&bodies), triple)
}

/// Host memory-grow + atomic wait/notify declarations (shared by
/// the skeleton module, which defines the base/len variables,
/// and chunk modules, which declare everything). Declarations
/// only — a module whose bodies never grow/wait emits no
/// relocation for them.
/// Guard-page elision applies to memory32 only (a 4 GiB
/// reservation + guard pages is impossible for memory64).
fn elide_bounds_for(plan: &Plan) -> bool {
    plan.memory.as_ref().is_some_and(|m| !m.ty.memory64)
}

fn declare_host_mem_fns<'ctx>(
    ctx: &'ctx Context,
    module: &Module<'ctx>,
    plan: &Plan,
) -> (
    Option<FunctionValue<'ctx>>,
    Option<FunctionValue<'ctx>>,
    Option<FunctionValue<'ctx>>,
    Option<FunctionValue<'ctx>>,
) {
    if plan.memory.is_none() {
        return (None, None, None, None);
    }
    let memory64 = plan.memory.as_ref().is_some_and(|m| m.ty.memory64);
    let addr_ty = if memory64 {
        ctx.i64_type()
    } else {
        ctx.i32_type()
    };
    let grow = module.add_function(
        "weblox_memory_grow",
        addr_ty.fn_type(&[addr_ty.into()], false),
        Some(Linkage::External),
    );
    let i32_ty = ctx.i32_type();
    let i64_ty = ctx.i64_type();
    let notify = module.add_function(
        "weblox_mem_atomic_notify",
        i32_ty.fn_type(&[i64_ty.into(), i32_ty.into()], false),
        Some(Linkage::External),
    );
    let wait32 = module.add_function(
        "weblox_mem_atomic_wait32",
        i32_ty.fn_type(&[i64_ty.into(), i32_ty.into(), i64_ty.into()], false),
        Some(Linkage::External),
    );
    let wait64 = module.add_function(
        "weblox_mem_atomic_wait64",
        i32_ty.fn_type(&[i64_ty.into(), i64_ty.into(), i64_ty.into()], false),
        Some(Linkage::External),
    );
    (Some(grow), Some(notify), Some(wait32), Some(wait64))
}

/// Widest tag signature width in the module (exnref slot count).
fn eh_exn_slots(plan: &Plan) -> u32 {
    plan.tags
        .iter()
        .filter_map(|t| plan.sig_of_type(*t).ok())
        .map(|s| s.params.len() as u32)
        .max()
        .unwrap_or(0)
        .max(1)
}

/// Allocator symbol names for EH exnref/snapshot allocation,
/// keyed by *target* triple: on Linux/glibc we call
/// `__libc_malloc`/`__libc_free` (wasm modules commonly
/// *export* `malloc`/`free` — the pinned module does — and
/// binding EH code to the wasm-exported malloc would be a
/// silent mislink). Other targets use the plain CRT names
/// (a module exporting malloc there can still collide —
/// revisit at host integration).
fn eh_alloc_names(triple: &str) -> (&'static str, &'static str) {
    if triple.contains("linux") {
        ("__libc_malloc", "__libc_free")
    } else {
        ("malloc", "free")
    }
}

/// Host triple string for the single-module/test paths (which
/// have no explicit emit triple).
fn host_triple() -> String {
    TargetMachine::get_default_triple()
        .as_str()
        .to_str()
        .unwrap_or_default()
        .to_string()
}

/// Per-function LLVM verify runs in debug/test builds and when
/// WASM2LLVM_VERIFY is set; release emission skips it (the
/// module-level verify in the single-module path and per-chunk
/// module verifies remain the safety net). Verifying 156k
/// functions is a measurable slice of emit time for zero
/// information beyond the module verify.
fn verify_each_enabled() -> bool {
    cfg!(debug_assertions) || std::env::var_os("WASM2LLVM_VERIFY").is_some()
}

/// Everything the skeleton module defines and body translation
/// needs: the module itself (declarations, globals, descriptors,
/// tables, data/elem storage, EH state, export wrappers,
/// weblox_init) plus the function/global handles and the
/// memory/table/EH contexts derived from them. In chunked
/// emission this is the only module built on the main thread;
/// chunk modules declare the same names extern (see
/// `build_chunk_module`).
struct Skeleton<'ctx> {
    module: Module<'ctx>,
    funcs: Vec<FunctionValue<'ctx>>,
    descs: Vec<PointerValue<'ctx>>,
    globals: Vec<GlobalValue<'ctx>>,
    mem_ctx: body::MemoryCtx<'ctx>,
    table_ctx: body::TableCtx<'ctx>,
    eh_ctx: Option<body::EhCtx<'ctx>>,
}

fn build_skeleton<'ctx>(
    ctx: &'ctx Context,
    plan: &Plan,
    with_libc: bool,
    triple: &str,
) -> Result<Skeleton<'ctx>> {
    let module = ctx.create_module("weblox");
    let ptr_ty = ctx.ptr_type(addr0());
    let builder = ctx.create_builder();
    let mut reserved: HashSet<String> = HashSet::new();
    reserved.insert("weblox_init".to_string());
    reserved.insert("memcpy".to_string());

    // Memory base variable: defined here (null-initialized), owned
    // by the engine object; the host declares it `extern`, assigns
    // its mapping, then calls weblox_init. It must be a definition,
    // not a declaration, or LLVM refuses aliases to it ("Alias must
    // point to a definition", verifier) — measured in the fixture
    // tests.
    let mem_base: Option<GlobalValue<'ctx>> = if plan.memory.is_some() {
        reserved.insert("weblox_memory_base".to_string());
        let g = module.add_global(ptr_ty, None, "weblox_memory_base");
        g.set_initializer(&ptr_ty.const_null());
        Some(g)
    } else {
        None
    };

    // Memory length in bytes (engine-defined, host-assigned like
    // the base) and the host grow function. Bounds checks load
    // the len variable; `memory.grow` forwards to the host.
    let mem_len: Option<GlobalValue<'ctx>> = if plan.memory.is_some() {
        reserved.insert("weblox_memory_len".to_string());
        let g = module.add_global(ctx.i64_type(), None, "weblox_memory_len");
        g.set_initializer(&ctx.i64_type().const_zero());
        Some(g)
    } else {
        None
    };
    let (mem_grow, mem_atomic_notify, mem_atomic_wait32, mem_atomic_wait64) =
        declare_host_mem_fns(ctx, &module, plan);
    if plan.memory.is_some() {
        for name in [
            "weblox_memory_grow",
            "weblox_mem_atomic_notify",
            "weblox_mem_atomic_wait32",
            "weblox_mem_atomic_wait64",
        ] {
            reserved.insert(name.to_string());
        }
    }

    // Functions: imports external, defined internal trapping stubs.
    let mut funcs: Vec<FunctionValue<'ctx>> = Vec::with_capacity(plan.func_type_indices.len());
    for imp in &plan.imports {
        if let PlanImportKind::Func {
            func_index,
            type_idx,
        } = imp.kind
        {
            let symbol = imp.host_symbol();
            reserved.insert(symbol.clone());
            let f = module.add_function(
                &symbol,
                wasm_func_type(ctx, plan.sig_of_type(type_idx)?),
                Some(Linkage::External),
            );
            assert_eq!(funcs.len(), func_index as usize);
            funcs.push(f);
        }
    }
    for idx in plan.defined_func_start..plan.func_type_indices.len() as u32 {
        let name = format!("weblox_f{idx}");
        reserved.insert(name.clone());
        let f = module.add_function(
            &name,
            wasm_func_type(ctx, plan.sig_of_func(idx)?),
            Some(Linkage::External),
        );
        funcs.push(f);
    }

    // Per-function descriptors (milestone 4): a funcref is a
    // pointer to `{ fn_ptr, canonical_type_id }`. Descriptors
    // reference the import/defined symbols directly, so they
    // also keep every table-resident import relocatable.
    let type_ids = Rc::new(canonical_type_ids(&plan.types));
    let desc_ty = ctx.struct_type(&[ptr_ty.into(), ctx.i32_type().into()], false);
    let mut descs: Vec<PointerValue<'ctx>> = Vec::with_capacity(funcs.len());
    for (idx, f) in funcs.iter().enumerate() {
        let name = format!("weblox_desc{idx}");
        reserved.insert(name.clone());
        let cid = type_ids[plan.func_type_indices[idx] as usize];
        let gv = module.add_global(desc_ty, None, &name);
        gv.set_linkage(Linkage::External);
        gv.set_constant(true);
        gv.set_alignment(8);
        gv.set_initializer(
            &desc_ty.const_named_struct(&[
                f.as_global_value().as_pointer_value().as_basic_value_enum(),
                ctx.i32_type()
                    .const_int(cid as u64, false)
                    .as_basic_value_enum(),
            ]),
        );
        descs.push(gv.as_pointer_value());
    }

    // Defined globals with static initializers.
    let mut globals: Vec<GlobalValue<'ctx>> = Vec::with_capacity(plan.globals.len());
    for (i, g) in plan.globals.iter().enumerate() {
        let name = format!("weblox_g{i}");
        reserved.insert(name.clone());
        let gv = module.add_global(llvm_type(ctx, &g.ty), None, &name);
        gv.set_linkage(Linkage::External);
        if !g.mutable {
            gv.set_constant(true);
        }
        gv.set_initializer(&const_value(ctx, &g.init, &descs)?);
        globals.push(gv);
    }

    // Tables: mutable descriptor-pointer arrays whose static
    // initializer is composed from the table init expression and
    // every active elem segment, in order. The backing array is
    // sized to the declared maximum when bounded (so
    // `table.grow` has somewhere to write), else to the initial
    // size; the current length lives in `weblox_table<i>_len`.
    let mut tables: Vec<GlobalValue<'ctx>> = Vec::with_capacity(plan.tables.len());
    let mut table_states: Vec<body::TableState<'ctx>> = Vec::with_capacity(plan.tables.len());
    for (i, t) in plan.tables.iter().enumerate() {
        let name = format!("weblox_table{i}");
        reserved.insert(name.clone());
        let capacity = t.maximum.unwrap_or(t.initial);
        if capacity < t.initial {
            return Err(format!(
                "table {i} maximum {capacity} below initial {} (invalid module?)",
                t.initial
            )
            .into());
        }
        let n = u32::try_from(capacity)
            .map_err(|_| format!("table {i} capacity {capacity} exceeds u32"))?;
        if capacity > 16_000_000 {
            return Err(format!(
                "table {i} capacity {capacity} too large for the static backing \
                 array (cap 16M)"
            )
            .into());
        }
        let fill = match &t.init {
            None => ctx.ptr_type(addr0()).const_null(),
            Some(v) => const_pointer(ctx, v, &descs)?,
        };
        let mut entries = vec![fill; capacity as usize];
        for seg in &plan.elems {
            let ElemSegKind::Active { table, offset } = &seg.kind else {
                continue;
            };
            if *table as usize != i {
                continue;
            }
            let base = offset.as_offset()? as usize;
            for (j, item) in seg.items.iter().enumerate() {
                let pos = base + j;
                if pos >= t.initial as usize {
                    return Err(format!(
                        "elem segment writes table {i} slot {pos} beyond initial {} (invalid module?)",
                        t.initial
                    )
                    .into());
                }
                entries[pos] = match item {
                    ElemItem::Func(f) => descs
                        .get(*f as usize)
                        .copied()
                        .ok_or_else(|| format!("func index {f} out of range"))?,
                    ElemItem::Const(v) => const_pointer(ctx, v, &descs)?,
                };
            }
        }
        let gv = module.add_global(ptr_ty.array_type(n), None, &name);
        gv.set_linkage(Linkage::External);
        gv.set_alignment(8);
        gv.set_initializer(&ptr_ty.const_array(&entries));
        tables.push(gv);
        let len_name = format!("weblox_table{i}_len");
        reserved.insert(len_name.clone());
        let len_gv = module.add_global(ctx.i64_type(), None, &len_name);
        len_gv.set_linkage(Linkage::External);
        len_gv.set_alignment(8);
        len_gv.set_initializer(&ctx.i64_type().const_int(t.initial, false));
        table_states.push(body::TableState {
            ptr: gv,
            len: len_gv,
            capacity,
        });
    }

    // Tags: external type-index cells (the export alias target;
    // exception identity itself is the tag *index*, carried in
    // the exnref object — see the EH contract in the module docs).
    let mut tags: Vec<GlobalValue<'ctx>> = Vec::with_capacity(plan.tags.len());
    for (i, type_idx) in plan.tags.iter().enumerate() {
        let name = format!("weblox_tag{i}");
        reserved.insert(name.clone());
        let gv = module.add_global(ctx.i32_type(), None, &name);
        gv.set_initializer(&ctx.i32_type().const_int(*type_idx as u64, false));
        tags.push(gv);
    }

    // Exception-handling state (milestone 8): the handler stack
    // head and the in-flight exnref, as engine-internal globals,
    // plus libc setjmp/longjmp/malloc/free declarations (the
    // whole EH mechanism lives in libc — no personality routine,
    // no C++ runtime). The exnref object layout is
    // `{ tag: i32, nargs: i32, slots: [16 x i8] * exn_slots }`
    // with exn_slots = the widest tag signature in the module
    // (each wasm value fits a 16-byte slot). Only created when
    // the module declares tags; a tagless module's try_table
    // catches stay unsupported (counted stubs).
    let eh_ctx: Option<body::EhCtx<'ctx>> = if plan.tags.is_empty() {
        None
    } else {
        reserved.insert("weblox_eh_head".to_string());
        reserved.insert("weblox_eh_current".to_string());
        let head = module.add_global(ptr_ty, None, "weblox_eh_head");
        head.set_linkage(Linkage::External);
        head.set_initializer(&ptr_ty.const_null());
        let current = module.add_global(ptr_ty, None, "weblox_eh_current");
        current.set_linkage(Linkage::External);
        current.set_initializer(&ptr_ty.const_null());
        let i32_ty = ctx.i32_type();
        let i64_ty = ctx.i64_type();
        let (alloc_name, free_name) = eh_alloc_names(triple);
        // The skeleton module itself emits no EH code in chunked
        // mode (bodies live in chunk modules, which declare the
        // real libc functions) — there, never-called internal
        // stubs keep the skeleton free of libc name collisions
        // with wasm exports (the pinned module exports
        // `malloc`/`free`). Single-module builds declare the
        // real functions (and reserve their names).
        let (setjmp, longjmp, malloc, free) = if with_libc {
            let mut declare = |name: &str, ty: inkwell::types::FunctionType<'ctx>| {
                reserved.insert(name.to_string());
                match module.get_function(name) {
                    Some(f) => f,
                    None => module.add_function(name, ty, Some(Linkage::External)),
                }
            };
            (
                declare("setjmp", i32_ty.fn_type(&[ptr_ty.into()], false)),
                declare(
                    "longjmp",
                    ctx.void_type()
                        .fn_type(&[ptr_ty.into(), i32_ty.into()], false),
                ),
                declare(alloc_name, ptr_ty.fn_type(&[i64_ty.into()], false)),
                declare(free_name, ctx.void_type().fn_type(&[ptr_ty.into()], false)),
            )
        } else {
            let stub = |name: &str, ty: inkwell::types::FunctionType<'ctx>| {
                let f = module.add_function(name, ty, Some(Linkage::External));
                builder.position_at_end(ctx.append_basic_block(f, "entry"));
                let _ = builder.build_unreachable();
                f
            };
            (
                stub("weblox_eh_setjmp", i32_ty.fn_type(&[ptr_ty.into()], false)),
                stub(
                    "weblox_eh_longjmp",
                    ctx.void_type()
                        .fn_type(&[ptr_ty.into(), i32_ty.into()], false),
                ),
                stub("weblox_eh_malloc", ptr_ty.fn_type(&[i64_ty.into()], false)),
                stub(
                    "weblox_eh_free",
                    ctx.void_type().fn_type(&[ptr_ty.into()], false),
                ),
            )
        };
        let exn_slots = eh_exn_slots(plan);
        // Handler node: { prev, jmpbuf[256], snap } — one alloca
        // per try_table site (field indices 0/1/2 in body.rs).
        let node_ty = ctx.struct_type(
            &[
                ptr_ty.into(),
                ctx.i8_type().array_type(256).into(),
                ptr_ty.into(),
            ],
            false,
        );
        Some(body::EhCtx {
            head,
            current,
            setjmp,
            longjmp,
            malloc,
            free,
            node_ty,
            exn_slots,
        })
    };

    // Data segment blobs (passive ones are referenced from
    // milestone 3's segment table; active ones from weblox_init).
    let mut blobs: Vec<Option<GlobalValue<'ctx>>> = Vec::with_capacity(plan.data.len());
    for (i, seg) in plan.data.iter().enumerate() {
        if seg.bytes.is_empty() {
            blobs.push(None);
            continue;
        }
        let name = format!("weblox_data{i}");
        reserved.insert(name.clone());
        let len =
            u32::try_from(seg.bytes.len()).map_err(|_| format!("data segment {i} exceeds u32"))?;
        let gv = module.add_global(ctx.i8_type().array_type(len), None, &name);
        gv.set_linkage(Linkage::External);
        gv.set_constant(true);
        gv.set_alignment(1);
        gv.set_initializer(&ctx.const_string(&seg.bytes, false));
        blobs.push(Some(gv));
    }

    // Segment-length table for memory.init/data.drop: passive
    // segments start at their byte length, active segments at 0
    // (already dropped once weblox_init copies them). One pointer
    // per segment, with a dummy byte backing empty segments so
    // zero-length copies use a valid pointer.
    let mut data_ptrs: Vec<PointerValue<'ctx>> = Vec::with_capacity(plan.data.len());
    let mut data_len_global: Option<GlobalValue<'ctx>> = None;
    if !plan.data.is_empty() {
        let mut dummy: Option<PointerValue<'ctx>> = None;
        for blob in &blobs {
            match blob {
                Some(gv) => data_ptrs.push(gv.as_pointer_value()),
                None => {
                    let d = *dummy.get_or_insert_with(|| {
                        reserved.insert("weblox_data_empty".to_string());
                        let gv = module.add_global(ctx.i8_type(), None, "weblox_data_empty");
                        gv.set_linkage(Linkage::External);
                        gv.set_constant(true);
                        gv.set_initializer(&ctx.i8_type().const_zero());
                        gv.as_pointer_value()
                    });
                    data_ptrs.push(d);
                }
            }
        }
        reserved.insert("weblox_data_len".to_string());
        let n = plan.data.len() as u32;
        let lens: Vec<_> = plan
            .data
            .iter()
            .map(|seg| {
                let len = match &seg.kind {
                    DataSegKind::Active { .. } => 0u64,
                    DataSegKind::Passive => seg.bytes.len() as u64,
                };
                ctx.i64_type().const_int(len, false)
            })
            .collect();
        let gv = module.add_global(ctx.i64_type().array_type(n), None, "weblox_data_len");
        gv.set_linkage(Linkage::External);
        gv.set_alignment(8);
        gv.set_initializer(&ctx.i64_type().const_array(&lens));
        data_len_global = Some(gv);
    }
    // Elem-segment storage for `table.init`/`elem.drop`: passive
    // segments get a descriptor array + live length; active and
    // declared segments start dropped (length 0, measured against
    // a spec runtime: `table.init` from either traps for len > 0).
    let mut elem_ptrs: Vec<PointerValue<'ctx>> = Vec::with_capacity(plan.elems.len());
    let mut elem_len_global: Option<GlobalValue<'ctx>> = None;
    if !plan.elems.is_empty() {
        let mut dummy: Option<PointerValue<'ctx>> = None;
        for (i, seg) in plan.elems.iter().enumerate() {
            let passive_entries: Option<Vec<PointerValue<'ctx>>> =
                if matches!(seg.kind, ElemSegKind::Passive) && !seg.items.is_empty() {
                    let mut entries = Vec::with_capacity(seg.items.len());
                    for item in &seg.items {
                        entries.push(match item {
                            ElemItem::Func(f) => descs
                                .get(*f as usize)
                                .copied()
                                .ok_or_else(|| format!("func index {f} out of range"))?,
                            ElemItem::Const(v) => const_pointer(ctx, v, &descs)?,
                        });
                    }
                    Some(entries)
                } else {
                    None
                };
            match passive_entries {
                Some(entries) => {
                    let name = format!("weblox_elem{i}");
                    reserved.insert(name.clone());
                    let n = entries.len() as u32;
                    let gv = module.add_global(ptr_ty.array_type(n), None, &name);
                    gv.set_linkage(Linkage::External);
                    gv.set_alignment(8);
                    gv.set_initializer(&ptr_ty.const_array(&entries));
                    elem_ptrs.push(gv.as_pointer_value());
                }
                None => {
                    let d = *dummy.get_or_insert_with(|| {
                        reserved.insert("weblox_elem_empty".to_string());
                        let gv = module.add_global(ptr_ty.array_type(1), None, "weblox_elem_empty");
                        gv.set_linkage(Linkage::External);
                        gv.set_constant(true);
                        gv.set_initializer(&ptr_ty.const_array(&[ptr_ty.const_null()]));
                        gv.as_pointer_value()
                    });
                    elem_ptrs.push(d);
                }
            }
        }
        reserved.insert("weblox_elem_len".to_string());
        let n = plan.elems.len() as u32;
        let lens: Vec<_> = plan
            .elems
            .iter()
            .map(|seg| {
                let len = match &seg.kind {
                    ElemSegKind::Passive => seg.items.len() as u64,
                    _ => 0u64,
                };
                ctx.i64_type().const_int(len, false)
            })
            .collect();
        let gv = module.add_global(ctx.i64_type().array_type(n), None, "weblox_elem_len");
        gv.set_linkage(Linkage::External);
        gv.set_alignment(8);
        gv.set_initializer(&ctx.i64_type().const_array(&lens));
        elem_len_global = Some(gv);
    }
    let table_ctx = body::TableCtx {
        tables: table_states,
        elem_ptrs,
        elem_len: elem_len_global,
        type_ids: type_ids.clone(),
        desc_ty,
    };
    let mem_ctx = body::MemoryCtx {
        base: mem_base,
        len: mem_len,
        grow: mem_grow,
        data_len: data_len_global,
        data_ptrs: data_ptrs.clone(),
        atomic_notify: mem_atomic_notify,
        atomic_wait32: mem_atomic_wait32,
        atomic_wait64: mem_atomic_wait64,
        elide_bounds: elide_bounds_for(plan),
    };

    // Exports: wrappers for functions, aliases for everything else.
    for export in &plan.exports {
        if !reserved.insert(export.name.clone()) {
            return Err(format!(
                "export name {:?} collides with a generated or earlier export symbol",
                export.name
            )
            .into());
        }
        match export.kind {
            ExternalKind::Func | ExternalKind::FuncExact => {
                let sig = plan.sig_of_func(export.index)?;
                let f = module.add_function(
                    &export.name,
                    wasm_func_type(ctx, sig),
                    Some(Linkage::External),
                );
                let entry = ctx.append_basic_block(f, "entry");
                builder.position_at_end(entry);
                let target = funcs
                    .get(export.index as usize)
                    .copied()
                    .ok_or_else(|| format!("exported func {} out of range", export.index))?;
                let args: Vec<inkwell::values::BasicMetadataValueEnum<'ctx>> =
                    f.get_params().iter().map(|p| (*p).into()).collect();
                let call = map_builder(builder.build_call(target, &args, ""))?;
                match call.try_as_basic_value() {
                    ValueKind::Basic(v) => {
                        map_builder(builder.build_return(Some(&v)))?;
                    }
                    ValueKind::Instruction(_) => {
                        map_builder(builder.build_return(None))?;
                    }
                }
            }
            ExternalKind::Memory => {
                if export.index != 0 {
                    return Err(format!(
                        "exported memory index {} but milestone 1 supports one memory",
                        export.index
                    )
                    .into());
                }
                let base = mem_base
                    .as_ref()
                    .ok_or("module exports a memory but declares none")?;
                add_alias(&module, ptr_ty.into(), base, &export.name)?;
            }
            ExternalKind::Global => {
                let (gv, ty) = globals
                    .get(export.index as usize)
                    .zip(plan.globals.get(export.index as usize))
                    .ok_or_else(|| format!("exported global {} out of range", export.index))?;
                add_alias(&module, llvm_type(ctx, &ty.ty), gv, &export.name)?;
            }
            ExternalKind::Table => {
                let _t = plan
                    .tables
                    .get(export.index as usize)
                    .ok_or_else(|| format!("exported table {} out of range", export.index))?;
                let gv = &tables[export.index as usize];
                let capacity = table_ctx.tables[export.index as usize].capacity;
                add_alias(
                    &module,
                    ptr_ty.array_type(capacity as u32).into(),
                    gv,
                    &export.name,
                )?;
            }
            ExternalKind::Tag => {
                let gv = tags
                    .get(export.index as usize)
                    .ok_or_else(|| format!("exported tag {} out of range", export.index))?;
                add_alias(&module, ctx.i32_type().into(), gv, &export.name)?;
            }
        }
    }

    // weblox_init: active data copies, then the start function.
    let init_ty = ctx.void_type().fn_type(&[], false);
    let init = module.add_function("weblox_init", init_ty, Some(Linkage::External));
    let entry = ctx.append_basic_block(init, "entry");
    builder.position_at_end(entry);

    let active: Vec<(u64, usize, Option<&GlobalValue<'ctx>>)> = plan
        .data
        .iter()
        .enumerate()
        .filter_map(|(i, seg)| match &seg.kind {
            DataSegKind::Active { offset, .. } => {
                let off = offset.as_offset().ok()?;
                Some((off, seg.bytes.len(), blobs[i].as_ref()))
            }
            DataSegKind::Passive => None,
        })
        .collect();
    if active.iter().any(|(_, len, _)| *len > 0) {
        let base = mem_base.ok_or("active data segment but no memory declared")?;
        let loaded = map_builder(builder.build_load(ptr_ty, base.as_pointer_value(), "mem.base"))?;
        let base_ptr = loaded.into_pointer_value();
        let memcpy_ty = ptr_ty.fn_type(
            &[ptr_ty.into(), ptr_ty.into(), ctx.i64_type().into()],
            false,
        );
        let memcpy = module.add_function("memcpy", memcpy_ty, Some(Linkage::External));
        for (off, len, blob) in &active {
            if *len == 0 {
                continue;
            }
            let blob = blob.expect("non-empty segment has a blob");
            let dst = unsafe {
                builder.build_in_bounds_gep(
                    ctx.i8_type(),
                    base_ptr,
                    &[ctx.i64_type().const_int(*off, false)],
                    "dst",
                )
            }
            .map_err(|e| e.to_string())?;
            map_builder(builder.build_call(
                memcpy,
                &[
                    dst.into(),
                    blob.as_pointer_value().into(),
                    ctx.i64_type().const_int(*len as u64, false).into(),
                ],
                "",
            ))?;
        }
    }
    if let Some(start) = plan.start {
        let f = funcs
            .get(start as usize)
            .copied()
            .ok_or_else(|| format!("start func {start} out of range"))?;
        map_builder(builder.build_call(f, &[], ""))?;
    }
    map_builder(builder.build_return(None))?;

    Ok(Skeleton {
        module,
        funcs,
        descs,
        globals,
        mem_ctx,
        table_ctx,
        eh_ctx,
    })
}

fn build_module_inner<'ctx>(
    ctx: &'ctx Context,
    plan: &Plan,
    bodies: Option<&[FunctionBody<'_>]>,
    triple: &str,
) -> Result<(Module<'ctx>, BuildStats)> {
    let skel = build_skeleton(ctx, plan, true, triple)?;
    let builder = ctx.create_builder();
    // Defined function bodies (milestones 2–4): translate supported
    // bodies for real; unsupported ones keep a trapping stub and
    // are counted. `bodies = None` is the milestone-1 skeleton
    // path (all stubs).
    let mut stats = BuildStats::default();
    // Opt-in progress diagnostics (WASM2LLVM_PROGRESS=1): stage
    // timings + peak RSS, used to localize pinned-module emit
    // cost/memory in CI (the module builds silently otherwise).
    let progress = std::env::var_os("WASM2LLVM_PROGRESS").is_some();
    let verify_each = verify_each_enabled();
    let bodies_t0 = std::time::Instant::now();
    {
        let mut verify_logged = 0u32;
        let mut unsupported: BTreeMap<String, u32> = BTreeMap::new();
        let defined = plan.defined_func_start..plan.func_type_indices.len() as u32;
        for idx in defined {
            if progress
                && (idx - plan.defined_func_start).is_multiple_of(8192)
                && idx > plan.defined_func_start
            {
                eprintln!(
                    "wasm2llvm: bodies {} translated={} stubbed={} elapsed={:.1}s {}",
                    idx - plan.defined_func_start,
                    stats.translated,
                    stats.stubbed,
                    bodies_t0.elapsed().as_secs_f64(),
                    peak_rss_note()
                );
            }
            let f = skel.funcs[idx as usize];
            let sig = plan.sig_of_func(idx)?.clone();
            let body = bodies.and_then(|bs| bs.get((idx - plan.defined_func_start) as usize));
            match body {
                None => {
                    make_stub(ctx, &builder, f);
                    stats.stubbed += 1;
                }
                Some(body) => {
                    let prescan = body::prescan_body(body, plan);
                    match prescan.unsupported {
                        Some(op) => {
                            *unsupported.entry(op).or_insert(0) += 1;
                            make_stub(ctx, &builder, f);
                            stats.stubbed += 1;
                        }
                        None => match body::translate_function(
                            ctx,
                            &skel.module,
                            f,
                            &sig,
                            body,
                            plan,
                            &skel.funcs,
                            &skel.descs,
                            &skel.globals,
                            &skel.mem_ctx,
                            &skel.table_ctx,
                            skel.eh_ctx.as_ref(),
                            prescan.try_sites,
                        ) {
                            // Per-function verify: a dominance/phi bug in
                            // one body must not fail the whole module —
                            // stub it and count it (first few failures
                            // print LLVM's message for diagnosis).
                            Ok(()) if !verify_each || f.verify(false) => stats.translated += 1,
                            Ok(()) => {
                                if verify_logged < 3 {
                                    verify_logged += 1;
                                    eprintln!("wasm2llvm: func {idx} failed LLVM verify:");
                                    let _ = f.verify(true);
                                }
                                *unsupported
                                    .entry("translate-error".to_string())
                                    .or_insert(0) += 1;
                                make_stub(ctx, &builder, f);
                                stats.stubbed += 1;
                            }
                            Err(e) => {
                                eprintln!("wasm2llvm: func {idx} translate fallback: {e}");
                                *unsupported
                                    .entry("translate-error".to_string())
                                    .or_insert(0) += 1;
                                make_stub(ctx, &builder, f);
                                stats.stubbed += 1;
                            }
                        },
                    }
                }
            }
        }
        let mut v: Vec<(String, u32)> = unsupported.into_iter().collect();
        v.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        stats.unsupported = v;
    }
    if progress {
        eprintln!(
            "wasm2llvm: bodies done translated={} stubbed={} elapsed={:.1}s {}",
            stats.translated,
            stats.stubbed,
            bodies_t0.elapsed().as_secs_f64(),
            peak_rss_note()
        );
    }

    let verify_t0 = std::time::Instant::now();
    skel.module.verify().map_err(|e| -> Box<dyn Error> {
        format!("LLVM module failed verification: {e}").into()
    })?;
    if progress {
        eprintln!(
            "wasm2llvm: module verify ok in {:.1}s {}",
            verify_t0.elapsed().as_secs_f64(),
            peak_rss_note()
        );
    }
    Ok((skel.module, stats))
}

/// `VmHWM` (peak RSS, KiB) from /proc/self/status for progress
/// diagnostics; empty off-Linux or when unreadable.
fn peak_rss_note() -> String {
    match std::fs::read_to_string("/proc/self/status") {
        Ok(s) => s
            .lines()
            .find(|l| l.starts_with("VmHWM:"))
            .map(|l| format!("peakRSS={}", l.trim()))
            .unwrap_or_default(),
        Err(_) => String::new(),
    }
}

/// One body\'s chunk-build scan: the shared prescan result plus
/// the function indices this body calls / takes by `ref.func`
/// (chunk modules declare exactly those, plus their own range).
struct BodyScan {
    prescan: body::Prescan,
    calls: Vec<u32>,
    ref_funcs: Vec<u32>,
}

fn scan_body(body: &FunctionBody, plan: &Plan) -> Result<BodyScan> {
    let prescan = body::prescan_body(body, plan);
    let mut calls = Vec::new();
    let mut ref_funcs = Vec::new();
    let mut ops = body.get_operators_reader().map_err(|e| e.to_string())?;
    while !ops.eof() {
        match ops.read().map_err(|e| e.to_string())? {
            Operator::Call { function_index } | Operator::ReturnCall { function_index } => {
                calls.push(function_index)
            }
            Operator::RefFunc { function_index } => ref_funcs.push(function_index),
            _ => {}
        }
    }
    Ok(BodyScan {
        prescan,
        calls,
        ref_funcs,
    })
}

/// Build one chunk module: external declarations for everything
/// in the skeleton state this range\'s bodies reference (called
/// functions, `ref.func` descriptors, globals, tables, memory
/// variables, data/elem storage, EH globals — all by the same
/// names/types the skeleton defines), plus real definitions for
/// the function range. The linker (`ld -r`) merges chunk
/// objects with the skeleton object. Per-chunk modules are the
/// emit-scalability shape: peak RSS is one chunk, and chunks
/// build in parallel (each thread owns its LLVM context).
fn build_chunk_module<'ctx>(
    ctx: &'ctx Context,
    plan: &Plan,
    bodies: &[FunctionBody<'_>],
    range: Range<u32>,
    triple: &str,
) -> Result<(Module<'ctx>, BuildStats)> {
    let module = ctx.create_module("weblox");
    let ptr_ty = ctx.ptr_type(addr0());
    let builder = ctx.create_builder();
    let total_funcs = plan.func_type_indices.len();
    let progress = std::env::var_os("WASM2LLVM_PROGRESS").is_some();
    let verify_each = verify_each_enabled();

    // Scan the range: prescan results + referenced functions.
    let mut scans: Vec<BodyScan> = Vec::with_capacity(range.len());
    let mut call_refs: HashSet<u32> = HashSet::new();
    let mut ref_func_refs: HashSet<u32> = HashSet::new();
    for idx in range.clone() {
        let body = &bodies[(idx - plan.defined_func_start) as usize];
        let scan = scan_body(body, plan)?;
        for c in &scan.calls {
            call_refs.insert(*c);
        }
        for r in &scan.ref_funcs {
            ref_func_refs.insert(*r);
        }
        scans.push(scan);
    }

    // Function declarations/definitions. Unreferenced slots in
    // the full-length vec hold a dummy declaration; translation
    // only indexes slots the scan proved are called.
    let dummy = module.add_function(
        "weblox_chunk_dummy",
        ctx.void_type().fn_type(&[], false),
        Some(Linkage::External),
    );
    let mut funcs: Vec<FunctionValue<'ctx>> = vec![dummy; total_funcs];
    let mut import_symbols: HashMap<u32, String> = HashMap::new();
    for imp in plan.imported_funcs() {
        if let PlanImportKind::Func { func_index, .. } = imp.kind {
            import_symbols.insert(func_index, imp.host_symbol());
        }
    }
    // Declare each function at most once per chunk module: a
    // second add_function with the same name gets auto-renamed
    // (weblox_fX.1) by LLVM, orphaning the real definition
    // under the wrong name at link time (measured: 52,791
    // undefined weblox_f* in the pinned gate when a function
    // was both call-referenced and in-range).
    let mut declared: HashSet<u32> = HashSet::new();
    let mut declare_func = |idx: u32, defined: bool| -> Result<()> {
        let _ = defined;
        if !declared.insert(idx) {
            return Ok(());
        }
        let name = match import_symbols.get(&idx) {
            Some(sym) => sym.clone(),
            None => format!("weblox_f{idx}"),
        };
        let f = module.add_function(
            &name,
            wasm_func_type(ctx, plan.sig_of_func(idx)?),
            Some(Linkage::External),
        );
        funcs[idx as usize] = f;
        Ok(())
    };
    for &idx in &call_refs {
        declare_func(idx, false)?;
    }
    for idx in range.clone() {
        declare_func(idx, true)?;
    }

    // Descriptors for ref.func-referenced functions.
    let desc_ty = ctx.struct_type(&[ptr_ty.into(), ctx.i32_type().into()], false);
    let dummy_desc = module.add_global(ptr_ty, None, "weblox_chunk_dummy_desc");
    let mut descs: Vec<PointerValue<'ctx>> = vec![dummy_desc.as_pointer_value(); total_funcs];
    for &idx in &ref_func_refs {
        let gv = module.add_global(desc_ty, None, &format!("weblox_desc{idx}"));
        descs[idx as usize] = gv.as_pointer_value();
    }

    // Globals (all — there are only ever a few).
    let mut globals: Vec<GlobalValue<'ctx>> = Vec::with_capacity(plan.globals.len());
    for (i, g) in plan.globals.iter().enumerate() {
        let gv = module.add_global(llvm_type(ctx, &g.ty), None, &format!("weblox_g{i}"));
        globals.push(gv);
    }

    // Tables + length variables (same capacity rule as skeleton).
    let mut table_states: Vec<body::TableState<'ctx>> = Vec::with_capacity(plan.tables.len());
    for (i, t) in plan.tables.iter().enumerate() {
        let capacity = t.maximum.unwrap_or(t.initial);
        let n = u32::try_from(capacity)
            .map_err(|_| format!("table {i} capacity {capacity} exceeds u32"))?;
        let gv = module.add_global(ptr_ty.array_type(n), None, &format!("weblox_table{i}"));
        let len_gv = module.add_global(ctx.i64_type(), None, &format!("weblox_table{i}_len"));
        table_states.push(body::TableState {
            ptr: gv,
            len: len_gv,
            capacity,
        });
    }
    let type_ids = Rc::new(canonical_type_ids(&plan.types));

    // Memory variables (declared; defined by the skeleton).
    let (mem_base, mem_len) = if plan.memory.is_some() {
        (
            Some(module.add_global(ptr_ty, None, "weblox_memory_base")),
            Some(module.add_global(ctx.i64_type(), None, "weblox_memory_len")),
        )
    } else {
        (None, None)
    };
    let (mem_grow, mem_atomic_notify, mem_atomic_wait32, mem_atomic_wait64) =
        declare_host_mem_fns(ctx, &module, plan);

    // Data segment pointers + lengths.
    let mut data_ptrs: Vec<PointerValue<'ctx>> = Vec::with_capacity(plan.data.len());
    let mut data_len_global: Option<GlobalValue<'ctx>> = None;
    if !plan.data.is_empty() {
        let mut dummy: Option<PointerValue<'ctx>> = None;
        for (i, seg) in plan.data.iter().enumerate() {
            if seg.bytes.is_empty() {
                let d = *dummy.get_or_insert_with(|| {
                    let gv = module.add_global(ctx.i8_type(), None, "weblox_chunk_data_empty");
                    gv.set_linkage(Linkage::Internal);
                    gv.set_constant(true);
                    gv.set_initializer(&ctx.i8_type().const_zero());
                    gv.as_pointer_value()
                });
                data_ptrs.push(d);
            } else {
                let len = u32::try_from(seg.bytes.len())
                    .map_err(|_| format!("data segment {i} exceeds u32"))?;
                let gv = module.add_global(
                    ctx.i8_type().array_type(len),
                    None,
                    &format!("weblox_data{i}"),
                );
                data_ptrs.push(gv.as_pointer_value());
            }
        }
        data_len_global = Some(module.add_global(
            ctx.i64_type().array_type(plan.data.len() as u32),
            None,
            "weblox_data_len",
        ));
    }

    // Elem segment pointers + lengths.
    let mut elem_ptrs: Vec<PointerValue<'ctx>> = Vec::with_capacity(plan.elems.len());
    let mut elem_len_global: Option<GlobalValue<'ctx>> = None;
    if !plan.elems.is_empty() {
        let mut dummy: Option<PointerValue<'ctx>> = None;
        for (i, seg) in plan.elems.iter().enumerate() {
            let passive_len = match &seg.kind {
                ElemSegKind::Passive => seg.items.len(),
                _ => 0,
            };
            if passive_len > 0 {
                let gv = module.add_global(
                    ptr_ty.array_type(passive_len as u32),
                    None,
                    &format!("weblox_elem{i}"),
                );
                elem_ptrs.push(gv.as_pointer_value());
            } else {
                let d = *dummy.get_or_insert_with(|| {
                    let gv =
                        module.add_global(ptr_ty.array_type(1), None, "weblox_chunk_elem_empty");
                    gv.set_linkage(Linkage::Internal);
                    gv.set_constant(true);
                    gv.set_initializer(&ptr_ty.const_array(&[ptr_ty.const_null()]));
                    gv.as_pointer_value()
                });
                elem_ptrs.push(d);
            }
        }
        elem_len_global = Some(module.add_global(
            ctx.i64_type().array_type(plan.elems.len() as u32),
            None,
            "weblox_elem_len",
        ));
    }

    let table_ctx = body::TableCtx {
        tables: table_states,
        elem_ptrs,
        elem_len: elem_len_global,
        type_ids,
        desc_ty,
    };
    let mem_ctx = body::MemoryCtx {
        base: mem_base,
        len: mem_len,
        grow: mem_grow,
        data_len: data_len_global,
        data_ptrs,
        atomic_notify: mem_atomic_notify,
        atomic_wait32: mem_atomic_wait32,
        atomic_wait64: mem_atomic_wait64,
        elide_bounds: elide_bounds_for(plan),
    };

    // EH state declarations (defined by the skeleton).
    let eh_ctx: Option<body::EhCtx<'ctx>> = if plan.tags.is_empty() {
        None
    } else {
        let head = module.add_global(ptr_ty, None, "weblox_eh_head");
        let current = module.add_global(ptr_ty, None, "weblox_eh_current");
        let i32_ty = ctx.i32_type();
        let i64_ty = ctx.i64_type();
        let node_ty = ctx.struct_type(
            &[
                ptr_ty.into(),
                ctx.i8_type().array_type(256).into(),
                ptr_ty.into(),
            ],
            false,
        );
        Some(body::EhCtx {
            head,
            current,
            setjmp: module.add_function(
                "setjmp",
                i32_ty.fn_type(&[ptr_ty.into()], false),
                Some(Linkage::External),
            ),
            longjmp: module.add_function(
                "longjmp",
                ctx.void_type()
                    .fn_type(&[ptr_ty.into(), i32_ty.into()], false),
                Some(Linkage::External),
            ),
            malloc: module.add_function(
                eh_alloc_names(triple).0,
                ptr_ty.fn_type(&[i64_ty.into()], false),
                Some(Linkage::External),
            ),
            free: module.add_function(
                eh_alloc_names(triple).1,
                ctx.void_type().fn_type(&[ptr_ty.into()], false),
                Some(Linkage::External),
            ),
            node_ty,
            exn_slots: eh_exn_slots(plan),
        })
    };

    // Translate (or stub) the range\'s bodies.
    let mut stats = BuildStats::default();
    let mut unsupported: BTreeMap<String, u32> = BTreeMap::new();
    let mut verify_logged = 0u32;
    for (pos, idx) in range.clone().enumerate() {
        let f = funcs[idx as usize];
        let sig = plan.sig_of_func(idx)?.clone();
        let body = &bodies[(idx - plan.defined_func_start) as usize];
        let scan = &scans[pos];
        match &scan.prescan.unsupported {
            Some(op) => {
                *unsupported.entry(op.clone()).or_insert(0) += 1;
                make_stub(ctx, &builder, f);
                stats.stubbed += 1;
            }
            None => {
                match body::translate_function(
                    ctx,
                    &module,
                    f,
                    &sig,
                    body,
                    plan,
                    &funcs,
                    &descs,
                    &globals,
                    &mem_ctx,
                    &table_ctx,
                    eh_ctx.as_ref(),
                    scan.prescan.try_sites,
                ) {
                    Ok(()) if !verify_each || f.verify(false) => stats.translated += 1,
                    Ok(()) => {
                        if verify_logged < 3 {
                            verify_logged += 1;
                            eprintln!("wasm2llvm: chunk func {idx} failed LLVM verify:");
                            let _ = f.verify(true);
                        }
                        *unsupported
                            .entry("translate-error".to_string())
                            .or_insert(0) += 1;
                        make_stub(ctx, &builder, f);
                        stats.stubbed += 1;
                    }
                    Err(e) => {
                        eprintln!("wasm2llvm: chunk func {idx} translate fallback: {e}");
                        *unsupported
                            .entry("translate-error".to_string())
                            .or_insert(0) += 1;
                        make_stub(ctx, &builder, f);
                        stats.stubbed += 1;
                    }
                }
            }
        }
    }
    let mut v: Vec<(String, u32)> = unsupported.into_iter().collect();
    v.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    stats.unsupported = v;
    if progress {
        eprintln!(
            "wasm2llvm: chunk [{}, {}) done translated={} stubbed={} {}",
            range.start,
            range.end,
            stats.translated,
            stats.stubbed,
            peak_rss_note()
        );
    }
    module.verify().map_err(|e| -> Box<dyn Error> {
        format!(
            "chunk module [{}, {}) failed verification: {e}",
            range.start, range.end
        )
        .into()
    })?;
    Ok((module, stats))
}

/// Build+write one chunk object (own plan/bodies parse, own
/// LLVM context — safe to run on a worker thread).
fn build_chunk_object(
    bytes: &[u8],
    lo: u32,
    hi: u32,
    triple: &str,
    opt_level: u32,
    path: &Path,
) -> Result<BuildStats> {
    let plan = crate::plan::parse_plan(bytes)?;
    let bodies = collect_bodies(bytes)?;
    let ctx = Context::create();
    let (module, stats) = build_chunk_module(&ctx, &plan, &bodies, lo..hi, triple)?;
    write_object(&module, triple, opt_level, path, opt_level > 0)?;
    Ok(stats)
}

/// Split a defined-function range into contiguous parts.
fn chunk_ranges(start: u32, end: u32, parts: usize) -> Vec<(u32, u32)> {
    if end <= start {
        return Vec::new();
    }
    let total = (end - start) as usize;
    let parts = parts.max(1).min(total);
    let base = total / parts;
    let rem = total % parts;
    let mut out = Vec::with_capacity(parts);
    let mut cur = start;
    for i in 0..parts {
        let size = (base + if i < rem { 1 } else { 0 }) as u32;
        out.push((cur, cur + size));
        cur += size;
    }
    out
}

fn merge_chunk_stats(parts: Vec<BuildStats>) -> BuildStats {
    let mut merged = BuildStats::default();
    let mut unsupported: BTreeMap<String, u32> = BTreeMap::new();
    for s in parts {
        merged.translated += s.translated;
        merged.stubbed += s.stubbed;
        for (op, n) in s.unsupported {
            *unsupported.entry(op).or_insert(0) += n;
        }
    }
    let mut v: Vec<(String, u32)> = unsupported.into_iter().collect();
    v.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    merged.unsupported = v;
    merged
}

/// `ld.lld -r` with GNU `ld -r` fallback (host ELF only).
fn link_relocatable(
    triple: &str,
    obj_path: &Path,
    skel_obj: &Path,
    chunk_objs: &[PathBuf],
) -> Result<()> {
    let mut inputs: Vec<PathBuf> = vec![skel_obj.to_path_buf()];
    inputs.extend(chunk_objs.iter().cloned());
    // Candidate linkers in order (lld-19 apt package registers
    // ld.lld-19 and /usr/lib/llvm-19/bin/ld.lld, not always a
    // plain `ld.lld` on PATH — measured on the CI runner).
    let mut last_err = String::new();
    for prog in ["ld.lld", "ld.lld-19", "/usr/lib/llvm-19/bin/ld.lld", "ld"] {
        let mut cmd = std::process::Command::new(prog);
        cmd.arg("-r").arg("-o").arg(obj_path);
        for i in &inputs {
            cmd.arg(i);
        }
        match cmd.output() {
            Ok(out) if out.status.success() => return Ok(()),
            Ok(out) => {
                last_err = format!(
                    "{prog} relocatable link failed for {triple} ({}): {}",
                    out.status,
                    String::from_utf8_lossy(&out.stderr)
                );
            }
            Err(e) => {
                last_err = format!("cannot run {prog}: {e}");
                continue;
            }
        }
    }
    Err(last_err.into())
}

/// Chunked emission: skeleton object + parallel chunk objects
/// linked with `ld -r`. Peak memory is bounded by the largest
/// chunk (not the whole module), and chunks build in parallel.
/// Returns the merged translation tally.
fn emit_chunked(
    plan: &Plan,
    bytes: &[u8],
    obj_path: &Path,
    triple: &str,
    opt_level: u32,
) -> Result<BuildStats> {
    let progress = std::env::var_os("WASM2LLVM_PROGRESS").is_some();
    let t0 = std::time::Instant::now();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let tmp = std::env::temp_dir().join(format!("wasm2llvm-chunks-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&tmp).map_err(|e| -> Box<dyn Error> {
        format!("cannot create chunk temp dir {}: {e}", tmp.display()).into()
    })?;
    let result = emit_chunked_inner(plan, bytes, &tmp, obj_path, triple, opt_level, progress, t0);
    if std::env::var_os("WASM2LLVM_KEEP_CHUNKS").is_some() {
        eprintln!("wasm2llvm: chunk objects kept in {}", tmp.display());
    } else {
        let _ = std::fs::remove_dir_all(&tmp);
    }
    result
}

#[allow(clippy::too_many_arguments)]
fn emit_chunked_inner(
    plan: &Plan,
    bytes: &[u8],
    tmp: &Path,
    obj_path: &Path,
    triple: &str,
    opt_level: u32,
    progress: bool,
    t0: std::time::Instant,
) -> Result<BuildStats> {
    // Skeleton object.
    let skel_obj = tmp.join("skeleton.o");
    {
        let ctx = Context::create();
        let skel = build_skeleton(&ctx, plan, false, triple)?;
        skel.module.verify().map_err(|e| -> Box<dyn Error> {
            format!("skeleton module failed verification: {e}").into()
        })?;
        write_object(&skel.module, triple, opt_level, &skel_obj, false)?;
    }
    if progress {
        eprintln!(
            "wasm2llvm: skeleton object done in {:.1}s {}",
            t0.elapsed().as_secs_f64(),
            peak_rss_note()
        );
    }
    let defined_start = plan.defined_func_start;
    let defined_end = plan.func_type_indices.len() as u32;
    if defined_end <= defined_start {
        std::fs::copy(&skel_obj, obj_path)
            .map_err(|e| -> Box<dyn Error> { format!("copy skeleton object: {e}").into() })?;
        return Ok(BuildStats::default());
    }
    let threads = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .min(8);
    let parts = (threads * 8)
        .min((defined_end - defined_start) as usize)
        .max(1);
    let ranges = chunk_ranges(defined_start, defined_end, parts);
    let next = std::sync::atomic::AtomicUsize::new(0);
    let (tx, rx) = std::sync::mpsc::channel::<std::result::Result<(usize, BuildStats), String>>();
    let chunk_stats: Vec<BuildStats> = std::thread::scope(|scope| -> Result<Vec<BuildStats>> {
        for _ in 0..threads {
            let tx = tx.clone();
            let next = &next;
            let ranges = &ranges;
            scope.spawn(move || loop {
                let i = next.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                if i >= ranges.len() {
                    break;
                }
                let (lo, hi) = ranges[i];
                let path = tmp.join(format!("chunk{i}.o"));
                let _ = tx.send(
                    build_chunk_object(bytes, lo, hi, triple, opt_level, &path)
                        .map(|s| (i, s))
                        .map_err(|e| e.to_string()),
                );
            });
        }
        drop(tx);
        let mut by_index: Vec<Option<BuildStats>> = Vec::new();
        by_index.resize_with(ranges.len(), || None);
        let mut first_err: Option<String> = None;
        for r in rx {
            match r {
                Ok((i, s)) => by_index[i] = Some(s),
                Err(e) => {
                    if first_err.is_none() {
                        first_err = Some(e);
                    }
                }
            }
        }
        if let Some(e) = first_err {
            return Err(e.into());
        }
        Ok::<Vec<BuildStats>, Box<dyn Error>>(
            by_index
                .into_iter()
                .map(|s| s.unwrap_or_default())
                .collect(),
        )
    })?;

    // Link skeleton + chunks into the final object. ELF targets
    // link with ld.lld -r (any-arch; measured locally for
    // aarch64). Mach-O/COFF have no relocatable linker on the
    // Linux CI runner (ld64.lld -r unimplemented, lld-link has
    // no -r — both measured 2026-12-10): emit the chunk objects
    // into `<obj>.chunks/` instead (the final host link consumes
    // them directly) and copy the skeleton object to obj_path.
    let chunk_objs: Vec<PathBuf> = (0..ranges.len())
        .map(|i| tmp.join(format!("chunk{i}.o")))
        .collect();
    if triple.contains("linux") {
        link_relocatable(triple, obj_path, &skel_obj, &chunk_objs)?;
    } else {
        let dest = PathBuf::from(format!("{}.chunks", obj_path.display()));
        std::fs::create_dir_all(&dest).map_err(|e| -> Box<dyn Error> {
            format!("cannot create {}: {e}", dest.display()).into()
        })?;
        std::fs::copy(&skel_obj, dest.join("skeleton.o"))
            .map_err(|e| -> Box<dyn Error> { format!("copy skeleton object: {e}").into() })?;
        for (i, obj) in chunk_objs.iter().enumerate() {
            std::fs::copy(obj, dest.join(format!("chunk{i}.o")))
                .map_err(|e| -> Box<dyn Error> { format!("copy chunk object: {e}").into() })?;
        }
        std::fs::copy(&skel_obj, obj_path)
            .map_err(|e| -> Box<dyn Error> { format!("copy skeleton object: {e}").into() })?;
        if progress {
            eprintln!(
                "wasm2llvm: non-ELF triple {triple}: chunk objects in {} (no relocatable link)",
                dest.display()
            );
        }
    }
    if progress {
        eprintln!(
            "wasm2llvm: chunked emission done in {:.1}s {}",
            t0.elapsed().as_secs_f64(),
            peak_rss_note()
        );
    }
    Ok(merge_chunk_stats(chunk_stats))
}

/// Write `module` as a relocatable object for `triple` (PIC),
/// setting the module triple/data-layout from the target machine.
/// Run the new-pass-manager default pipeline (mem2reg/SROA/
/// instcombine/GVN/simplifycfg/TRE/…) at `opt_level` over a
/// chunk module. Performed per chunk (parallel, bounded
/// memory) when the emit opt level is > 0; the skeleton
/// module (declarations only) never needs it.
fn run_ir_pipeline(module: &Module, machine: &TargetMachine, opt_level: u32) -> Result<()> {
    // Curated pipelines, deliberately NOT default<O2>/<O3>:
    // measured in CI runs 48606669368 (default<O2>: 30+
    // minutes) and 48615918224 (with GVN/SROA: 32+ minutes
    // and still going when cancelled), loop/GVN-class
    // passes make pinned-module emission take tens of
    // minutes for runtime payoff unmeasured until the turn
    // harness. These keep the cheap high-value passes:
    // mem2reg (locals allocas -> SSA), early-cse, SCCP,
    // simplifycfg, reassociate, DCE/DSE, and tail-call
    // elimination for return_call. (InstCombine is excluded:
    // in a raw function-pipeline string it aborts with
    // "did not reach a fixpoint" on pinned-module chunk
    // functions at any iteration cap — measured twice in
    // CI, runs 48613777749 and 48623139708; builder-
    // configured pipelines like default<O3> configure it
    // differently.) Level 3 maps to default<O3> explicitly
    // for experiments.
    let passes = match opt_level {
        1 => "function(mem2reg,early-cse,simplifycfg,adce,tailcallelim)",
        2 => "function(mem2reg,early-cse,sccp,simplifycfg,reassociate,adce,dse,tailcallelim)",
        3 => "default<O3>",
        _ => return Ok(()),
    };
    let options = PassBuilderOptions::create();
    module.run_passes(passes, machine, options).map_err(|m| {
        let msg = format!("{m}");
        let boxed: Box<dyn Error> = msg.into();
        boxed
    })?;
    module.verify().map_err(|e| -> Box<dyn Error> {
        format!("module failed verification after opt pipeline: {e}").into()
    })
}

pub fn write_object(
    module: &Module,
    triple: &str,
    opt_level: u32,
    path: &Path,
    run_pipeline: bool,
) -> Result<()> {
    Target::initialize_all(&InitializationConfig::default());
    let tt = TargetTriple::create(triple);
    let target = Target::from_triple(&tt)
        .map_err(|e| -> Box<dyn Error> { format!("bad triple {triple:?}: {e}").into() })?;
    let level = match opt_level {
        0 => OptimizationLevel::None,
        1 => OptimizationLevel::Less,
        2 => OptimizationLevel::Default,
        3 => OptimizationLevel::Aggressive,
        other => return Err(format!("opt_level {other} out of range 0..=3").into()),
    };
    let machine = target
        .create_target_machine(&tt, "", "", level, RelocMode::PIC, CodeModel::Default)
        .ok_or_else(|| format!("failed to create target machine for {triple:?}"))?;
    module.set_triple(&tt);
    let layout = machine.get_target_data().get_data_layout();
    module.set_data_layout(&layout);
    if run_pipeline && opt_level > 0 {
        run_ir_pipeline(module, &machine, opt_level)?;
    }
    let progress = std::env::var_os("WASM2LLVM_PROGRESS").is_some();
    let t0 = std::time::Instant::now();
    if progress {
        eprintln!("wasm2llvm: object emission starting {}", peak_rss_note());
    }
    machine
        .write_to_file(module, FileType::Object, path)
        .map_err(|e| -> Box<dyn Error> { format!("object emission failed: {e}").into() })?;
    if progress {
        eprintln!(
            "wasm2llvm: object emission done in {:.1}s {}",
            t0.elapsed().as_secs_f64(),
            peak_rss_note()
        );
    }
    Ok(())
}

/// Full pipeline: parse plan, build skeleton module, emit object
/// (and optionally IR). Returns a human-readable stats block.
pub fn emit_skeleton_file(
    bytes: &[u8],
    obj_path: &Path,
    ir_path: Option<&Path>,
    opts: &EmitOpts,
) -> Result<String> {
    let plan = crate::plan::parse_plan(bytes)?;
    Target::initialize_all(&InitializationConfig::default());
    let triple_ref_owned: String = match &opts.triple {
        Some(t) => t.clone(),
        None => TargetMachine::get_default_triple()
            .as_str()
            .to_str()
            .map_err(|e| -> Box<dyn Error> { format!("host triple is not UTF-8: {e}").into() })?
            .to_string(),
    };
    let triple_ref: &str = &triple_ref_owned;
    // Chunked emission is the production path (bounded RSS,
    // parallel); the single-module path remains for --ir dumps.
    let stats = if ir_path.is_some() {
        let ctx = Context::create();
        let (module, stats) = build_module_with_bodies_triple(&ctx, &plan, bytes, triple_ref)?;
        write_object(
            &module,
            triple_ref,
            opts.opt_level,
            obj_path,
            opts.opt_level > 0,
        )?;
        if let Some(ir) = ir_path {
            module
                .print_to_file(ir)
                .map_err(|e| -> Box<dyn Error> { format!("IR emission failed: {e}").into() })?;
        }
        stats
    } else {
        emit_chunked(&plan, bytes, obj_path, triple_ref, opts.opt_level)?
    };

    let obj_bytes = std::fs::metadata(obj_path).map(|m| m.len()).unwrap_or(0);
    let func_imports = plan.imported_funcs().count();
    let active_data = plan
        .data
        .iter()
        .filter(|d| matches!(d.kind, DataSegKind::Active { .. }))
        .count();
    let mut out = String::new();
    out.push_str("module weblox (chunked emission)\n");
    out.push_str(&format!("triple {triple_ref}\n"));
    out.push_str(&format!("imports_func {func_imports}\n"));
    out.push_str(&format!("defined_funcs_translated {}\n", stats.translated));
    out.push_str(&format!("defined_funcs_stubbed {}\n", stats.stubbed));
    for (op, n) in &stats.unsupported {
        out.push_str(&format!("stubbed_unsupported {op} {n}\n"));
    }
    out.push_str(&format!("exports {}\n", plan.exports.len()));
    out.push_str(&format!("globals {}\n", plan.globals.len()));
    out.push_str(&format!("tables {}\n", plan.tables.len()));
    out.push_str(&format!("tags {}\n", plan.tags.len()));
    out.push_str(&format!(
        "data_segments {} (active {active_data})\n",
        plan.data.len()
    ));
    out.push_str(&format!("elem_segments {}\n", plan.elems.len()));
    out.push_str(&format!(
        "object {} ({} B)\n",
        obj_path.display(),
        obj_bytes
    ));
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TINY: &str = r#"
        (module
          (import "env" "log" (func (param i32)))
          (import "wasi_snapshot_preview1" "fd_write" (func (param i32 i32 i32 i32) (result i32)))
          (memory (export "memory") 1 2)
          (func (export "add") (param i32 i32) (result i32)
            (i32.add (local.get 0) (local.get 1)))
          (global $g (mut i32) (i32.const 3))
          (data (i32.const 0) "hi")
          (data $passive "bye"))
    "#;

    fn ir_of(wat: &str) -> String {
        let bytes = wat::parse_str(wat).expect("assembles");
        let plan = crate::plan::parse_plan(&bytes).expect("plan");
        let ctx = Context::create();
        let (module, _stats) = build_module_with_bodies(&ctx, &plan, &bytes).expect("build");
        module.print_to_string().to_string()
    }

    #[test]
    fn skeleton_ir_has_pure_imports_stubs_globals_and_blobs() {
        let ir = ir_of(TINY);
        assert!(ir.contains("declare void @w2c_env_log(i32)"), "{ir}");
        assert!(
            ir.contains("declare i32 @wasi_snapshot_preview1_fd_write(i32, i32, i32, i32)"),
            "{ir}"
        );
        // defined body translated (milestone 2); export wrapper
        // under the export name forwards to it
        assert!(ir.contains("define i32 @weblox_f2("), "{ir}");
        assert!(ir.contains("add i32"), "{ir}");
        assert!(ir.contains("define i32 @add("), "{ir}");
        assert!(ir.contains("call i32 @weblox_f2("), "{ir}");
        // memory base variable + imported-memory scaffold slots
        assert!(ir.contains("@weblox_memory_base = global ptr null"), "{ir}");
        assert!(ir.contains("@weblox_memory_len = global i64 0"), "{ir}");
        assert!(ir.contains("declare i32 @weblox_memory_grow(i32)"), "{ir}");
        // milestone-6 host atomic contract (always-i64 address)
        assert!(
            ir.contains("declare i32 @weblox_mem_atomic_notify(i64, i32)"),
            "{ir}"
        );
        assert!(
            ir.contains("declare i32 @weblox_mem_atomic_wait32(i64, i32, i64)"),
            "{ir}"
        );
        assert!(
            ir.contains("declare i32 @weblox_mem_atomic_wait64(i64, i64, i64)"),
            "{ir}"
        );
        // data length table: active segment dropped (0), passive "bye" (3)
        assert!(ir.contains("[2 x i64] [i64 0, i64 3]"), "{ir}");
        // (weblox_import_refs scaffold removed: after milestone 8
        // every body translates, so real call sites reference the
        // imports — see emit.rs module docs.)
        assert!(!ir.contains("@weblox_import_refs"), "{ir}");
        // global initializer and data blobs
        assert!(ir.contains("global i32 3"), "{ir}");
        assert!(ir.contains("c\"hi\""), "{ir}");
        assert!(ir.contains("c\"bye\""), "{ir}");
        // exported memory alias
        assert!(ir.contains("alias ptr, ptr @weblox_memory_base"), "{ir}");
        // active data copied in init via memcpy libcall
        assert!(ir.contains("call ptr @memcpy("), "{ir}");
    }

    #[test]
    fn multi_result_uses_struct_return() {
        let ir = ir_of(
            r#"(module (import "env" "pair" (func (result i32 i64)))
                 (func (export "mk") (result i32 i64) (i32.const 1) (i64.const 2))
                 (memory 1))"#,
        );
        assert!(ir.contains("declare { i32, i64 } @w2c_env_pair()"), "{ir}");
        assert!(ir.contains("define { i32, i64 } @mk("), "{ir}");
    }

    #[test]
    fn table_static_init_and_start_call() {
        let ir = ir_of(
            r#"(module (memory 1)
                 (table 2 funcref)
                 (func $a (result i32) (i32.const 1))
                 (func $b (result i32) (i32.const 2))
                 (elem (i32.const 1) $b)
                 (func (export "go") (call $a) (drop))
                 (start $a))"#,
        );
        assert!(ir.contains("@weblox_table0"), "{ir}");
        // slot 1 holds $b's descriptor; the descriptor holds $b
        assert!(ir.contains("ptr @weblox_desc1"), "{ir}");
        assert!(ir.contains("ptr @weblox_f1"), "{ir}");
        // table length starts at the initial size; the active
        // elem segment is dropped (length 0)
        assert!(ir.contains("@weblox_table0_len = global i64 2"), "{ir}");
        assert!(
            ir.contains("@weblox_elem_len = global [1 x i64] zeroinitializer"),
            "{ir}"
        );
        // init calls the start function ($a = index 0)
        assert!(ir.contains("call i32 @weblox_f0()"), "{ir}");
    }

    #[test]
    fn export_name_collision_is_rejected() {
        let bytes = wat::parse_str(r#"(module (func (export "weblox_init")) (memory 1))"#)
            .expect("assembles");
        let plan = crate::plan::parse_plan(&bytes).expect("plan");
        let ctx = Context::create();
        let err = build_module(&ctx, &plan).expect_err("must reject");
        assert!(err.to_string().contains("collides"), "{err}");
    }

    #[test]
    fn object_emission_for_host_triple() {
        let bytes = wat::parse_str(TINY).expect("assembles");
        let plan = crate::plan::parse_plan(&bytes).expect("plan");
        let ctx = Context::create();
        let (module, stats) = build_module_with_bodies(&ctx, &plan, &bytes).expect("build");
        assert_eq!(stats.translated, 1, "{stats:?}");
        let path =
            std::env::temp_dir().join(format!("wasm2llvm-emit-test-{}.o", std::process::id()));
        write_object(&module, "x86_64-unknown-linux-gnu", 0, &path, false).expect("object");
        let len = std::fs::metadata(&path).expect("stat").len();
        assert!(len > 0);
        let _ = std::fs::remove_file(&path);
    }
}
