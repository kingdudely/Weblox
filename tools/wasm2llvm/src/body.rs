//! Milestone-2/3/4 function-body translation: numeric operators,
//! structured control flow, checked scalar memory accesses,
//! bulk-memory operators, tables and `call_indirect` over inkwell.
//!
//! Shape (see `docs/WASM2LLVM.md`): one explicit frame stack per
//! function. `Block`/`If` merges collect `(predecessor, values)`
//! pairs from fall-throughs and branches and resolve them into SSA
//! phis at the merge block (a single predecessor needs no phi).
//! `Loop` parameters are phis in the loop header, seeded from the
//! pre-header and completed by back-edge branches. Dead code after
//! `br`/`return`/`unreachable` is tracked structurally: frames are
//! still pushed/popped, but no instructions are emitted until a
//! merge with at least one real predecessor revives reachability.
//!
//! Locals live in allocas (params stored by the prologue); the
//! optimizer's mem2reg/SROA at higher opt levels promotes them.
//! Operand-stack values are SSA values directly.
//!
//! Unsupported-operator policy: the caller pre-scans the body with
//! [`prescan_body`]. A body containing an unsupported
//! operator is never partially translated — the emitter leaves the
//! trapping stub in place and counts the operator. Translation
//! errors after a clean pre-scan are bugs; the caller deletes any
//! partial blocks and falls back to the stub as well, so one bad
//! body can never poison the whole module build.
//!
//! Milestone-3 memory (see `docs/WASM2LLVM.md`): scalar
//! loads/stores and `memory.size/grow/copy/fill/init` +
//! `data.drop` on memory 0. Every access is range-checked against
//! `weblox_memory_len` (bytes) with a branch to an `llvm.trap`
//! block; bulk operators check all ranges before any copy.
//! Access alignment is set to 1 (wasm permits unaligned accesses
//! regardless of the memarg hint). `memory.grow` forwards to the
//! host's `weblox_memory_grow`. Guard-page elision of the checks
//! is milestone-9 optimizer work.
//!
//! Milestone-4 tables: a funcref is a pointer to a per-function
//! descriptor `{ fn_ptr, canonical_type_id }` (see `emit.rs`), so
//! the type id travels with the reference through locals, globals
//! and every table mutation (`set`/`fill`/`grow`/`copy`/`init`)
//! instead of living in a parallel array that a runtime value
//! could not update. `call_indirect` bounds-checks against the
//! table length variable, traps on null, compares the descriptor
//! type id against the call site's canonical id, then calls the
//! descriptor's function pointer indirectly.
//!
//! Milestone-5 SIMD: the full regular fixed-width SIMD set
//! (loads/stores incl. splat/zero/extend/lane forms, splat/
//! extract/replace lane, shuffle/swizzle, all lane arithmetic,
//! comparisons, conversions) over `<16 x i8>` values bitcast to
//! lane vector types (see `do_simd`). Relaxed-SIMD operators
//! remain unsupported and stub their containing function
//! (zero sites in the pinned module).
//!
//! Milestone-6 atomics: the full threads-proposal memory set
//! (atomic loads/stores, RMW add/sub/and/or/xor/xchg/cmpxchg at
//! every width, `memory.atomic.notify/wait32/wait64`,
//! `atomic.fence`) lowers to LLVM atomic instructions at
//! `seq_cst` ordering (the wasm2c-oracle ordering, measured
//! 2026-12-09) behind the milestone-3 bounds guard plus a
//! natural-alignment guard (unaligned atomics trap, as in
//! V8/wasm2c). Wait/notify forward to host functions
//! `weblox_mem_atomic_*` (see `emit.rs` host contract); wait
//! on a non-shared memory traps after the range/alignment
//! guards (Node/V8 oracle). GC/table/global atomic operators
//! stay unsupported.
//!
//! Milestone-8 EH: `try_table`/`throw`/`throw_ref` (the current
//! exception-handling proposal) lower to a libc setjmp/longjmp
//! handler stack (see `emit.rs` for the runtime shape). Each
//! try_table snapshots its operand stack to a malloc'd buffer
//! and registers a handler node; the landing block matches the
//! in-flight exnref's tag against the catch clauses, restores
//! (snapshot prefix below the target label + tag operands) and
//! branches, or pops itself and longjmps outward. Handler pops
//! run on every structured exit — fall-through, br (direct),
//! br_if/br_table (per-target trampolines, so the fall-through
//! path keeps its handler), and return. `rethrow` and the old
//! try/catch proposal stay unsupported. Semantics oracle:
//! Deno/V8 15 on 2026-12-09 (catch delivers only the tag
//! operands to the target label — below-try values are
//! discarded; label depth 0 = innermost enclosing block, the
//! try_table itself not counted; throw_ref of null traps and
//! is not catchable).
//!
//! Known semantic gaps (documented, gated): trapping float->int
//! conversions still lower to the LLVM instructions whose
//! overflow behaviour is poison, not a trap (explicit checks
//! are future work). Integer div/rem by zero and signed
//! INT_MIN / -1 overflow are checked (trap branch) since
//! 2026-12-11 — measured SIGFPE at O2 in the pinned module
//! (f14852) with bare div/rem.

use inkwell::basic_block::BasicBlock;
use inkwell::builder::Builder;
use inkwell::context::Context;
use inkwell::intrinsics::Intrinsic;
use inkwell::module::Module;
use inkwell::types::{BasicTypeEnum, IntType, StructType, VectorType};
use inkwell::values::{
    BasicValue, BasicValueEnum, FloatValue, FunctionValue, GlobalValue, IntValue, PhiValue,
    PointerValue, ValueKind, VectorValue,
};
use inkwell::{AddressSpace, AtomicOrdering, AtomicRMWBinOp, FloatPredicate, IntPredicate};
use wasmparser::{
    AbstractHeapType, BlockType, Catch, FunctionBody, HeapType, MemArg, MemArgTarget, Operator,
    Ordering as WasmOrdering, RefType, TryTable as WasmTryTable, ValType,
};

use crate::emit::{llvm_type, wasm_func_type};
use crate::plan::{Plan, Sig};

pub type TxResult<T> = Result<T, String>;

fn addr0() -> AddressSpace {
    AddressSpace::from(0u16)
}

/// Short variant name of an operator (for stats/diagnostics):
/// `I32Add`, `Block`, `I32Load`, ...
pub fn op_variant_name(op: &Operator) -> String {
    let dbg = format!("{op:?}");
    dbg.split([' ', '(', '{']).next().unwrap_or("?").to_string()
}

/// Whether a table element type can hold funcrefs (abstract
/// `funcref` or a typed function reference). `call_indirect` is
/// only supported on such tables.
pub fn is_func_table_elem(ty: &RefType) -> bool {
    matches!(
        ty.heap_type(),
        HeapType::Abstract {
            ty: AbstractHeapType::Func,
            ..
        } | HeapType::Concrete(_)
            | HeapType::Exact(_)
    )
}

/// Result of the single operator pre-scan over a body: the first
/// unsupported operator (if any) and the number of catch-bearing
/// `try_table` sites (for EH alloca preallocation in
/// `translate_function`). Computed in one pass so translation
/// never rescans EH sites separately.
pub struct Prescan {
    pub unsupported: Option<String>,
    pub try_sites: usize,
}

/// First unsupported operator in a body, if any, plus the
/// catch-bearing try_table count. Kept in lockstep with the
/// operator match in `FuncTx::run` (plus the `do_simd` /
/// `do_atomic` dispatches) — this list *is* the currently
/// supported set (milestones 2–8).
pub fn prescan_body(body: &FunctionBody, plan: &Plan) -> Prescan {
    let mut try_sites = 0usize;
    let unsupported = prescan_inner(body, plan, &mut try_sites);
    Prescan {
        unsupported,
        try_sites,
    }
}

fn prescan_inner(body: &FunctionBody, plan: &Plan, try_sites: &mut usize) -> Option<String> {
    let mut ops = body.get_operators_reader().ok()?;
    while !ops.eof() {
        let op = ops.read().ok()?;
        if let Operator::TryTable { try_table } = &op {
            if !try_table.catches.is_empty() {
                *try_sites += 1;
            }
        }
        // Memory operators support memory 0 only (the plan rejects
        // multi-memory modules anyway); anything else stubs.
        let mem_ok = match &op {
            Operator::I32Load { memarg }
            | Operator::I64Load { memarg }
            | Operator::F32Load { memarg }
            | Operator::F64Load { memarg }
            | Operator::I32Load8S { memarg }
            | Operator::I32Load8U { memarg }
            | Operator::I32Load16S { memarg }
            | Operator::I32Load16U { memarg }
            | Operator::I64Load8S { memarg }
            | Operator::I64Load8U { memarg }
            | Operator::I64Load16S { memarg }
            | Operator::I64Load16U { memarg }
            | Operator::I64Load32S { memarg }
            | Operator::I64Load32U { memarg }
            | Operator::I32Store { memarg }
            | Operator::I64Store { memarg }
            | Operator::F32Store { memarg }
            | Operator::F64Store { memarg }
            | Operator::I32Store8 { memarg }
            | Operator::I32Store16 { memarg }
            | Operator::I64Store8 { memarg }
            | Operator::I64Store16 { memarg }
            | Operator::I64Store32 { memarg }
            // SIMD memory (milestone 5)
            | Operator::V128Load { memarg }
            | Operator::V128Load8x8S { memarg }
            | Operator::V128Load8x8U { memarg }
            | Operator::V128Load16x4S { memarg }
            | Operator::V128Load16x4U { memarg }
            | Operator::V128Load32x2S { memarg }
            | Operator::V128Load32x2U { memarg }
            | Operator::V128Load8Splat { memarg }
            | Operator::V128Load16Splat { memarg }
            | Operator::V128Load32Splat { memarg }
            | Operator::V128Load64Splat { memarg }
            | Operator::V128Load32Zero { memarg }
            | Operator::V128Load64Zero { memarg }
            | Operator::V128Store { memarg }
            | Operator::V128Load8Lane { memarg, .. }
            | Operator::V128Load16Lane { memarg, .. }
            | Operator::V128Load32Lane { memarg, .. }
            | Operator::V128Load64Lane { memarg, .. }
            | Operator::V128Store8Lane { memarg, .. }
            | Operator::V128Store16Lane { memarg, .. }
            | Operator::V128Store32Lane { memarg, .. }
            | Operator::V128Store64Lane { memarg, .. }
            // atomics (milestone 6)
            | Operator::MemoryAtomicNotify { memarg }
            | Operator::MemoryAtomicWait32 { memarg }
            | Operator::MemoryAtomicWait64 { memarg }
            | Operator::I32AtomicLoad { memarg }
            | Operator::I64AtomicLoad { memarg }
            | Operator::I32AtomicLoad8U { memarg }
            | Operator::I32AtomicLoad16U { memarg }
            | Operator::I64AtomicLoad8U { memarg }
            | Operator::I64AtomicLoad16U { memarg }
            | Operator::I64AtomicLoad32U { memarg }
            | Operator::I32AtomicStore { memarg }
            | Operator::I64AtomicStore { memarg }
            | Operator::I32AtomicStore8 { memarg }
            | Operator::I32AtomicStore16 { memarg }
            | Operator::I64AtomicStore8 { memarg }
            | Operator::I64AtomicStore16 { memarg }
            | Operator::I64AtomicStore32 { memarg }
            | Operator::I32AtomicRmwAdd { memarg }
            | Operator::I64AtomicRmwAdd { memarg }
            | Operator::I32AtomicRmw8AddU { memarg }
            | Operator::I32AtomicRmw16AddU { memarg }
            | Operator::I64AtomicRmw8AddU { memarg }
            | Operator::I64AtomicRmw16AddU { memarg }
            | Operator::I64AtomicRmw32AddU { memarg }
            | Operator::I32AtomicRmwSub { memarg }
            | Operator::I64AtomicRmwSub { memarg }
            | Operator::I32AtomicRmw8SubU { memarg }
            | Operator::I32AtomicRmw16SubU { memarg }
            | Operator::I64AtomicRmw8SubU { memarg }
            | Operator::I64AtomicRmw16SubU { memarg }
            | Operator::I64AtomicRmw32SubU { memarg }
            | Operator::I32AtomicRmwAnd { memarg }
            | Operator::I64AtomicRmwAnd { memarg }
            | Operator::I32AtomicRmw8AndU { memarg }
            | Operator::I32AtomicRmw16AndU { memarg }
            | Operator::I64AtomicRmw8AndU { memarg }
            | Operator::I64AtomicRmw16AndU { memarg }
            | Operator::I64AtomicRmw32AndU { memarg }
            | Operator::I32AtomicRmwOr { memarg }
            | Operator::I64AtomicRmwOr { memarg }
            | Operator::I32AtomicRmw8OrU { memarg }
            | Operator::I32AtomicRmw16OrU { memarg }
            | Operator::I64AtomicRmw8OrU { memarg }
            | Operator::I64AtomicRmw16OrU { memarg }
            | Operator::I64AtomicRmw32OrU { memarg }
            | Operator::I32AtomicRmwXor { memarg }
            | Operator::I64AtomicRmwXor { memarg }
            | Operator::I32AtomicRmw8XorU { memarg }
            | Operator::I32AtomicRmw16XorU { memarg }
            | Operator::I64AtomicRmw8XorU { memarg }
            | Operator::I64AtomicRmw16XorU { memarg }
            | Operator::I64AtomicRmw32XorU { memarg }
            | Operator::I32AtomicRmwXchg { memarg }
            | Operator::I64AtomicRmwXchg { memarg }
            | Operator::I32AtomicRmw8XchgU { memarg }
            | Operator::I32AtomicRmw16XchgU { memarg }
            | Operator::I64AtomicRmw8XchgU { memarg }
            | Operator::I64AtomicRmw16XchgU { memarg }
            | Operator::I64AtomicRmw32XchgU { memarg }
            | Operator::I32AtomicRmwCmpxchg { memarg }
            | Operator::I64AtomicRmwCmpxchg { memarg }
            | Operator::I32AtomicRmw8CmpxchgU { memarg }
            | Operator::I32AtomicRmw16CmpxchgU { memarg }
            | Operator::I64AtomicRmw8CmpxchgU { memarg }
            | Operator::I64AtomicRmw16CmpxchgU { memarg }
            | Operator::I64AtomicRmw32CmpxchgU { memarg } => {
                matches!(memarg.target, MemArgTarget::Memory(0))
            }
            Operator::MemorySize { mem }
            | Operator::MemoryGrow { mem }
            | Operator::MemoryFill { mem } => *mem == 0,
            Operator::MemoryCopy { dst_mem, src_mem } => *dst_mem == 0 && *src_mem == 0,
            Operator::MemoryInit { mem, .. } => *mem == 0,
            _ => true,
        };
        if !mem_ok {
            return Some(op_variant_name(&op));
        }
        // Table operators need the referenced table/segment to
        // exist; `call_indirect` additionally needs a funcref
        // table, and `table.grow` needs a declared maximum (the
        // static backing array is sized to it — see emit.rs).
        let table_ok = match &op {
            Operator::CallIndirect { table_index, .. } => plan
                .tables
                .get(*table_index as usize)
                .is_some_and(|t| is_func_table_elem(&t.elem_ty)),
            Operator::TableGet { table }
            | Operator::TableSet { table }
            | Operator::TableSize { table }
            | Operator::TableFill { table } => plan.tables.get(*table as usize).is_some(),
            Operator::TableGrow { table } => plan
                .tables
                .get(*table as usize)
                .is_some_and(|t| t.maximum.is_some()),
            Operator::TableCopy {
                dst_table,
                src_table,
            } => {
                plan.tables.get(*dst_table as usize).is_some()
                    && plan.tables.get(*src_table as usize).is_some()
            }
            Operator::TableInit { elem_index, table } => {
                plan.tables.get(*table as usize).is_some()
                    && plan.elems.get(*elem_index as usize).is_some()
            }
            Operator::ElemDrop { elem_index } => plan.elems.get(*elem_index as usize).is_some(),
            _ => true,
        };
        if !table_ok {
            return Some(op_variant_name(&op));
        }
        // EH (milestone 8) needs declared tags (the EhCtx exists
        // only then) and in-range tag indices.
        let eh_ok = match &op {
            Operator::Throw { tag_index } => (*tag_index as usize) < plan.tags.len(),
            Operator::ThrowRef => !plan.tags.is_empty(),
            Operator::TryTable { try_table } => {
                !plan.tags.is_empty()
                    && try_table.catches.iter().all(|c| match c {
                        Catch::One { tag, .. } | Catch::OneRef { tag, .. } => {
                            (*tag as usize) < plan.tags.len()
                        }
                        Catch::All { .. } | Catch::AllRef { .. } => true,
                    })
            }
            _ => true,
        };
        if !eh_ok {
            return Some(op_variant_name(&op));
        }
        let supported = matches!(
            op,
            Operator::Unreachable
                | Operator::Nop
                | Operator::Block { .. }
                | Operator::Loop { .. }
                | Operator::If { .. }
                | Operator::Else
                | Operator::End
                | Operator::Br { .. }
                | Operator::BrIf { .. }
                | Operator::BrTable { .. }
                | Operator::Return
                | Operator::Call { .. }
                | Operator::CallIndirect { .. }
                // tail calls + typed-ref calls (milestone 7)
                | Operator::ReturnCall { .. }
                | Operator::ReturnCallIndirect { .. }
                | Operator::CallRef { .. }
                | Operator::ReturnCallRef { .. }
                // EH (milestone 8; rethrow/old try-catch stay out)
                | Operator::TryTable { .. }
                | Operator::Throw { .. }
                | Operator::ThrowRef
                // tables (milestone 4)
                | Operator::TableGet { .. }
                | Operator::TableSet { .. }
                | Operator::TableSize { .. }
                | Operator::TableGrow { .. }
                | Operator::TableFill { .. }
                | Operator::TableCopy { .. }
                | Operator::TableInit { .. }
                | Operator::ElemDrop { .. }
                | Operator::Drop
                | Operator::Select
                | Operator::TypedSelect { .. }
                | Operator::LocalGet { .. }
                | Operator::LocalSet { .. }
                | Operator::LocalTee { .. }
                | Operator::GlobalGet { .. }
                | Operator::GlobalSet { .. }
                | Operator::RefNull { .. }
                | Operator::RefFunc { .. }
                | Operator::RefIsNull
                // memory (milestone 3): scalar loads/stores + bulk
                | Operator::I32Load { .. }
                | Operator::I64Load { .. }
                | Operator::F32Load { .. }
                | Operator::F64Load { .. }
                | Operator::I32Load8S { .. }
                | Operator::I32Load8U { .. }
                | Operator::I32Load16S { .. }
                | Operator::I32Load16U { .. }
                | Operator::I64Load8S { .. }
                | Operator::I64Load8U { .. }
                | Operator::I64Load16S { .. }
                | Operator::I64Load16U { .. }
                | Operator::I64Load32S { .. }
                | Operator::I64Load32U { .. }
                | Operator::I32Store { .. }
                | Operator::I64Store { .. }
                | Operator::F32Store { .. }
                | Operator::F64Store { .. }
                | Operator::I32Store8 { .. }
                | Operator::I32Store16 { .. }
                | Operator::I64Store8 { .. }
                | Operator::I64Store16 { .. }
                | Operator::I64Store32 { .. }
                | Operator::MemorySize { .. }
                | Operator::MemoryGrow { .. }
                | Operator::MemoryInit { .. }
                | Operator::DataDrop { .. }
                | Operator::MemoryCopy { .. }
                | Operator::MemoryFill { .. }
                | Operator::I32Const { .. }
                | Operator::I64Const { .. }
                | Operator::F32Const { .. }
                | Operator::F64Const { .. }
                // i32 arithmetic/comparison/bitwise
                | Operator::I32Eqz
                | Operator::I32Eq
                | Operator::I32Ne
                | Operator::I32LtS
                | Operator::I32LtU
                | Operator::I32GtS
                | Operator::I32GtU
                | Operator::I32LeS
                | Operator::I32LeU
                | Operator::I32GeS
                | Operator::I32GeU
                | Operator::I32Clz
                | Operator::I32Ctz
                | Operator::I32Popcnt
                | Operator::I32Add
                | Operator::I32Sub
                | Operator::I32Mul
                | Operator::I32DivS
                | Operator::I32DivU
                | Operator::I32RemS
                | Operator::I32RemU
                | Operator::I32And
                | Operator::I32Or
                | Operator::I32Xor
                | Operator::I32Shl
                | Operator::I32ShrS
                | Operator::I32ShrU
                | Operator::I32Rotl
                | Operator::I32Rotr
                // i64 arithmetic/comparison/bitwise
                | Operator::I64Eqz
                | Operator::I64Eq
                | Operator::I64Ne
                | Operator::I64LtS
                | Operator::I64LtU
                | Operator::I64GtS
                | Operator::I64GtU
                | Operator::I64LeS
                | Operator::I64LeU
                | Operator::I64GeS
                | Operator::I64GeU
                | Operator::I64Clz
                | Operator::I64Ctz
                | Operator::I64Popcnt
                | Operator::I64Add
                | Operator::I64Sub
                | Operator::I64Mul
                | Operator::I64DivS
                | Operator::I64DivU
                | Operator::I64RemS
                | Operator::I64RemU
                | Operator::I64And
                | Operator::I64Or
                | Operator::I64Xor
                | Operator::I64Shl
                | Operator::I64ShrS
                | Operator::I64ShrU
                | Operator::I64Rotl
                | Operator::I64Rotr
                // f32
                | Operator::F32Eq
                | Operator::F32Ne
                | Operator::F32Lt
                | Operator::F32Gt
                | Operator::F32Le
                | Operator::F32Ge
                | Operator::F32Abs
                | Operator::F32Neg
                | Operator::F32Ceil
                | Operator::F32Floor
                | Operator::F32Trunc
                | Operator::F32Nearest
                | Operator::F32Sqrt
                | Operator::F32Add
                | Operator::F32Sub
                | Operator::F32Mul
                | Operator::F32Div
                | Operator::F32Min
                | Operator::F32Max
                | Operator::F32Copysign
                // f64
                | Operator::F64Eq
                | Operator::F64Ne
                | Operator::F64Lt
                | Operator::F64Gt
                | Operator::F64Le
                | Operator::F64Ge
                | Operator::F64Abs
                | Operator::F64Neg
                | Operator::F64Ceil
                | Operator::F64Floor
                | Operator::F64Trunc
                | Operator::F64Nearest
                | Operator::F64Sqrt
                | Operator::F64Add
                | Operator::F64Sub
                | Operator::F64Mul
                | Operator::F64Div
                | Operator::F64Min
                | Operator::F64Max
                | Operator::F64Copysign
                // conversions / reinterpret / extend
                | Operator::I32WrapI64
                | Operator::I32TruncF32S
                | Operator::I32TruncF32U
                | Operator::I32TruncF64S
                | Operator::I32TruncF64U
                | Operator::I64ExtendI32S
                | Operator::I64ExtendI32U
                | Operator::I64TruncF32S
                | Operator::I64TruncF32U
                | Operator::I64TruncF64S
                | Operator::I64TruncF64U
                | Operator::F32ConvertI32S
                | Operator::F32ConvertI32U
                | Operator::F32ConvertI64S
                | Operator::F32ConvertI64U
                | Operator::F32DemoteF64
                | Operator::F64ConvertI32S
                | Operator::F64ConvertI32U
                | Operator::F64ConvertI64S
                | Operator::F64ConvertI64U
                | Operator::F64PromoteF32
                | Operator::I32ReinterpretF32
                | Operator::I64ReinterpretF64
                | Operator::F32ReinterpretI32
                | Operator::F64ReinterpretI64
                | Operator::I32Extend8S
                | Operator::I32Extend16S
                | Operator::I64Extend8S
                | Operator::I64Extend16S
                | Operator::I64Extend32S
                | Operator::I32TruncSatF32S
                | Operator::I32TruncSatF32U
                | Operator::I32TruncSatF64S
                | Operator::I32TruncSatF64U
                | Operator::I64TruncSatF32S
                | Operator::I64TruncSatF32U
                | Operator::I64TruncSatF64S
                | Operator::I64TruncSatF64U
                // SIMD (milestone 5; relaxed-SIMD stays unsupported)
                | Operator::V128Load { .. }
                | Operator::V128Load8x8S { .. }
                | Operator::V128Load8x8U { .. }
                | Operator::V128Load16x4S { .. }
                | Operator::V128Load16x4U { .. }
                | Operator::V128Load32x2S { .. }
                | Operator::V128Load32x2U { .. }
                | Operator::V128Load8Splat { .. }
                | Operator::V128Load16Splat { .. }
                | Operator::V128Load32Splat { .. }
                | Operator::V128Load64Splat { .. }
                | Operator::V128Load32Zero { .. }
                | Operator::V128Load64Zero { .. }
                | Operator::V128Store { .. }
                | Operator::V128Load8Lane { .. }
                | Operator::V128Load16Lane { .. }
                | Operator::V128Load32Lane { .. }
                | Operator::V128Load64Lane { .. }
                | Operator::V128Store8Lane { .. }
                | Operator::V128Store16Lane { .. }
                | Operator::V128Store32Lane { .. }
                | Operator::V128Store64Lane { .. }
                | Operator::V128Const { .. }
                | Operator::I8x16Shuffle { .. }
                | Operator::I8x16Swizzle
                | Operator::I8x16Splat
                | Operator::I16x8Splat
                | Operator::I32x4Splat
                | Operator::I64x2Splat
                | Operator::F32x4Splat
                | Operator::F64x2Splat
                | Operator::I8x16ExtractLaneS { .. }
                | Operator::I8x16ExtractLaneU { .. }
                | Operator::I16x8ExtractLaneS { .. }
                | Operator::I16x8ExtractLaneU { .. }
                | Operator::I32x4ExtractLane { .. }
                | Operator::I64x2ExtractLane { .. }
                | Operator::F32x4ExtractLane { .. }
                | Operator::F64x2ExtractLane { .. }
                | Operator::I8x16ReplaceLane { .. }
                | Operator::I16x8ReplaceLane { .. }
                | Operator::I32x4ReplaceLane { .. }
                | Operator::I64x2ReplaceLane { .. }
                | Operator::F32x4ReplaceLane { .. }
                | Operator::F64x2ReplaceLane { .. }
                | Operator::V128Not
                | Operator::V128And
                | Operator::V128AndNot
                | Operator::V128Or
                | Operator::V128Xor
                | Operator::V128Bitselect
                | Operator::V128AnyTrue
                | Operator::I8x16Eq
                | Operator::I8x16Ne
                | Operator::I8x16LtS
                | Operator::I8x16LtU
                | Operator::I8x16GtS
                | Operator::I8x16GtU
                | Operator::I8x16LeS
                | Operator::I8x16LeU
                | Operator::I8x16GeS
                | Operator::I8x16GeU
                | Operator::I8x16Abs
                | Operator::I8x16Neg
                | Operator::I8x16Popcnt
                | Operator::I8x16AllTrue
                | Operator::I8x16Bitmask
                | Operator::I8x16Shl
                | Operator::I8x16ShrS
                | Operator::I8x16ShrU
                | Operator::I8x16Add
                | Operator::I8x16AddSatS
                | Operator::I8x16AddSatU
                | Operator::I8x16Sub
                | Operator::I8x16SubSatS
                | Operator::I8x16SubSatU
                | Operator::I8x16MinS
                | Operator::I8x16MinU
                | Operator::I8x16MaxS
                | Operator::I8x16MaxU
                | Operator::I8x16AvgrU
                | Operator::I8x16NarrowI16x8S
                | Operator::I8x16NarrowI16x8U
                | Operator::I16x8Eq
                | Operator::I16x8Ne
                | Operator::I16x8LtS
                | Operator::I16x8LtU
                | Operator::I16x8GtS
                | Operator::I16x8GtU
                | Operator::I16x8LeS
                | Operator::I16x8LeU
                | Operator::I16x8GeS
                | Operator::I16x8GeU
                | Operator::I16x8Abs
                | Operator::I16x8Neg
                | Operator::I16x8Q15MulrSatS
                | Operator::I16x8AllTrue
                | Operator::I16x8Bitmask
                | Operator::I16x8Shl
                | Operator::I16x8ShrS
                | Operator::I16x8ShrU
                | Operator::I16x8Add
                | Operator::I16x8AddSatS
                | Operator::I16x8AddSatU
                | Operator::I16x8Sub
                | Operator::I16x8SubSatS
                | Operator::I16x8SubSatU
                | Operator::I16x8Mul
                | Operator::I16x8MinS
                | Operator::I16x8MinU
                | Operator::I16x8MaxS
                | Operator::I16x8MaxU
                | Operator::I16x8AvgrU
                | Operator::I16x8NarrowI32x4S
                | Operator::I16x8NarrowI32x4U
                | Operator::I16x8ExtendLowI8x16S
                | Operator::I16x8ExtendHighI8x16S
                | Operator::I16x8ExtendLowI8x16U
                | Operator::I16x8ExtendHighI8x16U
                | Operator::I16x8ExtAddPairwiseI8x16S
                | Operator::I16x8ExtAddPairwiseI8x16U
                | Operator::I16x8ExtMulLowI8x16S
                | Operator::I16x8ExtMulHighI8x16S
                | Operator::I16x8ExtMulLowI8x16U
                | Operator::I16x8ExtMulHighI8x16U
                | Operator::I32x4Eq
                | Operator::I32x4Ne
                | Operator::I32x4LtS
                | Operator::I32x4LtU
                | Operator::I32x4GtS
                | Operator::I32x4GtU
                | Operator::I32x4LeS
                | Operator::I32x4LeU
                | Operator::I32x4GeS
                | Operator::I32x4GeU
                | Operator::I32x4Abs
                | Operator::I32x4Neg
                | Operator::I32x4AllTrue
                | Operator::I32x4Bitmask
                | Operator::I32x4Shl
                | Operator::I32x4ShrS
                | Operator::I32x4ShrU
                | Operator::I32x4Add
                | Operator::I32x4Sub
                | Operator::I32x4Mul
                | Operator::I32x4MinS
                | Operator::I32x4MinU
                | Operator::I32x4MaxS
                | Operator::I32x4MaxU
                | Operator::I32x4DotI16x8S
                | Operator::I32x4ExtendLowI16x8S
                | Operator::I32x4ExtendHighI16x8S
                | Operator::I32x4ExtendLowI16x8U
                | Operator::I32x4ExtendHighI16x8U
                | Operator::I32x4ExtAddPairwiseI16x8S
                | Operator::I32x4ExtAddPairwiseI16x8U
                | Operator::I32x4ExtMulLowI16x8S
                | Operator::I32x4ExtMulHighI16x8S
                | Operator::I32x4ExtMulLowI16x8U
                | Operator::I32x4ExtMulHighI16x8U
                | Operator::I64x2Eq
                | Operator::I64x2Ne
                | Operator::I64x2LtS
                | Operator::I64x2GtS
                | Operator::I64x2LeS
                | Operator::I64x2GeS
                | Operator::I64x2Abs
                | Operator::I64x2Neg
                | Operator::I64x2AllTrue
                | Operator::I64x2Bitmask
                | Operator::I64x2Shl
                | Operator::I64x2ShrS
                | Operator::I64x2ShrU
                | Operator::I64x2Add
                | Operator::I64x2Sub
                | Operator::I64x2Mul
                | Operator::I64x2ExtendLowI32x4S
                | Operator::I64x2ExtendHighI32x4S
                | Operator::I64x2ExtendLowI32x4U
                | Operator::I64x2ExtendHighI32x4U
                | Operator::I64x2ExtMulLowI32x4S
                | Operator::I64x2ExtMulHighI32x4S
                | Operator::I64x2ExtMulLowI32x4U
                | Operator::I64x2ExtMulHighI32x4U
                | Operator::F32x4Eq
                | Operator::F32x4Ne
                | Operator::F32x4Lt
                | Operator::F32x4Gt
                | Operator::F32x4Le
                | Operator::F32x4Ge
                | Operator::F32x4Ceil
                | Operator::F32x4Floor
                | Operator::F32x4Trunc
                | Operator::F32x4Nearest
                | Operator::F32x4Abs
                | Operator::F32x4Neg
                | Operator::F32x4Sqrt
                | Operator::F32x4Add
                | Operator::F32x4Sub
                | Operator::F32x4Mul
                | Operator::F32x4Div
                | Operator::F32x4Min
                | Operator::F32x4Max
                | Operator::F32x4PMin
                | Operator::F32x4PMax
                | Operator::F64x2Eq
                | Operator::F64x2Ne
                | Operator::F64x2Lt
                | Operator::F64x2Gt
                | Operator::F64x2Le
                | Operator::F64x2Ge
                | Operator::F64x2Ceil
                | Operator::F64x2Floor
                | Operator::F64x2Trunc
                | Operator::F64x2Nearest
                | Operator::F64x2Abs
                | Operator::F64x2Neg
                | Operator::F64x2Sqrt
                | Operator::F64x2Add
                | Operator::F64x2Sub
                | Operator::F64x2Mul
                | Operator::F64x2Div
                | Operator::F64x2Min
                | Operator::F64x2Max
                | Operator::F64x2PMin
                | Operator::F64x2PMax
                | Operator::I32x4TruncSatF32x4S
                | Operator::I32x4TruncSatF32x4U
                | Operator::F32x4ConvertI32x4S
                | Operator::F32x4ConvertI32x4U
                | Operator::I32x4TruncSatF64x2SZero
                | Operator::I32x4TruncSatF64x2UZero
                | Operator::F64x2ConvertLowI32x4S
                | Operator::F64x2ConvertLowI32x4U
                | Operator::F32x4DemoteF64x2Zero
                | Operator::F64x2PromoteLowF32x4
                // atomics (milestone 6; GC/table/global atomics stay unsupported)
                | Operator::MemoryAtomicNotify { .. }
                | Operator::MemoryAtomicWait32 { .. }
                | Operator::MemoryAtomicWait64 { .. }
                | Operator::AtomicFence { .. }
                | Operator::I32AtomicLoad { .. }
                | Operator::I64AtomicLoad { .. }
                | Operator::I32AtomicLoad8U { .. }
                | Operator::I32AtomicLoad16U { .. }
                | Operator::I64AtomicLoad8U { .. }
                | Operator::I64AtomicLoad16U { .. }
                | Operator::I64AtomicLoad32U { .. }
                | Operator::I32AtomicStore { .. }
                | Operator::I64AtomicStore { .. }
                | Operator::I32AtomicStore8 { .. }
                | Operator::I32AtomicStore16 { .. }
                | Operator::I64AtomicStore8 { .. }
                | Operator::I64AtomicStore16 { .. }
                | Operator::I64AtomicStore32 { .. }
                | Operator::I32AtomicRmwAdd { .. }
                | Operator::I64AtomicRmwAdd { .. }
                | Operator::I32AtomicRmw8AddU { .. }
                | Operator::I32AtomicRmw16AddU { .. }
                | Operator::I64AtomicRmw8AddU { .. }
                | Operator::I64AtomicRmw16AddU { .. }
                | Operator::I64AtomicRmw32AddU { .. }
                | Operator::I32AtomicRmwSub { .. }
                | Operator::I64AtomicRmwSub { .. }
                | Operator::I32AtomicRmw8SubU { .. }
                | Operator::I32AtomicRmw16SubU { .. }
                | Operator::I64AtomicRmw8SubU { .. }
                | Operator::I64AtomicRmw16SubU { .. }
                | Operator::I64AtomicRmw32SubU { .. }
                | Operator::I32AtomicRmwAnd { .. }
                | Operator::I64AtomicRmwAnd { .. }
                | Operator::I32AtomicRmw8AndU { .. }
                | Operator::I32AtomicRmw16AndU { .. }
                | Operator::I64AtomicRmw8AndU { .. }
                | Operator::I64AtomicRmw16AndU { .. }
                | Operator::I64AtomicRmw32AndU { .. }
                | Operator::I32AtomicRmwOr { .. }
                | Operator::I64AtomicRmwOr { .. }
                | Operator::I32AtomicRmw8OrU { .. }
                | Operator::I32AtomicRmw16OrU { .. }
                | Operator::I64AtomicRmw8OrU { .. }
                | Operator::I64AtomicRmw16OrU { .. }
                | Operator::I64AtomicRmw32OrU { .. }
                | Operator::I32AtomicRmwXor { .. }
                | Operator::I64AtomicRmwXor { .. }
                | Operator::I32AtomicRmw8XorU { .. }
                | Operator::I32AtomicRmw16XorU { .. }
                | Operator::I64AtomicRmw8XorU { .. }
                | Operator::I64AtomicRmw16XorU { .. }
                | Operator::I64AtomicRmw32XorU { .. }
                | Operator::I32AtomicRmwXchg { .. }
                | Operator::I64AtomicRmwXchg { .. }
                | Operator::I32AtomicRmw8XchgU { .. }
                | Operator::I32AtomicRmw16XchgU { .. }
                | Operator::I64AtomicRmw8XchgU { .. }
                | Operator::I64AtomicRmw16XchgU { .. }
                | Operator::I64AtomicRmw32XchgU { .. }
                | Operator::I32AtomicRmwCmpxchg { .. }
                | Operator::I64AtomicRmwCmpxchg { .. }
                | Operator::I32AtomicRmw8CmpxchgU { .. }
                | Operator::I32AtomicRmw16CmpxchgU { .. }
                | Operator::I64AtomicRmw8CmpxchgU { .. }
                | Operator::I64AtomicRmw16CmpxchgU { .. }
                | Operator::I64AtomicRmw32CmpxchgU { .. }
        );
        if !supported {
            return Some(op_variant_name(&op));
        }
    }
    None
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FrameKind {
    Function,
    Block,
    Loop,
    If,
    TryTable,
}

/// One catch clause of a try_table, with its label depth already
/// resolved to an absolute frame index (depths count enclosing
/// blocks only — the try_table itself is not counted, measured
/// on the binary + Deno/V8 oracle 2026-12-09).
#[derive(Clone, Copy)]
enum EhCatchKind {
    One(u32),
    OneRef(u32),
    All,
    AllRef,
}

#[derive(Clone)]
struct EhCatch {
    kind: EhCatchKind,
    target: usize,
}

/// Per-try_table runtime state (milestone 8): the handler node
/// alloca `{ prev, jmpbuf[256], snap }` (one alloca per site —
/// the pinned module has 357k sites, and IR size is emit RSS),
/// the landing (dispatch) block, the operand types of the
/// snapshot prefix (for restore loads; truncated to the deepest
/// catch-target base), and the catch clauses with resolved
/// targets.
#[derive(Clone)]
struct EhSite<'ctx> {
    node: PointerValue<'ctx>,
    /// Setjmp taken-edge target: the dispatch block (tag-test
    /// chain) when the first clause matches by tag, or the single
    /// landing block when the first clause is catch_all(_ref) —
    /// the pinned module's shape for 99.2% of sites (measured
    /// 2026-12-10), where a dispatch+nomatch chain would be
    /// provably-dead blocks.
    dispatch_bb: Option<BasicBlock<'ctx>>,
    first_land: Option<BasicBlock<'ctx>>,
    entry_tys: Vec<BasicTypeEnum<'ctx>>,
    catches: Vec<EhCatch>,
}

/// EH runtime state handed to body translation (milestone 8):
/// the handler-stack head and in-flight exnref globals, the
/// libc setjmp/longjmp/malloc/free declarations, the handler
/// node struct type, and the exnref slot count (widest tag
/// signature). `None` when the module declares no tags.
#[derive(Clone)]
pub struct EhCtx<'ctx> {
    pub head: GlobalValue<'ctx>,
    pub current: GlobalValue<'ctx>,
    pub setjmp: FunctionValue<'ctx>,
    pub longjmp: FunctionValue<'ctx>,
    pub malloc: FunctionValue<'ctx>,
    pub free: FunctionValue<'ctx>,
    pub node_ty: StructType<'ctx>,
    pub exn_slots: u32,
}

struct Frame<'ctx> {
    kind: FrameKind,
    params: Vec<ValType>,
    results: Vec<ValType>,
    /// Where `br` to this frame goes: merge block (block/if/
    /// function) or loop header.
    branch_bb: BasicBlock<'ctx>,
    /// Fall-through exit block (loop exit / block+if merge /
    /// function exit). Same as branch_bb except for loops.
    merge_bb: Option<BasicBlock<'ctx>>,
    else_bb: Option<BasicBlock<'ctx>>,
    had_else: bool,
    /// Frame was entered while unreachable (dead): its merges can
    /// never gain the synthetic else-path predecessor.
    dead_entered: bool,
    /// Operand-stack height below this frame's params.
    base_height: usize,
    /// `if` only: param values as they were at the `if`, for the
    /// else path.
    if_params: Vec<BasicValueEnum<'ctx>>,
    /// `(predecessor block, result values)` pairs reaching the
    /// merge block from branches (fall-throughs append at End).
    merge_preds: Vec<(BasicBlock<'ctx>, Vec<BasicValueEnum<'ctx>>)>,
    /// Loop only: header phis for the loop params.
    loop_phis: Vec<PhiValue<'ctx>>,
    /// TryTable only: handler registration to pop on every exit.
    eh: Option<EhSite<'ctx>>,
}

#[derive(Clone, Copy)]
enum IntBin {
    Add,
    Sub,
    Mul,
    DivS,
    DivU,
    RemS,
    RemU,
    And,
    Or,
    Xor,
    Shl,
    ShrS,
    ShrU,
    Rotl,
    Rotr,
}

#[derive(Clone, Copy)]
enum FloatBin {
    Add,
    Sub,
    Mul,
    Div,
    Min,
    Max,
    Copysign,
}

#[derive(Clone, Copy)]
enum FloatUnary {
    Abs,
    Neg,
    Ceil,
    Floor,
    Trunc,
    Nearest,
    Sqrt,
}

/// Engine memory state handed to body translation: the
/// host-assigned base/len variables, the host grow function, and
/// the per-segment data table (lengths array + blob pointers).
/// All `None`/empty when the module declares no memory. The
/// `atomic_*` host functions implement `memory.atomic.wait*` /
/// `notify` (milestone 6; see the host contract in `emit.rs`).
#[derive(Clone)]
pub struct MemoryCtx<'ctx> {
    pub base: Option<GlobalValue<'ctx>>,
    pub len: Option<GlobalValue<'ctx>>,
    pub grow: Option<FunctionValue<'ctx>>,
    pub data_len: Option<GlobalValue<'ctx>>,
    pub data_ptrs: Vec<PointerValue<'ctx>>,
    pub atomic_notify: Option<FunctionValue<'ctx>>,
    pub atomic_wait32: Option<FunctionValue<'ctx>>,
    pub atomic_wait64: Option<FunctionValue<'ctx>>,
    /// Guard-page elision (memory32 only): when true, scalar /
    /// atomic *bounds* checks are omitted entirely (SIMD memory
    /// ops keep theirs — backends may narrow vector accesses) —
    /// the host contract is that `weblox_memory_base` points
    /// at a reservation covering the whole memory32 address
    /// space with PROT_NONE guard pages after it, so an
    /// out-of-bounds access faults instead of trapping via
    /// `llvm.trap`. Alignment guards (atomics) and bulk-op
    /// range checks stay explicit regardless.
    pub elide_bounds: bool,
}

/// One table's engine state: the descriptor-pointer array (sized
/// to the table's maximum when bounded, else to its initial size)
/// and the current-length variable (bytes are elements here).
#[derive(Clone, Copy)]
pub struct TableState<'ctx> {
    pub ptr: GlobalValue<'ctx>,
    pub len: GlobalValue<'ctx>,
    pub capacity: u64,
}

/// Engine table state handed to body translation: per-table
/// arrays/lengths, per-elem-segment descriptor arrays and
/// lengths (`weblox_elem_len`; active/declared segments are 0,
/// their dropped post-instantiation state), the canonical type
/// id per type-section index, and the descriptor struct type.
#[derive(Clone)]
pub struct TableCtx<'ctx> {
    pub tables: Vec<TableState<'ctx>>,
    pub elem_ptrs: Vec<PointerValue<'ctx>>,
    pub elem_len: Option<GlobalValue<'ctx>>,
    pub type_ids: std::rc::Rc<Vec<u32>>,
    pub desc_ty: StructType<'ctx>,
}

struct FuncTx<'ctx, 'a> {
    ctx: &'ctx Context,
    module: &'a Module<'ctx>,
    builder: Builder<'ctx>,
    func: FunctionValue<'ctx>,
    sig: Sig,
    plan: &'a Plan,
    funcs: &'a [FunctionValue<'ctx>],
    descs: &'a [PointerValue<'ctx>],
    globals: &'a [GlobalValue<'ctx>],
    mem: MemoryCtx<'ctx>,
    tables: TableCtx<'ctx>,
    eh: Option<EhCtx<'ctx>>,
    eh_allocas: Vec<PointerValue<'ctx>>,
    eh_next: usize,
    locals: Vec<PointerValue<'ctx>>,
    local_tys: Vec<ValType>,
    stack: Vec<BasicValueEnum<'ctx>>,
    frames: Vec<Frame<'ctx>>,
    cur: Option<BasicBlock<'ctx>>,
    unreachable: bool,
}

impl<'ctx, 'a> FuncTx<'ctx, 'a> {
    fn map<T, E: std::fmt::Display>(r: Result<T, E>) -> TxResult<T> {
        r.map_err(|e| e.to_string())
    }

    fn ty(&self, vt: &ValType) -> BasicTypeEnum<'ctx> {
        llvm_type(self.ctx, vt)
    }

    fn zero_of(&self, vt: &ValType) -> BasicValueEnum<'ctx> {
        match vt {
            ValType::I32 => self.ctx.i32_type().const_zero().as_basic_value_enum(),
            ValType::I64 => self.ctx.i64_type().const_zero().as_basic_value_enum(),
            ValType::F32 => self.ctx.f32_type().const_zero().as_basic_value_enum(),
            ValType::F64 => self.ctx.f64_type().const_zero().as_basic_value_enum(),
            ValType::V128 => self
                .ctx
                .i8_type()
                .vec_type(16)
                .const_zero()
                .as_basic_value_enum(),
            ValType::Ref(_) => self
                .ctx
                .ptr_type(addr0())
                .const_null()
                .as_basic_value_enum(),
        }
    }

    fn append_bb(&self, name: &str) -> BasicBlock<'ctx> {
        self.ctx.append_basic_block(self.func, name)
    }

    fn position(&mut self, bb: BasicBlock<'ctx>) {
        self.builder.position_at_end(bb);
        self.cur = Some(bb);
    }

    fn cur_bb(&self) -> TxResult<BasicBlock<'ctx>> {
        self.cur.ok_or_else(|| "no current block".to_string())
    }

    fn push(&mut self, v: BasicValueEnum<'ctx>) {
        self.stack.push(v);
    }

    fn pop_val(&mut self) -> TxResult<BasicValueEnum<'ctx>> {
        self.stack
            .pop()
            .ok_or_else(|| "operand stack underflow".to_string())
    }

    fn pop_n(&mut self, n: usize) -> TxResult<Vec<BasicValueEnum<'ctx>>> {
        if self.stack.len() < n {
            return Err(format!(
                "operand stack underflow: need {n}, have {}",
                self.stack.len()
            ));
        }
        Ok(self.stack.split_off(self.stack.len() - n))
    }

    fn peek_n(&self, n: usize) -> TxResult<Vec<BasicValueEnum<'ctx>>> {
        if self.stack.len() < n {
            return Err(format!(
                "operand stack underflow (peek): need {n}, have {}",
                self.stack.len()
            ));
        }
        Ok(self.stack[self.stack.len() - n..].to_vec())
    }

    fn pop_int(&mut self) -> TxResult<IntValue<'ctx>> {
        match self.pop_val()? {
            BasicValueEnum::IntValue(v) => Ok(v),
            _ => Err("expected i32/i64 operand".to_string()),
        }
    }

    fn pop_float(&mut self) -> TxResult<FloatValue<'ctx>> {
        match self.pop_val()? {
            BasicValueEnum::FloatValue(v) => Ok(v),
            _ => Err("expected f32/f64 operand".to_string()),
        }
    }

    fn resolve_blocktype(&self, bt: &BlockType) -> TxResult<(Vec<ValType>, Vec<ValType>)> {
        Ok(match bt {
            BlockType::Empty => (vec![], vec![]),
            BlockType::Type(v) => (vec![], vec![*v]),
            BlockType::FuncType(i) => {
                let sig = self
                    .plan
                    .sig_of_type(*i)
                    .map_err(|e| e.to_string())?
                    .clone();
                (sig.params, sig.results)
            }
        })
    }

    /// Record a branch to frame `idx` from the current block.
    /// Returns the branch target block.
    fn record_branch(&mut self, idx: usize) -> TxResult<BasicBlock<'ctx>> {
        let (arity, is_loop, branch_bb) = {
            let f = self
                .frames
                .get(idx)
                .ok_or_else(|| "branch depth out of range".to_string())?;
            let arity = if f.kind == FrameKind::Loop {
                f.params.len()
            } else {
                f.results.len()
            };
            (arity, f.kind == FrameKind::Loop, f.branch_bb)
        };
        let vals = self.peek_n(arity)?;
        let from = self.cur_bb()?;
        if is_loop {
            let phis = self.frames[idx].loop_phis.clone();
            if phis.len() != vals.len() {
                return Err("loop phi/param count mismatch".to_string());
            }
            for (phi, v) in phis.iter().zip(vals.iter()) {
                phi.add_incoming(&[(v, from)]);
            }
        } else {
            self.frames[idx].merge_preds.push((from, vals));
        }
        Ok(branch_bb)
    }

    fn frame_index(&self, depth: u32) -> TxResult<usize> {
        let d = depth as usize;
        if d >= self.frames.len() {
            return Err(format!(
                "branch depth {depth} out of range ({} frames)",
                self.frames.len()
            ));
        }
        Ok(self.frames.len() - 1 - d)
    }

    fn do_br(&mut self, depth: u32) -> TxResult<()> {
        let idx = self.frame_index(depth)?;
        // Exit any try_tables between here and the target
        // (innermost first) before branching out.
        self.eh_pop_exits(idx)?;
        let target = self.record_branch(idx)?;
        Self::map(self.builder.build_unconditional_branch(target))?;
        // Truncate only to the innermost frame's base, not the
        // target's: values below intermediate frames may still be
        // live on paths merging at those frames (the target's own
        // End truncates to the target base when it resolves).
        // Measured on the pinned module (func 112922): a `br` to
        // an outer block inside three nested blocks destroyed a
        // value sitting below them, underflowing later merges.
        let base = self.frames.last().map(|f| f.base_height).unwrap_or(0);
        self.stack.truncate(base);
        self.unreachable = true;
        Ok(())
    }

    fn do_return(&mut self) -> TxResult<()> {
        // Leaving the function exits every try_table.
        self.eh_pop_exits(0)?;
        let vals = self.peek_n(self.sig.results.len())?;
        let from = self.cur_bb()?;
        let target = self.frames[0].branch_bb;
        self.frames[0].merge_preds.push((from, vals));
        Self::map(self.builder.build_unconditional_branch(target))?;
        // Truncate only to the innermost frame's base (like
        // `unreachable`), NOT clear: values below that frame may
        // still be live on another path merging at an enclosing
        // frame (measured on the pinned module: a value computed
        // before an `if` whose then-branch returns was lost,
        // underflowing the merge). Enclosing Ends truncate to
        // their own bases as they resolve.
        let base = self.frames.last().map(|f| f.base_height).unwrap_or(0);
        self.stack.truncate(base);
        self.unreachable = true;
        Ok(())
    }

    /// Resolve merge predecessors into result values. The builder
    /// must already be positioned at the (empty) merge block.
    fn resolve_merge(
        &mut self,
        preds: &[(BasicBlock<'ctx>, Vec<BasicValueEnum<'ctx>>)],
        tys: &[ValType],
    ) -> TxResult<Vec<BasicValueEnum<'ctx>>> {
        if preds.len() == 1 {
            return Ok(preds[0].1.clone());
        }
        if preds.iter().any(|(_, vs)| vs.len() != tys.len()) {
            return Err("merge predecessor arity mismatch".to_string());
        }
        let mut out = Vec::with_capacity(tys.len());
        for (i, ty) in tys.iter().enumerate() {
            let phi = Self::map(self.builder.build_phi(self.ty(ty), "merge"))?;
            let incoming: Vec<(&dyn BasicValue<'ctx>, BasicBlock<'ctx>)> = preds
                .iter()
                .map(|(bb, vs)| (&vs[i] as &dyn BasicValue<'ctx>, *bb))
                .collect();
            phi.add_incoming(&incoming);
            out.push(phi.as_basic_value());
        }
        Ok(out)
    }

    fn build_return_vals(&mut self, vals: Vec<BasicValueEnum<'ctx>>) -> TxResult<()> {
        if vals.is_empty() {
            Self::map(self.builder.build_return(None))?;
            return Ok(());
        }
        if vals.len() == 1 {
            Self::map(self.builder.build_return(Some(&vals[0])))?;
            return Ok(());
        }
        let tys: Vec<BasicTypeEnum<'ctx>> = self.sig.results.iter().map(|t| self.ty(t)).collect();
        let struct_ty = self.ctx.struct_type(&tys, false);
        let mut agg = struct_ty.get_undef().as_basic_value_enum();
        for (i, v) in vals.iter().enumerate() {
            let cur = match agg {
                BasicValueEnum::StructValue(s) => s,
                _ => return Err("struct return: not a struct".to_string()),
            };
            agg = Self::map(self.builder.build_insert_value(cur, *v, i as u32, ""))?
                .as_basic_value_enum();
        }
        Self::map(self.builder.build_return(Some(&agg)))?;
        Ok(())
    }

    fn enter_block(&mut self, bt: &BlockType) -> TxResult<()> {
        let (params, results) = self.resolve_blocktype(bt)?;
        if self.unreachable {
            let base = self.stack.len();
            let body = self.append_bb("block.body");
            let merge = self.append_bb("block.merge");
            self.position(body);
            for p in &params {
                let z = self.zero_of(p);
                self.push(z);
            }
            self.frames.push(Frame {
                kind: FrameKind::Block,
                params,
                results,
                branch_bb: merge,
                merge_bb: Some(merge),
                else_bb: None,
                had_else: false,
                dead_entered: true,
                base_height: base,
                if_params: vec![],
                merge_preds: vec![],
                loop_phis: vec![],
                eh: None,
            });
            return Ok(());
        }
        let vals = self.pop_n(params.len())?;
        let base = self.stack.len();
        let body = self.append_bb("block.body");
        let merge = self.append_bb("block.merge");
        Self::map(self.builder.build_unconditional_branch(body))?;
        self.position(body);
        self.stack.extend(vals);
        self.frames.push(Frame {
            kind: FrameKind::Block,
            params,
            results,
            branch_bb: merge,
            merge_bb: Some(merge),
            else_bb: None,
            had_else: false,
            dead_entered: false,
            base_height: base,
            if_params: vec![],
            merge_preds: vec![],
            loop_phis: vec![],
            eh: None,
        });
        Ok(())
    }

    fn enter_loop(&mut self, bt: &BlockType) -> TxResult<()> {
        let (params, results) = self.resolve_blocktype(bt)?;
        if self.unreachable {
            let base = self.stack.len();
            let header = self.append_bb("loop.header");
            let exit = self.append_bb("loop.exit");
            self.position(header);
            for p in &params {
                let z = self.zero_of(p);
                self.push(z);
            }
            self.frames.push(Frame {
                kind: FrameKind::Loop,
                params,
                results,
                branch_bb: header,
                merge_bb: Some(exit),
                else_bb: None,
                had_else: false,
                dead_entered: true,
                base_height: base,
                if_params: vec![],
                merge_preds: vec![],
                loop_phis: vec![],
                eh: None,
            });
            return Ok(());
        }
        let vals = self.pop_n(params.len())?;
        let base = self.stack.len();
        let pre = self.cur_bb()?;
        let header = self.append_bb("loop.header");
        let exit = self.append_bb("loop.exit");
        Self::map(self.builder.build_unconditional_branch(header))?;
        self.position(header);
        let mut phis = Vec::with_capacity(params.len());
        for (i, p) in params.iter().enumerate() {
            let phi = Self::map(self.builder.build_phi(self.ty(p), "loop.param"))?;
            phi.add_incoming(&[(&vals[i], pre)]);
            self.push(phi.as_basic_value());
            phis.push(phi);
        }
        self.frames.push(Frame {
            kind: FrameKind::Loop,
            params,
            results,
            branch_bb: header,
            merge_bb: Some(exit),
            else_bb: None,
            had_else: false,
            dead_entered: false,
            base_height: base,
            if_params: vec![],
            merge_preds: vec![],
            loop_phis: phis,
            eh: None,
        });
        Ok(())
    }

    fn enter_if(&mut self, bt: &BlockType) -> TxResult<()> {
        let (params, results) = self.resolve_blocktype(bt)?;
        if self.unreachable {
            let base = self.stack.len();
            let then_bb = self.append_bb("if.then");
            let else_bb = self.append_bb("if.else");
            let merge = self.append_bb("if.merge");
            self.position(then_bb);
            let zeros: Vec<BasicValueEnum<'ctx>> = params.iter().map(|p| self.zero_of(p)).collect();
            self.stack.extend(zeros.iter().copied());
            self.frames.push(Frame {
                kind: FrameKind::If,
                params,
                results,
                branch_bb: merge,
                merge_bb: Some(merge),
                else_bb: Some(else_bb),
                had_else: false,
                dead_entered: true,
                base_height: base,
                if_params: zeros,
                merge_preds: vec![],
                loop_phis: vec![],
                eh: None,
            });
            return Ok(());
        }
        let cond = self.pop_int()?;
        let cond1 = Self::map(self.builder.build_int_compare(
            IntPredicate::NE,
            cond,
            self.ctx.i32_type().const_zero(),
            "if.cond",
        ))?;
        let vals = self.pop_n(params.len())?;
        let base = self.stack.len();
        let then_bb = self.append_bb("if.then");
        let else_bb = self.append_bb("if.else");
        let merge = self.append_bb("if.merge");
        Self::map(
            self.builder
                .build_conditional_branch(cond1, then_bb, else_bb),
        )?;
        self.position(then_bb);
        self.stack.extend(vals.iter().copied());
        self.frames.push(Frame {
            kind: FrameKind::If,
            params,
            results,
            branch_bb: merge,
            merge_bb: Some(merge),
            else_bb: Some(else_bb),
            had_else: false,
            dead_entered: false,
            base_height: base,
            if_params: vals,
            merge_preds: vec![],
            loop_phis: vec![],
            eh: None,
        });
        Ok(())
    }

    // ---- Milestone 8 EH: setjmp/longjmp handler stack ----
    // Runtime shape (see emit.rs): `weblox_eh_head` is a linked
    // stack of handler nodes { prev, jmpbuf } registered by
    // try_table entries; `weblox_eh_current` holds the in-flight
    // exnref { tag, nargs, 16-byte slots }. A throw publishes the
    // exnref and longjmps to the head node; each landing block
    // (in the try_table's own function) either matches a catch
    // (restore snapshot prefix below the target + tag operands,
    // branch) or pops itself and longjmps outward. Every
    // structured exit from a try region pops its node (and frees
    // its snapshot): fall-through, br, br_if/br_table (via
    // per-target trampolines), and return.

    fn value_type(v: &BasicValueEnum<'ctx>) -> BasicTypeEnum<'ctx> {
        match v {
            BasicValueEnum::IntValue(x) => x.get_type().into(),
            BasicValueEnum::FloatValue(x) => x.get_type().into(),
            BasicValueEnum::PointerValue(x) => x.get_type().into(),
            BasicValueEnum::VectorValue(x) => x.get_type().into(),
            BasicValueEnum::StructValue(x) => x.get_type().into(),
            BasicValueEnum::ArrayValue(x) => x.get_type().into(),
            BasicValueEnum::ScalableVectorValue(x) => x.get_type().into(),
        }
    }

    fn gep_i8(&mut self, base: PointerValue<'ctx>, off: u64) -> TxResult<PointerValue<'ctx>> {
        let idx = self.ctx.i64_type().const_int(off, false);
        Self::map(unsafe {
            self.builder
                .build_in_bounds_gep(self.ctx.i8_type(), base, &[idx], "eh.gep")
        })
    }

    fn call_fn(
        &mut self,
        f: FunctionValue<'ctx>,
        args: &[BasicValueEnum<'ctx>],
    ) -> TxResult<inkwell::values::CallSiteValue<'ctx>> {
        let meta: Vec<inkwell::values::BasicMetadataValueEnum<'ctx>> =
            args.iter().map(|a| (*a).into()).collect();
        Self::map(self.builder.build_call(f, &meta, ""))
    }

    /// `llvm.trap` + `unreachable` in the current block.
    fn trap_now(&mut self) -> TxResult<()> {
        let trap = Intrinsic::find("llvm.trap")
            .ok_or_else(|| "unknown intrinsic llvm.trap".to_string())?;
        let decl = trap
            .get_declaration(self.module, &[])
            .ok_or_else(|| "cannot declare llvm.trap".to_string())?;
        Self::map(self.builder.build_call(decl, &[], ""))?;
        Self::map(self.builder.build_unreachable())?;
        Ok(())
    }

    fn eh_ctx(&self) -> TxResult<EhCtx<'ctx>> {
        self.eh
            .clone()
            .ok_or_else(|| "EH operator without EH context (no tags?)".to_string())
    }

    fn eh_head_load(&mut self) -> TxResult<PointerValue<'ctx>> {
        let eh = self.eh_ctx()?;
        let v = Self::map(self.builder.build_load(
            self.ctx.ptr_type(addr0()),
            eh.head.as_pointer_value(),
            "eh.head",
        ))?;
        Ok(v.into_pointer_value())
    }

    fn eh_head_store(&mut self, v: PointerValue<'ctx>) -> TxResult<()> {
        let eh = self.eh_ctx()?;
        Self::map(
            self.builder
                .build_store(eh.head.as_pointer_value(), v.as_basic_value_enum()),
        )?;
        Ok(())
    }

    fn eh_node_field(
        &mut self,
        node: PointerValue<'ctx>,
        idx: u32,
    ) -> TxResult<PointerValue<'ctx>> {
        let eh = self.eh_ctx()?;
        Self::map(
            self.builder
                .build_struct_gep(eh.node_ty, node, idx, "eh.node"),
        )
    }

    fn eh_load_ptr(&mut self, ptr: PointerValue<'ctx>) -> TxResult<PointerValue<'ctx>> {
        let v = Self::map(
            self.builder
                .build_load(self.ctx.ptr_type(addr0()), ptr, "eh.load"),
        )?;
        Ok(v.into_pointer_value())
    }

    /// Load a site's snapshot pointer (node field 2; null when
    /// no catch target needs a prefix restore — free(null) is a
    /// no-op, so pops stay unconditional).
    fn eh_snap_load(&mut self, node: PointerValue<'ctx>) -> TxResult<PointerValue<'ctx>> {
        let snapf = self.eh_node_field(node, 2)?;
        self.eh_load_ptr(snapf)
    }

    /// Pop one handler registration: head = node.prev, free the
    /// snapshot. Sites must pop innermost-first (stack order).
    fn eh_pop_site(&mut self, site: &EhSite<'ctx>) -> TxResult<()> {
        let eh = self.eh_ctx()?;
        let prevf = self.eh_node_field(site.node, 0)?;
        let prev = self.eh_load_ptr(prevf)?;
        self.eh_head_store(prev)?;
        let snap = self.eh_snap_load(site.node)?;
        self.call_fn(eh.free, &[snap.as_basic_value_enum()])?;
        Ok(())
    }

    /// Handler sites exited by branching to frame `target_idx`
    /// (innermost first): every try_table frame at or above the
    /// target. Branching to a loop header keeps tries *below*
    /// the loop (none — the loop frame itself is never a try).
    fn eh_exits(&self, target_idx: usize) -> Vec<EhSite<'ctx>> {
        let start = target_idx.min(self.frames.len());
        self.frames[start..]
            .iter()
            .rev()
            .filter_map(|f| f.eh.clone())
            .collect()
    }

    fn eh_pop_exits(&mut self, target_idx: usize) -> TxResult<()> {
        for site in self.eh_exits(target_idx) {
            self.eh_pop_site(&site)?;
        }
        Ok(())
    }

    fn enter_try_table(&mut self, tt: &WasmTryTable) -> TxResult<()> {
        let eh = self.eh_ctx()?;
        // A catch-less try_table can never intercept anything:
        // it is a plain block (also saves a handler registration
        // and its dispatch chain per such site).
        if tt.catches.is_empty() {
            return self.enter_block(&tt.ty);
        }
        let (params, results) = self.resolve_blocktype(&tt.ty)?;
        if self.unreachable {
            let base = self.stack.len();
            let body = self.append_bb("try.body");
            let merge = self.append_bb("try.merge");
            self.position(body);
            for p in &params {
                let z = self.zero_of(p);
                self.push(z);
            }
            self.frames.push(Frame {
                kind: FrameKind::TryTable,
                params,
                results,
                branch_bb: merge,
                merge_bb: Some(merge),
                else_bb: None,
                had_else: false,
                dead_entered: true,
                base_height: base,
                if_params: vec![],
                merge_preds: vec![],
                loop_phis: vec![],
                eh: None,
            });
            return Ok(());
        }
        if self.stack.len() < params.len() {
            return Err("operand stack underflow at try_table".to_string());
        }
        let base = self.stack.len() - params.len();
        // Catch label depths count enclosing blocks only (the
        // try_table itself is not counted — measured): target
        // frame index = (index the try frame will occupy) - 1 - depth.
        let try_idx = self.frames.len();
        let mut catches: Vec<EhCatch> = Vec::with_capacity(tt.catches.len());
        for c in &tt.catches {
            let (kind, label) = match c {
                Catch::One { tag, label } => (EhCatchKind::One(*tag), *label),
                Catch::OneRef { tag, label } => (EhCatchKind::OneRef(*tag), *label),
                Catch::All { label } => (EhCatchKind::All, *label),
                Catch::AllRef { label } => (EhCatchKind::AllRef, *label),
            };
            if label as usize >= try_idx {
                return Err(format!("catch label depth {label} out of range"));
            }
            catches.push(EhCatch {
                kind,
                target: try_idx - 1 - label as usize,
            });
        }
        // The snapshot only needs the prefix below the deepest
        // catch target (tag operands come from the exn object;
        // values between that prefix and the try base are
        // discarded by the catch transfer). When every target
        // base is 0 there is nothing to snapshot — skip the
        // malloc/spill entirely (snap stays null; free(null) ok).
        let max_needed = catches
            .iter()
            .map(|c| self.frames[c.target].base_height)
            .max()
            .unwrap_or(0);
        let entry_tys: Vec<BasicTypeEnum<'ctx>> = self.stack[..max_needed]
            .iter()
            .map(Self::value_type)
            .collect();
        let node = *self
            .eh_allocas
            .get(self.eh_next)
            .ok_or_else(|| "eh alloca exhausted (pre-scan miscount)".to_string())?;
        self.eh_next += 1;
        let snapf = self.eh_node_field(node, 2)?;
        if max_needed > 0 {
            let snap_call = self.call_fn(
                eh.malloc,
                &[self
                    .ctx
                    .i64_type()
                    .const_int((max_needed as u64) * 16, false)
                    .as_basic_value_enum()],
            )?;
            let snap = match snap_call.try_as_basic_value() {
                ValueKind::Basic(BasicValueEnum::PointerValue(p)) => p,
                _ => return Err("malloc did not return a pointer".to_string()),
            };
            Self::map(self.builder.build_store(snapf, snap.as_basic_value_enum()))?;
            let stack_snapshot: Vec<BasicValueEnum<'ctx>> = self.stack[..max_needed].to_vec();
            for (i, v) in stack_snapshot.iter().enumerate() {
                let slot = self.gep_i8(snap, (i as u64) * 16)?;
                Self::map(self.builder.build_store(slot, *v))?;
            }
        } else {
            Self::map(
                self.builder.build_store(
                    snapf,
                    self.ctx
                        .ptr_type(addr0())
                        .const_null()
                        .as_basic_value_enum(),
                ),
            )?;
        }
        // Register the handler node, then setjmp. The jmp_buf is
        // node field 1 inline, so its address is just the gep.
        let prev = self.eh_head_load()?;
        let prevf = self.eh_node_field(node, 0)?;
        Self::map(self.builder.build_store(prevf, prev.as_basic_value_enum()))?;
        self.eh_head_store(node)?;
        let jbf = self.eh_node_field(node, 1)?;
        let sj = self.call_fn(eh.setjmp, &[jbf.as_basic_value_enum()])?;
        let res = match sj.try_as_basic_value() {
            ValueKind::Basic(BasicValueEnum::IntValue(v)) => v,
            _ => return Err("setjmp did not return i32".to_string()),
        };
        let cond = Self::map(self.builder.build_int_compare(
            IntPredicate::NE,
            res,
            self.ctx.i32_type().const_zero(),
            "eh.setjmp",
        ))?;
        let body = self.append_bb("try.body");
        let merge = self.append_bb("try.merge");
        // First clause catch_all(_ref) matches unconditionally:
        // setjmp lands straight in its landing block (no dispatch
        // test, no nomatch chain — the common pinned shape).
        let first_all = matches!(catches[0].kind, EhCatchKind::All | EhCatchKind::AllRef);
        let (dispatch_bb, first_land) = if first_all {
            (None, Some(self.append_bb("eh.land")))
        } else {
            (Some(self.append_bb("eh.dispatch")), None)
        };
        let taken = first_land.or(dispatch_bb).expect("eh taken edge");
        Self::map(self.builder.build_conditional_branch(cond, taken, body))?;
        self.position(body);
        let site = EhSite {
            node,
            dispatch_bb,
            first_land,
            entry_tys,
            catches,
        };
        self.frames.push(Frame {
            kind: FrameKind::TryTable,
            params,
            results,
            branch_bb: merge,
            merge_bb: Some(merge),
            else_bb: None,
            had_else: false,
            dead_entered: false,
            base_height: base,
            if_params: vec![],
            merge_preds: vec![],
            loop_phis: vec![],
            eh: Some(site),
        });
        Ok(())
    }

    /// Emit one landing block's body (builder already positioned
    /// there): pop this registration, restore the snapshot prefix
    /// below the target, push tag operands (+ exnref for *_ref
    /// clauses), free the snapshot, and branch to the target.
    /// `exn` is needed only for payload loads / ref delivery.
    fn eh_emit_landing(
        &mut self,
        site: &EhSite<'ctx>,
        c: &EhCatch,
        exn: Option<PointerValue<'ctx>>,
    ) -> TxResult<()> {
        let eh = self.eh_ctx()?;
        // Pop this registration before branching out: throws in
        // the target's continuation belong to outer handlers.
        let prevf = self.eh_node_field(site.node, 0)?;
        let prev = self.eh_load_ptr(prevf)?;
        self.eh_head_store(prev)?;
        let snap = self.eh_snap_load(site.node)?;
        // Restore the snapshot prefix below the target frame;
        // below-try values between target base and try base are
        // discarded (oracle: catch delivers only the tag operands
        // onto the target's base stack).
        let target_base = self.frames[c.target].base_height;
        let mut restored: Vec<BasicValueEnum<'ctx>> = Vec::with_capacity(target_base);
        for (j, ty) in site.entry_tys.iter().enumerate().take(target_base) {
            let slot = self.gep_i8(snap, (j as u64) * 16)?;
            let v = Self::map(self.builder.build_load(*ty, slot, "eh.restore"))?;
            restored.push(v);
        }
        self.stack = restored;
        let tag = match c.kind {
            EhCatchKind::One(t) | EhCatchKind::OneRef(t) => Some(t),
            _ => None,
        };
        if let Some(tag) = tag {
            let exn = exn.ok_or_else(|| "tag payload without exnref".to_string())?;
            let type_idx = *self
                .plan
                .tags
                .get(tag as usize)
                .ok_or_else(|| format!("catch tag {tag} out of range"))?;
            let sig = self.plan.sig_of_type(type_idx).map_err(|e| e.to_string())?;
            for (k, ty) in sig.params.iter().enumerate() {
                let slot = self.gep_i8(exn, 8 + (k as u64) * 16)?;
                let v = Self::map(self.builder.build_load(self.ty(ty), slot, "eh.payload"))?;
                self.push(v);
            }
        }
        if matches!(c.kind, EhCatchKind::OneRef(_) | EhCatchKind::AllRef) {
            let exn = exn.ok_or_else(|| "catch_ref without exnref".to_string())?;
            self.push(exn.as_basic_value_enum());
        }
        self.call_fn(eh.free, &[snap.as_basic_value_enum()])?;
        let target = self.record_branch(c.target)?;
        Self::map(self.builder.build_unconditional_branch(target))?;
        Ok(())
    }

    fn eh_load_current(&mut self) -> TxResult<PointerValue<'ctx>> {
        let eh = self.eh_ctx()?;
        let v = Self::map(self.builder.build_load(
            self.ctx.ptr_type(addr0()),
            eh.current.as_pointer_value(),
            "eh.exn",
        ))?;
        Ok(v.into_pointer_value())
    }

    /// Emit the landing (dispatch) blocks for one try_table site.
    /// Called from `handle_end` with translator state
    /// saved/restored around it; the try frame is already popped,
    /// so catch targets are still valid frame indices. Sites
    /// whose first clause is catch_all(_ref) emit only the single
    /// landing block setjmp targets; chains ending in an
    /// catch_all(_ref) clause emit no nomatch path (it is
    /// unreachable by construction).
    fn emit_eh_dispatch(&mut self, site: &EhSite<'ctx>) -> TxResult<()> {
        let eh = self.eh_ctx()?;
        let saved_stack = self.stack.clone();
        let saved_cur = self.cur;
        let saved_unreach = self.unreachable;
        if let Some(land) = site.first_land {
            let c = &site.catches[0];
            self.position(land);
            let exn = if matches!(c.kind, EhCatchKind::AllRef) {
                Some(self.eh_load_current()?)
            } else {
                None
            };
            self.eh_emit_landing(site, c, exn)?;
            self.stack = saved_stack;
            self.unreachable = saved_unreach;
            if let Some(bb) = saved_cur {
                self.position(bb);
            }
            return Ok(());
        }
        let dispatch_bb = site.dispatch_bb.expect("eh dispatch block");
        self.position(dispatch_bb);
        let exn = self.eh_load_current()?;
        let tagp = self.gep_i8(exn, 0)?;
        let tagv = Self::map(self.builder.build_load(self.ctx.i32_type(), tagp, "eh.tag"))?
            .into_int_value();
        let has_all = site
            .catches
            .iter()
            .any(|c| matches!(c.kind, EhCatchKind::All | EhCatchKind::AllRef));
        let nomatch_bb = if has_all {
            None
        } else {
            Some(self.append_bb("eh.nomatch"))
        };
        let mut matched_always = false;
        for (i, c) in site.catches.iter().enumerate() {
            let land_bb = self.append_bb("eh.land");
            match c.kind {
                EhCatchKind::One(tag) | EhCatchKind::OneRef(tag) => {
                    let next_bb = if i + 1 < site.catches.len() {
                        self.append_bb("eh.test")
                    } else {
                        nomatch_bb.expect("nomatch when no catch_all clause")
                    };
                    let eq = Self::map(self.builder.build_int_compare(
                        IntPredicate::EQ,
                        tagv,
                        self.ctx.i32_type().const_int(tag as u64, false),
                        "eh.match",
                    ))?;
                    Self::map(self.builder.build_conditional_branch(eq, land_bb, next_bb))?;
                    self.position(land_bb);
                    self.eh_emit_landing(site, c, Some(exn))?;
                    self.position(next_bb);
                }
                EhCatchKind::All | EhCatchKind::AllRef => {
                    Self::map(self.builder.build_unconditional_branch(land_bb))?;
                    self.position(land_bb);
                    self.eh_emit_landing(site, c, Some(exn))?;
                    matched_always = true;
                    break;
                }
            }
        }
        if !matched_always {
            // No clause matched: pop, free, and longjmp outward
            // (or trap when the handler stack empties — uncaught).
            let nomatch_bb = nomatch_bb.expect("nomatch emitted when no catch_all");
            self.position(nomatch_bb);
            let prevf = self.eh_node_field(site.node, 0)?;
            let prev = self.eh_load_ptr(prevf)?;
            self.eh_head_store(prev)?;
            let snap = self.eh_snap_load(site.node)?;
            self.call_fn(eh.free, &[snap.as_basic_value_enum()])?;
            let head2 = self.eh_head_load()?;
            let is_null = Self::map(self.builder.build_is_null(head2, ""))?;
            let trap_bb = self.append_bb("eh.uncaught");
            let lj_bb = self.append_bb("eh.rerun");
            Self::map(
                self.builder
                    .build_conditional_branch(is_null, trap_bb, lj_bb),
            )?;
            self.position(trap_bb);
            self.trap_now()?;
            self.position(lj_bb);
            // Field 1 is the jmp_buf array inline: its address is
            // the longjmp target (no pointer load).
            let jb = self.eh_node_field(head2, 1)?;
            self.call_fn(
                eh.longjmp,
                &[
                    jb.as_basic_value_enum(),
                    self.ctx
                        .i32_type()
                        .const_int(1, false)
                        .as_basic_value_enum(),
                ],
            )?;
            Self::map(self.builder.build_unreachable())?;
        }
        // Restore translator state (dispatch blocks are already
        // terminated; the fall-through path continues untouched).
        self.stack = saved_stack;
        self.unreachable = saved_unreach;
        if let Some(bb) = saved_cur {
            self.position(bb);
        }
        Ok(())
    }

    /// Shared throw tail: longjmp to the head handler (or trap
    /// when the stack is empty — the exnref escapes to the host).
    /// Marks the current path unreachable like `br`. The
    /// in-flight exnref is in `weblox_eh_current` (caller sets).
    fn eh_throw_current(&mut self) -> TxResult<()> {
        let eh = self.eh_ctx()?;
        let head = self.eh_head_load()?;
        let is_null = Self::map(self.builder.build_is_null(head, ""))?;
        let trap_bb = self.append_bb("eh.uncaught");
        let lj_bb = self.append_bb("eh.longjmp");
        Self::map(
            self.builder
                .build_conditional_branch(is_null, trap_bb, lj_bb),
        )?;
        self.position(trap_bb);
        self.trap_now()?;
        self.position(lj_bb);
        // Field 1 is the jmp_buf array inline: address, not load.
        let jb = self.eh_node_field(head, 1)?;
        self.call_fn(
            eh.longjmp,
            &[
                jb.as_basic_value_enum(),
                self.ctx
                    .i32_type()
                    .const_int(1, false)
                    .as_basic_value_enum(),
            ],
        )?;
        Self::map(self.builder.build_unreachable())?;
        let base = self.frames.last().map(|f| f.base_height).unwrap_or(0);
        self.stack.truncate(base);
        self.unreachable = true;
        Ok(())
    }

    fn do_throw(&mut self, tag_index: u32) -> TxResult<()> {
        let eh = self.eh_ctx()?;
        let type_idx = *self
            .plan
            .tags
            .get(tag_index as usize)
            .ok_or_else(|| format!("throw tag {tag_index} out of range"))?;
        let sig = self
            .plan
            .sig_of_type(type_idx)
            .map_err(|e| e.to_string())?
            .clone();
        if sig.params.len() as u32 > eh.exn_slots {
            return Err("throw tag wider than exnref slots".to_string());
        }
        let args = self.pop_n(sig.params.len())?;
        let size = 8 + 16 * eh.exn_slots.max(1) as u64;
        let call = self.call_fn(
            eh.malloc,
            &[self
                .ctx
                .i64_type()
                .const_int(size, false)
                .as_basic_value_enum()],
        )?;
        let obj = match call.try_as_basic_value() {
            ValueKind::Basic(BasicValueEnum::PointerValue(p)) => p,
            _ => return Err("malloc did not return a pointer".to_string()),
        };
        let tagp = self.gep_i8(obj, 0)?;
        Self::map(
            self.builder.build_store(
                tagp,
                self.ctx
                    .i32_type()
                    .const_int(tag_index as u64, false)
                    .as_basic_value_enum(),
            ),
        )?;
        let np = self.gep_i8(obj, 4)?;
        Self::map(
            self.builder.build_store(
                np,
                self.ctx
                    .i32_type()
                    .const_int(args.len() as u64, false)
                    .as_basic_value_enum(),
            ),
        )?;
        for (k, v) in args.iter().enumerate() {
            let slot = self.gep_i8(obj, 8 + (k as u64) * 16)?;
            Self::map(self.builder.build_store(slot, *v))?;
        }
        Self::map(
            self.builder
                .build_store(eh.current.as_pointer_value(), obj.as_basic_value_enum()),
        )?;
        self.eh_throw_current()
    }

    fn do_throw_ref(&mut self) -> TxResult<()> {
        let eh = self.eh_ctx()?;
        let v = self.pop_val()?;
        let p = match v {
            BasicValueEnum::PointerValue(p) => p,
            _ => return Err("throw_ref on non-pointer".to_string()),
        };
        // Null exnref traps (and is not catchable — oracle).
        let is_null = Self::map(self.builder.build_is_null(p, ""))?;
        let trap_bb = self.append_bb("throw_ref.trap");
        let ok_bb = self.append_bb("throw_ref.ok");
        Self::map(
            self.builder
                .build_conditional_branch(is_null, trap_bb, ok_bb),
        )?;
        self.position(trap_bb);
        self.trap_now()?;
        self.position(ok_bb);
        Self::map(
            self.builder
                .build_store(eh.current.as_pointer_value(), p.as_basic_value_enum()),
        )?;
        self.eh_throw_current()
    }

    fn handle_else(&mut self) -> TxResult<()> {
        let fi = self.frames.len() - 1;
        let (else_bb, merge_bb, base, if_params, results, dead_entered, kind, had_else) = {
            let f = self
                .frames
                .get(fi)
                .ok_or_else(|| "else without frame".to_string())?;
            (
                f.else_bb,
                f.merge_bb,
                f.base_height,
                f.if_params.clone(),
                f.results.clone(),
                f.dead_entered,
                f.kind,
                f.had_else,
            )
        };
        if kind != FrameKind::If || had_else {
            return Err("else without matching if".to_string());
        }
        let else_bb = else_bb.ok_or_else(|| "if frame without else block".to_string())?;
        let merge_bb = merge_bb.ok_or_else(|| "if frame without merge block".to_string())?;
        if dead_entered {
            self.position(else_bb);
            Self::map(self.builder.build_unreachable())?;
            self.stack.truncate(base);
            self.stack.extend(if_params.iter().copied());
            // still unreachable
        } else {
            if !self.unreachable {
                let vals = self.peek_n(results.len())?;
                let from = self.cur_bb()?;
                self.frames[fi].merge_preds.push((from, vals));
                Self::map(self.builder.build_unconditional_branch(merge_bb))?;
            }
            self.position(else_bb);
            self.stack.truncate(base);
            self.stack.extend(if_params.iter().copied());
            self.unreachable = false;
        }
        self.frames[fi].had_else = true;
        Ok(())
    }

    fn handle_end(&mut self) -> TxResult<()> {
        let frame = self
            .frames
            .pop()
            .ok_or_else(|| "end without frame".to_string())?;
        match frame.kind {
            FrameKind::Loop => {
                let merge = frame
                    .merge_bb
                    .ok_or_else(|| "loop without exit block".to_string())?;
                let fallthrough = if !self.unreachable && !frame.dead_entered {
                    let vals = self.peek_n(frame.results.len())?;
                    Self::map(self.builder.build_unconditional_branch(merge))?;
                    Some(vals)
                } else {
                    None
                };
                self.position(merge);
                self.stack.truncate(frame.base_height);
                match fallthrough {
                    Some(vals) => {
                        self.unreachable = false;
                        self.stack.extend(vals);
                    }
                    None => {
                        Self::map(self.builder.build_unreachable())?;
                        self.unreachable = true;
                        for r in &frame.results {
                            let z = self.zero_of(r);
                            self.stack.push(z);
                        }
                    }
                }
            }
            FrameKind::Block | FrameKind::TryTable | FrameKind::Function => {
                let merge = frame
                    .merge_bb
                    .ok_or_else(|| "block without merge block".to_string())?;
                let eh_site = frame.eh.clone();
                let mut preds = frame.merge_preds;
                if !self.unreachable && !frame.dead_entered {
                    // Fall-through exits the try region: pop its
                    // handler before branching to the merge.
                    if let Some(site) = &eh_site {
                        self.eh_pop_site(site)?;
                    }
                    let vals = self.peek_n(frame.results.len())?;
                    let from = self.cur_bb()?;
                    preds.push((from, vals));
                    Self::map(self.builder.build_unconditional_branch(merge))?;
                }
                // Landing blocks exist even when the fall-through
                // is dead (exceptions can still land here).
                if let Some(site) = &eh_site {
                    self.emit_eh_dispatch(site)?;
                }
                self.position(merge);
                if preds.is_empty() {
                    Self::map(self.builder.build_unreachable())?;
                    self.unreachable = true;
                    self.stack.truncate(frame.base_height);
                    for r in &frame.results {
                        let z = self.zero_of(r);
                        self.stack.push(z);
                    }
                } else {
                    let vals = self.resolve_merge(&preds, &frame.results)?;
                    self.unreachable = false;
                    if frame.kind == FrameKind::Function {
                        self.build_return_vals(vals)?;
                    } else {
                        self.stack.truncate(frame.base_height);
                        self.stack.extend(vals);
                    }
                }
            }
            FrameKind::If => {
                let merge = frame
                    .merge_bb
                    .ok_or_else(|| "if without merge block".to_string())?;
                let mut preds = frame.merge_preds;
                if frame.had_else {
                    if !self.unreachable && !frame.dead_entered {
                        let vals = self.peek_n(frame.results.len())?;
                        let from = self.cur_bb()?;
                        preds.push((from, vals));
                        Self::map(self.builder.build_unconditional_branch(merge))?;
                    }
                } else if !frame.dead_entered {
                    // Then fall-through (if reachable) is a merge
                    // predecessor too...
                    if !self.unreachable {
                        let vals = self.peek_n(frame.results.len())?;
                        let from = self.cur_bb()?;
                        preds.push((from, vals));
                        Self::map(self.builder.build_unconditional_branch(merge))?;
                    }
                    // ...and the skipped-then path reaches the merge
                    // with the if's param values.
                    let else_bb = frame
                        .else_bb
                        .ok_or_else(|| "if without else block".to_string())?;
                    self.position(else_bb);
                    Self::map(self.builder.build_unconditional_branch(merge))?;
                    preds.push((else_bb, frame.if_params.clone()));
                }
                self.position(merge);
                if preds.is_empty() {
                    Self::map(self.builder.build_unreachable())?;
                    self.unreachable = true;
                    self.stack.truncate(frame.base_height);
                    for r in &frame.results {
                        let z = self.zero_of(r);
                        self.stack.push(z);
                    }
                } else {
                    let vals = self.resolve_merge(&preds, &frame.results)?;
                    self.unreachable = false;
                    self.stack.truncate(frame.base_height);
                    self.stack.extend(vals);
                }
            }
        }
        Ok(())
    }

    fn intrinsic(
        &mut self,
        name: &str,
        ty: BasicTypeEnum<'ctx>,
        args: &[BasicValueEnum<'ctx>],
    ) -> TxResult<BasicValueEnum<'ctx>> {
        let intr = Intrinsic::find(name).ok_or_else(|| format!("unknown LLVM intrinsic {name}"))?;
        let decl = intr
            .get_declaration(self.module, &[ty])
            .ok_or_else(|| format!("cannot declare intrinsic {name}"))?;
        let meta: Vec<inkwell::values::BasicMetadataValueEnum<'ctx>> =
            args.iter().map(|a| (*a).into()).collect();
        let call = Self::map(self.builder.build_call(decl, &meta, ""))?;
        match call.try_as_basic_value() {
            ValueKind::Basic(v) => Ok(v),
            ValueKind::Instruction(_) => Err(format!("intrinsic {name} returned void")),
        }
    }

    /// Intrinsic overloaded on (result type, argument type) —
    /// `llvm.fptosi.sat.<arg>.<result>` for vectors (milestone 5).
    fn intrinsic2(
        &mut self,
        name: &str,
        result_ty: BasicTypeEnum<'ctx>,
        arg_ty: BasicTypeEnum<'ctx>,
        arg: BasicValueEnum<'ctx>,
    ) -> TxResult<BasicValueEnum<'ctx>> {
        let intr = Intrinsic::find(name).ok_or_else(|| format!("unknown LLVM intrinsic {name}"))?;
        let decl = intr
            .get_declaration(self.module, &[result_ty, arg_ty])
            .ok_or_else(|| format!("cannot declare intrinsic {name}"))?;
        let call = Self::map(self.builder.build_call(decl, &[arg.into()], ""))?;
        match call.try_as_basic_value() {
            ValueKind::Basic(v) => Ok(v),
            ValueKind::Instruction(_) => Err(format!("intrinsic {name} returned void")),
        }
    }

    fn ty_suffix(ty: &BasicTypeEnum<'ctx>) -> TxResult<String> {
        Ok(match ty {
            BasicTypeEnum::IntType(t) => format!("i{}", t.get_bit_width()),
            BasicTypeEnum::FloatType(t) => {
                if *t == t.get_context().f32_type() {
                    "f32".to_string()
                } else {
                    "f64".to_string()
                }
            }
            BasicTypeEnum::VectorType(t) => {
                let n = t.get_size();
                match t.get_element_type() {
                    BasicTypeEnum::IntType(e) => format!("v{}i{}", n, e.get_bit_width()),
                    BasicTypeEnum::FloatType(e) => {
                        if e == e.get_context().f32_type() {
                            format!("v{n}f32")
                        } else {
                            format!("v{n}f64")
                        }
                    }
                    _ => return Err("vector intrinsic on unsupported element".to_string()),
                }
            }
            _ => return Err("intrinsic on unsupported type".to_string()),
        })
    }

    fn push_zext_i32(&mut self, v: IntValue<'ctx>) -> TxResult<()> {
        let out = Self::map(self.builder.build_int_z_extend(v, self.ctx.i32_type(), ""))?;
        self.push(out.as_basic_value_enum());
        Ok(())
    }

    fn push_int_cmp(&mut self, pred: IntPredicate) -> TxResult<()> {
        let rhs = self.pop_int()?;
        let lhs = self.pop_int()?;
        let c = Self::map(self.builder.build_int_compare(pred, lhs, rhs, ""))?;
        self.push_zext_i32(c)
    }

    fn push_float_cmp(&mut self, pred: FloatPredicate) -> TxResult<()> {
        let rhs = self.pop_float()?;
        let lhs = self.pop_float()?;
        let c = Self::map(self.builder.build_float_compare(pred, lhs, rhs, ""))?;
        self.push_zext_i32(c)
    }

    fn mask_shift(&mut self, v: IntValue<'ctx>, bits: u32) -> TxResult<IntValue<'ctx>> {
        Self::map(
            self.builder
                .build_and(v, v.get_type().const_int((bits - 1) as u64, false), ""),
        )
    }

    fn push_int_binop(&mut self, op: IntBin) -> TxResult<()> {
        let mut rhs = self.pop_int()?;
        let lhs = self.pop_int()?;
        let bits = lhs.get_type().get_bit_width();
        // Wasm traps on division/remainder by zero (and on
        // signed-division overflow INT_MIN / -1); bare LLVM
        // div/rem lower those cases to poison, which the x86
        // backend materialises as a hardware #DE (SIGFPE —
        // measured 2026-12-11 in the pinned module at O2:
        // f14852 rem_u by a zero field on the GL-failure path;
        // the O0 build took a different interleaving and
        // survived). Guard explicitly with a trap branch.
        // RemS of INT_MIN by -1 is 0 in wasm (no trap) but
        // poison in LLVM: substitute rhs := 1 in that case so
        // the result is the wasm-correct 0.
        if matches!(op, IntBin::DivS | IntBin::DivU | IntBin::RemS | IntBin::RemU) {
            let ty = lhs.get_type();
            let nonzero = Self::map(self.builder.build_int_compare(
                IntPredicate::NE,
                rhs,
                ty.const_zero(),
                "",
            ))?;
            let mut ok = nonzero;
            if matches!(op, IntBin::DivS | IntBin::RemS) {
                let int_min = ty.const_int(1u64 << (bits - 1), false);
                let neg_one = ty.const_all_ones();
                let is_min = Self::map(
                    self.builder
                        .build_int_compare(IntPredicate::EQ, lhs, int_min, ""),
                )?;
                let is_neg1 = Self::map(
                    self.builder
                        .build_int_compare(IntPredicate::EQ, rhs, neg_one, ""),
                )?;
                let bad = Self::map(self.builder.build_and(is_min, is_neg1, ""))?;
                if matches!(op, IntBin::DivS) {
                    let not_bad = Self::map(self.builder.build_not(bad, ""))?;
                    ok = Self::map(self.builder.build_and(nonzero, not_bad, ""))?;
                } else {
                    let substituted = Self::map(
                        self.builder
                            .build_select(bad, ty.const_int(1, false), rhs, ""),
                    )?;
                    rhs = Self::expect_int(substituted)?;
                }
            }
            self.branch_unless(ok, "div.ok", "div.trap")?;
        }
        let out = match op {
            IntBin::Add => Self::map(self.builder.build_int_add(lhs, rhs, ""))?,
            IntBin::Sub => Self::map(self.builder.build_int_sub(lhs, rhs, ""))?,
            IntBin::Mul => Self::map(self.builder.build_int_mul(lhs, rhs, ""))?,
            IntBin::DivS => Self::map(self.builder.build_int_signed_div(lhs, rhs, ""))?,
            IntBin::DivU => Self::map(self.builder.build_int_unsigned_div(lhs, rhs, ""))?,
            IntBin::RemS => Self::map(self.builder.build_int_signed_rem(lhs, rhs, ""))?,
            IntBin::RemU => Self::map(self.builder.build_int_unsigned_rem(lhs, rhs, ""))?,
            IntBin::And => Self::map(self.builder.build_and(lhs, rhs, ""))?,
            IntBin::Or => Self::map(self.builder.build_or(lhs, rhs, ""))?,
            IntBin::Xor => Self::map(self.builder.build_xor(lhs, rhs, ""))?,
            IntBin::Shl | IntBin::ShrS | IntBin::ShrU | IntBin::Rotl | IntBin::Rotr => {
                // Wasm masks the shift count modulo the bit width;
                // an oversized LLVM shift is poison.
                let sh = self.mask_shift(rhs, bits)?;
                match op {
                    IntBin::Shl => Self::map(self.builder.build_left_shift(lhs, sh, ""))?,
                    IntBin::ShrS => Self::map(self.builder.build_right_shift(lhs, sh, true, ""))?,
                    IntBin::ShrU => Self::map(self.builder.build_right_shift(lhs, sh, false, ""))?,
                    IntBin::Rotl => {
                        let ty = lhs.get_type().into();
                        let r = self.intrinsic(
                            &format!("llvm.fshl.{}", Self::ty_suffix(&ty)?),
                            ty,
                            &[
                                lhs.as_basic_value_enum(),
                                lhs.as_basic_value_enum(),
                                sh.as_basic_value_enum(),
                            ],
                        )?;
                        self.push(r);
                        return Ok(());
                    }
                    IntBin::Rotr => {
                        let ty = lhs.get_type().into();
                        let r = self.intrinsic(
                            &format!("llvm.fshr.{}", Self::ty_suffix(&ty)?),
                            ty,
                            &[
                                lhs.as_basic_value_enum(),
                                lhs.as_basic_value_enum(),
                                sh.as_basic_value_enum(),
                            ],
                        )?;
                        self.push(r);
                        return Ok(());
                    }
                    _ => unreachable!(),
                }
            }
        };
        self.push(out.as_basic_value_enum());
        Ok(())
    }

    fn push_float_binop(&mut self, op: FloatBin) -> TxResult<()> {
        let rhs = self.pop_float()?;
        let lhs = self.pop_float()?;
        let out = match op {
            FloatBin::Add => Self::map(self.builder.build_float_add(lhs, rhs, ""))?,
            FloatBin::Sub => Self::map(self.builder.build_float_sub(lhs, rhs, ""))?,
            FloatBin::Mul => Self::map(self.builder.build_float_mul(lhs, rhs, ""))?,
            FloatBin::Div => Self::map(self.builder.build_float_div(lhs, rhs, ""))?,
            FloatBin::Min | FloatBin::Max | FloatBin::Copysign => {
                // llvm.minimum/maximum propagate NaN and handle
                // signed zeros the wasm way; llvm.copysign is exact.
                let (name, ty) = match op {
                    FloatBin::Min => ("llvm.minimum", lhs.get_type()),
                    FloatBin::Max => ("llvm.maximum", lhs.get_type()),
                    _ => ("llvm.copysign", lhs.get_type()),
                };
                let ty: BasicTypeEnum<'ctx> = ty.into();
                let r = self.intrinsic(
                    &format!("{}.{}", name, Self::ty_suffix(&ty)?),
                    ty,
                    &[lhs.as_basic_value_enum(), rhs.as_basic_value_enum()],
                )?;
                self.push(r);
                return Ok(());
            }
        };
        self.push(out.as_basic_value_enum());
        Ok(())
    }

    fn push_float_unary(&mut self, op: FloatUnary) -> TxResult<()> {
        let v = self.pop_float()?;
        let ty: BasicTypeEnum<'ctx> = v.get_type().into();
        let suffix = Self::ty_suffix(&ty)?;
        let out = match op {
            FloatUnary::Neg => Self::map(self.builder.build_float_neg(v, ""))?,
            FloatUnary::Abs => {
                let r = self.intrinsic(
                    &format!("llvm.fabs.{suffix}"),
                    ty,
                    &[v.as_basic_value_enum()],
                )?;
                self.push(r);
                return Ok(());
            }
            FloatUnary::Ceil => {
                let r = self.intrinsic(
                    &format!("llvm.ceil.{suffix}"),
                    ty,
                    &[v.as_basic_value_enum()],
                )?;
                self.push(r);
                return Ok(());
            }
            FloatUnary::Floor => {
                let r = self.intrinsic(
                    &format!("llvm.floor.{suffix}"),
                    ty,
                    &[v.as_basic_value_enum()],
                )?;
                self.push(r);
                return Ok(());
            }
            FloatUnary::Trunc => {
                let r = self.intrinsic(
                    &format!("llvm.trunc.{suffix}"),
                    ty,
                    &[v.as_basic_value_enum()],
                )?;
                self.push(r);
                return Ok(());
            }
            FloatUnary::Nearest => {
                let r = self.intrinsic(
                    &format!("llvm.rint.{suffix}"),
                    ty,
                    &[v.as_basic_value_enum()],
                )?;
                self.push(r);
                return Ok(());
            }
            FloatUnary::Sqrt => {
                let r = self.intrinsic(
                    &format!("llvm.sqrt.{suffix}"),
                    ty,
                    &[v.as_basic_value_enum()],
                )?;
                self.push(r);
                return Ok(());
            }
        };
        self.push(out.as_basic_value_enum());
        Ok(())
    }

    fn push_int_unary(&mut self, op: IntUnary) -> TxResult<()> {
        let v = self.pop_int()?;
        match op {
            IntUnary::Eqz => {
                let c = Self::map(self.builder.build_int_compare(
                    IntPredicate::EQ,
                    v,
                    v.get_type().const_zero(),
                    "",
                ))?;
                self.push_zext_i32(c)
            }
            IntUnary::Clz | IntUnary::Ctz | IntUnary::Popcnt => {
                let name = match op {
                    IntUnary::Clz => "llvm.ctlz",
                    IntUnary::Ctz => "llvm.cttz",
                    _ => "llvm.ctpop",
                };
                let ty: BasicTypeEnum<'ctx> = v.get_type().into();
                let suffix = Self::ty_suffix(&ty)?;
                let mut args = vec![v.as_basic_value_enum()];
                if op != IntUnary::Popcnt {
                    // is_zero_undef = false: clz(0)/ctz(0) yield the
                    // bit width, as wasm requires.
                    args.push(
                        self.ctx
                            .bool_type()
                            .const_int(0, false)
                            .as_basic_value_enum(),
                    );
                }
                let r = self.intrinsic(&format!("{name}.{suffix}"), ty, &args)?;
                self.push(r);
                Ok(())
            }
        }
    }

    fn push_extend_small(&mut self, from_bits: u32) -> TxResult<()> {
        // i32.extend8_s / i64.extend8_s etc: truncate then sextend.
        let v = self.pop_int()?;
        let dest_ty = v.get_type();
        let bits = dest_ty.get_bit_width();
        let small = match (bits, from_bits) {
            (32, 8) => self.ctx.i8_type(),
            (32, 16) => self.ctx.i16_type(),
            (64, 8) => self.ctx.i8_type(),
            (64, 16) => self.ctx.i16_type(),
            (64, 32) => self.ctx.i32_type(),
            _ => return Err(format!("extend{from_bits} on i{bits}")),
        };
        let t = Self::map(self.builder.build_int_truncate(v, small, ""))?;
        let out = Self::map(self.builder.build_int_s_extend(t, dest_ty, ""))?;
        self.push(out.as_basic_value_enum());
        Ok(())
    }

    fn push_trunc_sat(&mut self, signed: bool, dest_bits: u32) -> TxResult<()> {
        let v = self.pop_float()?;
        let fty: BasicTypeEnum<'ctx> = v.get_type().into();
        let dest_ty = match dest_bits {
            32 => self.ctx.i32_type(),
            64 => self.ctx.i64_type(),
            _ => return Err("trunc_sat dest".to_string()),
        };
        let dty: BasicTypeEnum<'ctx> = dest_ty.into();
        let base = if signed {
            "llvm.fptosi.sat"
        } else {
            "llvm.fptoui.sat"
        };
        let name = format!(
            "{}.{}.{}",
            base,
            Self::ty_suffix(&fty)?,
            Self::ty_suffix(&dty)?
        );
        // fptosi.sat overloads on (result, arg) in that order.
        let intr =
            Intrinsic::find(&name).ok_or_else(|| format!("unknown LLVM intrinsic {name}"))?;
        let decl = intr
            .get_declaration(self.module, &[dty, fty])
            .ok_or_else(|| format!("cannot declare intrinsic {name}"))?;
        let call = Self::map(
            self.builder
                .build_call(decl, &[v.as_basic_value_enum().into()], ""),
        )?;
        match call.try_as_basic_value() {
            ValueKind::Basic(r) => {
                self.push(r);
                Ok(())
            }
            ValueKind::Instruction(_) => Err("trunc_sat returned void".to_string()),
        }
    }

    fn push_bitcast(&mut self, dest: &ValType) -> TxResult<()> {
        let v = self.pop_val()?;
        let out = Self::map(self.builder.build_bit_cast(v, self.ty(dest), ""))?;
        self.push(out);
        Ok(())
    }

    // ----- milestone 3: memory -----

    fn addr_to_i64(&mut self, v: IntValue<'ctx>) -> TxResult<IntValue<'ctx>> {
        Ok(match v.get_type().get_bit_width() {
            32 => Self::map(self.builder.build_int_z_extend(v, self.ctx.i64_type(), ""))?,
            64 => v,
            other => return Err(format!("address operand i{other}")),
        })
    }

    fn pop_addr_i64(&mut self) -> TxResult<IntValue<'ctx>> {
        let v = self.pop_int()?;
        self.addr_to_i64(v)
    }

    fn mem_len_bytes(&mut self) -> TxResult<IntValue<'ctx>> {
        let g = self
            .mem
            .len
            .ok_or_else(|| "memory op without memory".to_string())?;
        let v = Self::map(self.builder.build_load(
            self.ctx.i64_type(),
            g.as_pointer_value(),
            "mem.len",
        ))?;
        match v {
            BasicValueEnum::IntValue(i) => Ok(i),
            _ => Err("mem len load not int".to_string()),
        }
    }

    /// Branch-and-trap range check: `eff .. eff+len` must lie
    /// within `limit`. Overflow-free form: `len <= limit &&
    /// eff <= limit - len` (the subtraction wraps when len >
    /// limit, but the first conjunct is then false). Continues
    /// positioned in the ok block; the trap block calls
    /// `llvm.trap` then `unreachable`.
    fn guard_range_limit(
        &mut self,
        eff: IntValue<'ctx>,
        len: IntValue<'ctx>,
        limit: IntValue<'ctx>,
    ) -> TxResult<()> {
        let len_le = Self::map(
            self.builder
                .build_int_compare(IntPredicate::ULE, len, limit, ""),
        )?;
        let remain = Self::map(self.builder.build_int_sub(limit, len, ""))?;
        let eff_le = Self::map(
            self.builder
                .build_int_compare(IntPredicate::ULE, eff, remain, ""),
        )?;
        let ok = Self::map(self.builder.build_and(len_le, eff_le, ""))?;
        self.branch_unless(ok, "mem.ok", "mem.trap")
    }

    /// Branch to the ok block when `ok` holds, else to a trap
    /// block (`llvm.trap` then `unreachable`); continues
    /// positioned in the ok block.
    fn branch_unless(
        &mut self,
        ok: IntValue<'ctx>,
        ok_name: &str,
        trap_name: &str,
    ) -> TxResult<()> {
        let ok_bb = self.append_bb(ok_name);
        let trap_bb = self.append_bb(trap_name);
        Self::map(self.builder.build_conditional_branch(ok, ok_bb, trap_bb))?;
        self.position(trap_bb);
        // llvm.trap, not bare unreachable: measured locally, an
        // unreachable-only block falls through padding at O0 and
        // segfaults at a random address instead of trapping.
        let trap = Intrinsic::find("llvm.trap")
            .ok_or_else(|| "unknown intrinsic llvm.trap".to_string())?;
        let decl = trap
            .get_declaration(self.module, &[])
            .ok_or_else(|| "cannot declare llvm.trap".to_string())?;
        Self::map(self.builder.build_call(decl, &[], ""))?;
        Self::map(self.builder.build_unreachable())?;
        self.position(ok_bb);
        Ok(())
    }

    fn guard_range(&mut self, eff: IntValue<'ctx>, len: IntValue<'ctx>) -> TxResult<()> {
        let limit = self.mem_len_bytes()?;
        self.guard_range_limit(eff, len, limit)
    }

    /// Bounds guard unless elided by the guard-page contract
    /// (see `MemoryCtx::elide_bounds`). Used for per-access
    /// scalar/SIMD/atomic checks; bulk operators always check.
    fn guard_range_maybe(&mut self, eff: IntValue<'ctx>, len: IntValue<'ctx>) -> TxResult<()> {
        if self.mem.elide_bounds {
            Ok(())
        } else {
            self.guard_range(eff, len)
        }
    }

    fn mem_ptr(&mut self, eff: IntValue<'ctx>) -> TxResult<PointerValue<'ctx>> {
        let base_g = self
            .mem
            .base
            .ok_or_else(|| "memory op without memory".to_string())?;
        let loaded = Self::map(self.builder.build_load(
            self.ctx.ptr_type(addr0()),
            base_g.as_pointer_value(),
            "mem.base",
        ))?;
        let base = loaded.into_pointer_value();
        let ptr = unsafe {
            self.builder
                .build_in_bounds_gep(self.ctx.i8_type(), base, &[eff], "mem.ptr")
        };
        Self::map(ptr)
    }

    fn effective_addr(&mut self, memarg: &MemArg) -> TxResult<IntValue<'ctx>> {
        let addr = self.pop_addr_i64()?;
        if memarg.offset == 0 {
            return Ok(addr);
        }
        Self::map(self.builder.build_int_add(
            addr,
            self.ctx.i64_type().const_int(memarg.offset, false),
            "",
        ))
    }

    fn do_load(
        &mut self,
        memarg: &MemArg,
        dest: &ValType,
        bytes: u64,
        sign: Option<bool>,
    ) -> TxResult<()> {
        let access_ty: BasicTypeEnum<'ctx> = match (dest, bytes) {
            (ValType::F32, 4) => self.ctx.f32_type().into(),
            (ValType::F64, 8) => self.ctx.f64_type().into(),
            (_, 1) => self.ctx.i8_type().into(),
            (_, 2) => self.ctx.i16_type().into(),
            (_, 4) => self.ctx.i32_type().into(),
            (_, 8) => self.ctx.i64_type().into(),
            _ => return Err(format!("load dest {dest:?} width {bytes}")),
        };
        let eff = self.effective_addr(memarg)?;
        self.guard_range_maybe(eff, self.ctx.i64_type().const_int(bytes, false))?;
        let ptr = self.mem_ptr(eff)?;
        let loaded = Self::map(self.builder.build_load(access_ty, ptr, "mem.load"))?;
        // Wasm accesses may be unaligned whatever the memarg hint.
        loaded
            .as_instruction_value()
            .ok_or_else(|| "load is not an instruction".to_string())?
            .set_alignment(1)
            .map_err(|e| e.to_string())?;
        match sign {
            None => self.push(loaded),
            Some(signed) => {
                let dest_ty = match self.ty(dest) {
                    BasicTypeEnum::IntType(t) => t,
                    _ => return Err("sign-extending load of non-int".to_string()),
                };
                let small = match loaded {
                    BasicValueEnum::IntValue(v) => v,
                    _ => return Err("small load not int".to_string()),
                };
                let out = if signed {
                    Self::map(self.builder.build_int_s_extend(small, dest_ty, ""))?
                } else {
                    Self::map(self.builder.build_int_z_extend(small, dest_ty, ""))?
                };
                self.push(out.as_basic_value_enum());
            }
        }
        Ok(())
    }

    fn do_store(&mut self, memarg: &MemArg, bytes: u64) -> TxResult<()> {
        let value = self.pop_val()?;
        let eff = self.effective_addr(memarg)?;
        self.guard_range_maybe(eff, self.ctx.i64_type().const_int(bytes, false))?;
        let ptr = self.mem_ptr(eff)?;
        let stored = match value {
            BasicValueEnum::IntValue(v) if (v.get_type().get_bit_width() as u64) > bytes * 8 => {
                let t = match bytes {
                    1 => self.ctx.i8_type(),
                    2 => self.ctx.i16_type(),
                    4 => self.ctx.i32_type(),
                    _ => return Err(format!("store width {bytes}")),
                };
                Self::map(self.builder.build_int_truncate(v, t, ""))?.as_basic_value_enum()
            }
            other => other,
        };
        let instr = Self::map(self.builder.build_store(ptr, stored))?;
        instr.set_alignment(1).map_err(|e| e.to_string())?;
        Ok(())
    }

    fn do_memory_size(&mut self) -> TxResult<()> {
        let memory = self
            .plan
            .memory
            .as_ref()
            .ok_or_else(|| "memory.size without memory".to_string())?;
        let len = self.mem_len_bytes()?;
        let pages = Self::map(self.builder.build_right_shift(
            len,
            self.ctx.i64_type().const_int(16, false),
            false,
            "",
        ))?;
        if memory.ty.memory64 {
            self.push(pages.as_basic_value_enum());
        } else {
            let out = Self::map(
                self.builder
                    .build_int_truncate(pages, self.ctx.i32_type(), ""),
            )?;
            self.push(out.as_basic_value_enum());
        }
        Ok(())
    }

    fn do_memory_grow(&mut self) -> TxResult<()> {
        let grow = self
            .mem
            .grow
            .ok_or_else(|| "memory.grow without memory".to_string())?;
        let delta = self.pop_int()?;
        let call = Self::map(self.builder.build_call(grow, &[delta.into()], ""))?;
        match call.try_as_basic_value() {
            ValueKind::Basic(v) => {
                self.push(v);
                Ok(())
            }
            ValueKind::Instruction(_) => Err("grow returned void".to_string()),
        }
    }

    fn data_len_ptr(&mut self, data_index: u32) -> TxResult<PointerValue<'ctx>> {
        let g = self
            .mem
            .data_len
            .ok_or_else(|| format!("data segment {data_index} out of range"))?;
        let idx = self.ctx.i64_type().const_int(data_index as u64, false);
        let ptr = unsafe {
            self.builder
                .build_in_bounds_gep(self.ctx.i64_type(), g.as_pointer_value(), &[idx], "")
        };
        Self::map(ptr)
    }

    fn segment_len(&mut self, data_index: u32) -> TxResult<IntValue<'ctx>> {
        let ptr = self.data_len_ptr(data_index)?;
        let v = Self::map(self.builder.build_load(self.ctx.i64_type(), ptr, ""))?;
        match v {
            BasicValueEnum::IntValue(i) => Ok(i),
            _ => Err("segment len load not int".to_string()),
        }
    }

    fn do_memory_fill(&mut self) -> TxResult<()> {
        let len = self.pop_addr_i64()?;
        let val = self.pop_int()?;
        let dest = self.pop_addr_i64()?;
        self.guard_range(dest, len)?;
        let dst = self.mem_ptr(dest)?;
        let val8 = Self::map(self.builder.build_int_truncate(val, self.ctx.i8_type(), ""))?;
        Self::map(self.builder.build_memset(dst, 1, val8, len))?;
        Ok(())
    }

    fn do_memory_copy(&mut self) -> TxResult<()> {
        let len = self.pop_addr_i64()?;
        let src = self.pop_addr_i64()?;
        let dest = self.pop_addr_i64()?;
        self.guard_range(dest, len)?;
        self.guard_range(src, len)?;
        let dst = self.mem_ptr(dest)?;
        let src_ptr = self.mem_ptr(src)?;
        Self::map(self.builder.build_memmove(dst, 1, src_ptr, 1, len))?;
        Ok(())
    }

    fn do_memory_init(&mut self, data_index: u32) -> TxResult<()> {
        let len = self.pop_addr_i64()?;
        let src = self.pop_addr_i64()?;
        let dest = self.pop_addr_i64()?;
        let seg_len = self.segment_len(data_index)?;
        self.guard_range_limit(src, len, seg_len)?;
        self.guard_range(dest, len)?;
        let seg_ptr = *self
            .mem
            .data_ptrs
            .get(data_index as usize)
            .ok_or_else(|| format!("data segment {data_index} out of range"))?;
        let src_ptr = unsafe {
            self.builder
                .build_in_bounds_gep(self.ctx.i8_type(), seg_ptr, &[src], "")
        };
        let src_ptr = Self::map(src_ptr)?;
        let dst = self.mem_ptr(dest)?;
        Self::map(self.builder.build_memcpy(dst, 1, src_ptr, 1, len))?;
        Ok(())
    }

    fn do_data_drop(&mut self, data_index: u32) -> TxResult<()> {
        let ptr = self.data_len_ptr(data_index)?;
        Self::map(
            self.builder
                .build_store(ptr, self.ctx.i64_type().const_zero()),
        )?;
        Ok(())
    }

    // ----- milestone 6: atomics -----
    //
    // Every atomic access is `seq_cst` — the ordering wasm2c's
    // shared-memory helpers use (`atomic_load`/`atomic_store`/
    // fetch-*/compare-exchange-strong, measured in its output
    // 2026-12-09) and the existing host `load_word` uses
    // (`__ATOMIC_SEQ_CST`). Bounds are checked first, then
    // natural alignment (both trap; V8 reports out-of-bounds
    // first when both fail — Node oracle 2026-12-09). Sub-word
    // operands truncate to the access width; results
    // zero-extend to the instruction's i32/i64 result type.

    fn guard_align(&mut self, eff: IntValue<'ctx>, bytes: u64) -> TxResult<()> {
        if bytes <= 1 {
            return Ok(());
        }
        let mask = Self::map(self.builder.build_and(
            eff,
            self.ctx.i64_type().const_int(bytes - 1, false),
            "",
        ))?;
        let ok = Self::map(self.builder.build_int_compare(
            IntPredicate::EQ,
            mask,
            self.ctx.i64_type().const_zero(),
            "",
        ))?;
        self.branch_unless(ok, "atomic.ok", "atomic.trap")
    }

    fn guard_range_align(&mut self, eff: IntValue<'ctx>, bytes: u64) -> TxResult<()> {
        // Bounds part elides under the guard-page contract;
        // the alignment trap is architectural and stays.
        self.guard_range_maybe(eff, self.ctx.i64_type().const_int(bytes, false))?;
        self.guard_align(eff, bytes)
    }

    /// Resize an integer to `bits`: truncate when wider,
    /// zero-extend when narrower, unchanged when equal.
    fn resize_int(&mut self, v: IntValue<'ctx>, bits: u32) -> TxResult<IntValue<'ctx>> {
        let cur = v.get_type().get_bit_width();
        if cur == bits {
            Ok(v)
        } else if cur > bits {
            Self::map(
                self.builder
                    .build_int_truncate(v, self.int_ty_bits(bits), ""),
            )
        } else {
            Self::map(
                self.builder
                    .build_int_z_extend(v, self.int_ty_bits(bits), ""),
            )
        }
    }

    fn push_atomic_result(&mut self, v: IntValue<'ctx>, result_bits: u32) -> TxResult<()> {
        let out = self.resize_int(v, result_bits)?;
        self.push(out.as_basic_value_enum());
        Ok(())
    }

    fn do_atomic_load(
        &mut self,
        memarg: &MemArg,
        result_bits: u32,
        access_bits: u32,
    ) -> TxResult<()> {
        let bytes = u64::from(access_bits / 8);
        let eff = self.effective_addr(memarg)?;
        self.guard_range_align(eff, bytes)?;
        let ptr = self.mem_ptr(eff)?;
        let loaded = Self::map(self.builder.build_load(
            self.int_ty_bits(access_bits),
            ptr,
            "atomic.load",
        ))?;
        // Natural alignment is claimed to the optimizer: sound
        // because guard_align trapped on every other path.
        let instr = loaded
            .as_instruction_value()
            .ok_or_else(|| "atomic load is not an instruction".to_string())?;
        instr
            .set_alignment(bytes as u32)
            .map_err(|e| e.to_string())?;
        instr
            .set_atomic_ordering(AtomicOrdering::SequentiallyConsistent)
            .map_err(|e| e.to_string())?;
        let v = Self::expect_int(loaded)?;
        self.push_atomic_result(v, result_bits)
    }

    fn do_atomic_store(&mut self, memarg: &MemArg, access_bits: u32) -> TxResult<()> {
        let bytes = u64::from(access_bits / 8);
        let value = self.pop_int()?;
        let value = self.resize_int(value, access_bits)?;
        let eff = self.effective_addr(memarg)?;
        self.guard_range_align(eff, bytes)?;
        let ptr = self.mem_ptr(eff)?;
        let instr = Self::map(self.builder.build_store(ptr, value))?;
        instr
            .set_alignment(bytes as u32)
            .map_err(|e| e.to_string())?;
        instr
            .set_atomic_ordering(AtomicOrdering::SequentiallyConsistent)
            .map_err(|e| e.to_string())?;
        Ok(())
    }

    fn do_atomic_rmw(
        &mut self,
        memarg: &MemArg,
        op: AtomicRMWBinOp,
        result_bits: u32,
        access_bits: u32,
    ) -> TxResult<()> {
        let bytes = u64::from(access_bits / 8);
        let operand = self.pop_int()?;
        let operand = self.resize_int(operand, access_bits)?;
        let eff = self.effective_addr(memarg)?;
        self.guard_range_align(eff, bytes)?;
        let ptr = self.mem_ptr(eff)?;
        // No alignment operand exists for atomicrmw in the LLVM
        // C API; LLVM assumes the pointee's ABI alignment, which
        // guard_align just enforced on this path.
        let old = Self::map(self.builder.build_atomicrmw(
            op,
            ptr,
            operand,
            AtomicOrdering::SequentiallyConsistent,
        ))?;
        self.push_atomic_result(old, result_bits)
    }

    fn do_atomic_cmpxchg(
        &mut self,
        memarg: &MemArg,
        result_bits: u32,
        access_bits: u32,
    ) -> TxResult<()> {
        let bytes = u64::from(access_bits / 8);
        let replacement = self.pop_int()?;
        let expected = self.pop_int()?;
        let replacement = self.resize_int(replacement, access_bits)?;
        let expected = self.resize_int(expected, access_bits)?;
        let eff = self.effective_addr(memarg)?;
        self.guard_range_align(eff, bytes)?;
        let ptr = self.mem_ptr(eff)?;
        let res = Self::map(self.builder.build_cmpxchg(
            ptr,
            expected,
            replacement,
            AtomicOrdering::SequentiallyConsistent,
            AtomicOrdering::SequentiallyConsistent,
        ))?;
        // Field 0 is the value previously in memory (the wasm
        // result) on both success and failure — Node oracle
        // 2026-12-09 (a failed cmpxchg returns the current
        // value, not the expected operand).
        let old = Self::map(self.builder.build_extract_value(res, 0, ""))?;
        let old = Self::expect_int(old)?;
        self.push_atomic_result(old, result_bits)
    }

    fn do_atomic_notify(&mut self, memarg: &MemArg) -> TxResult<()> {
        let notify = self
            .mem
            .atomic_notify
            .ok_or_else(|| "atomic notify without memory".to_string())?;
        let count = self.pop_int()?;
        let eff = self.effective_addr(memarg)?;
        self.guard_range_align(eff, 4)?;
        let call = Self::map(
            self.builder
                .build_call(notify, &[eff.into(), count.into()], ""),
        )?;
        match call.try_as_basic_value() {
            ValueKind::Basic(v) => {
                self.push(v);
                Ok(())
            }
            ValueKind::Instruction(_) => Err("notify returned void".to_string()),
        }
    }

    fn do_atomic_wait(&mut self, memarg: &MemArg, access_bits: u32) -> TxResult<()> {
        let bytes = u64::from(access_bits / 8);
        let host = if access_bits == 32 {
            self.mem.atomic_wait32
        } else {
            self.mem.atomic_wait64
        }
        .ok_or_else(|| "atomic wait without memory".to_string())?;
        let timeout = self.pop_int()?;
        let expected = self.pop_int()?;
        let eff = self.effective_addr(memarg)?;
        self.guard_range_align(eff, bytes)?;
        // Wait traps on a non-shared memory (spec; Node oracle
        // 2026-12-09: it traps even when the value differs, but
        // after the bounds/alignment traps above). The
        // constant-false branch keeps the trap-block shape of
        // the other guards; the host call is emitted in the
        // dynamically unreachable ok block.
        let shared = self.plan.memory.as_ref().is_some_and(|m| m.ty.shared);
        if !shared {
            let one = self.ctx.i64_type().const_int(1, false);
            let never = Self::map(
                self.builder
                    .build_int_compare(IntPredicate::NE, one, one, ""),
            )?;
            self.branch_unless(never, "wait.shared-ok", "wait.shared-trap")?;
        }
        let call = Self::map(self.builder.build_call(
            host,
            &[eff.into(), expected.into(), timeout.into()],
            "",
        ))?;
        match call.try_as_basic_value() {
            ValueKind::Basic(v) => {
                self.push(v);
                Ok(())
            }
            ValueKind::Instruction(_) => Err("wait returned void".to_string()),
        }
    }

    /// Milestone-6 atomic dispatch. Returns `true` when the
    /// operator was handled here; GC/table/global atomic
    /// operators (and everything non-atomic) fall through to
    /// the generic unsupported error. Wired into `run` next to
    /// `do_simd`; the pre-scan list is kept in lockstep.
    #[allow(clippy::too_many_lines)]
    fn do_atomic(&mut self, op: &Operator) -> TxResult<bool> {
        use Operator::*;
        Ok(match op {
            MemoryAtomicNotify { memarg } => {
                self.do_atomic_notify(memarg)?;
                true
            }
            MemoryAtomicWait32 { memarg } => {
                self.do_atomic_wait(memarg, 32)?;
                true
            }
            MemoryAtomicWait64 { memarg } => {
                self.do_atomic_wait(memarg, 64)?;
                true
            }
            AtomicFence { ordering } => {
                let ord = match ordering {
                    WasmOrdering::AcqRel => AtomicOrdering::AcquireRelease,
                    WasmOrdering::SeqCst => AtomicOrdering::SequentiallyConsistent,
                };
                Self::map(self.builder.build_fence(ord, false, ""))?;
                true
            }
            // loads (result bits, access bits)
            I32AtomicLoad { memarg } => {
                self.do_atomic_load(memarg, 32, 32)?;
                true
            }
            I64AtomicLoad { memarg } => {
                self.do_atomic_load(memarg, 64, 64)?;
                true
            }
            I32AtomicLoad8U { memarg } => {
                self.do_atomic_load(memarg, 32, 8)?;
                true
            }
            I32AtomicLoad16U { memarg } => {
                self.do_atomic_load(memarg, 32, 16)?;
                true
            }
            I64AtomicLoad8U { memarg } => {
                self.do_atomic_load(memarg, 64, 8)?;
                true
            }
            I64AtomicLoad16U { memarg } => {
                self.do_atomic_load(memarg, 64, 16)?;
                true
            }
            I64AtomicLoad32U { memarg } => {
                self.do_atomic_load(memarg, 64, 32)?;
                true
            }
            // stores (access bits)
            I32AtomicStore { memarg } => {
                self.do_atomic_store(memarg, 32)?;
                true
            }
            I64AtomicStore { memarg } => {
                self.do_atomic_store(memarg, 64)?;
                true
            }
            I32AtomicStore8 { memarg } => {
                self.do_atomic_store(memarg, 8)?;
                true
            }
            I32AtomicStore16 { memarg } => {
                self.do_atomic_store(memarg, 16)?;
                true
            }
            I64AtomicStore8 { memarg } => {
                self.do_atomic_store(memarg, 8)?;
                true
            }
            I64AtomicStore16 { memarg } => {
                self.do_atomic_store(memarg, 16)?;
                true
            }
            I64AtomicStore32 { memarg } => {
                self.do_atomic_store(memarg, 32)?;
                true
            }
            // rmw add
            I32AtomicRmwAdd { memarg } => {
                self.do_atomic_rmw(memarg, AtomicRMWBinOp::Add, 32, 32)?;
                true
            }
            I64AtomicRmwAdd { memarg } => {
                self.do_atomic_rmw(memarg, AtomicRMWBinOp::Add, 64, 64)?;
                true
            }
            I32AtomicRmw8AddU { memarg } => {
                self.do_atomic_rmw(memarg, AtomicRMWBinOp::Add, 32, 8)?;
                true
            }
            I32AtomicRmw16AddU { memarg } => {
                self.do_atomic_rmw(memarg, AtomicRMWBinOp::Add, 32, 16)?;
                true
            }
            I64AtomicRmw8AddU { memarg } => {
                self.do_atomic_rmw(memarg, AtomicRMWBinOp::Add, 64, 8)?;
                true
            }
            I64AtomicRmw16AddU { memarg } => {
                self.do_atomic_rmw(memarg, AtomicRMWBinOp::Add, 64, 16)?;
                true
            }
            I64AtomicRmw32AddU { memarg } => {
                self.do_atomic_rmw(memarg, AtomicRMWBinOp::Add, 64, 32)?;
                true
            }
            // rmw sub
            I32AtomicRmwSub { memarg } => {
                self.do_atomic_rmw(memarg, AtomicRMWBinOp::Sub, 32, 32)?;
                true
            }
            I64AtomicRmwSub { memarg } => {
                self.do_atomic_rmw(memarg, AtomicRMWBinOp::Sub, 64, 64)?;
                true
            }
            I32AtomicRmw8SubU { memarg } => {
                self.do_atomic_rmw(memarg, AtomicRMWBinOp::Sub, 32, 8)?;
                true
            }
            I32AtomicRmw16SubU { memarg } => {
                self.do_atomic_rmw(memarg, AtomicRMWBinOp::Sub, 32, 16)?;
                true
            }
            I64AtomicRmw8SubU { memarg } => {
                self.do_atomic_rmw(memarg, AtomicRMWBinOp::Sub, 64, 8)?;
                true
            }
            I64AtomicRmw16SubU { memarg } => {
                self.do_atomic_rmw(memarg, AtomicRMWBinOp::Sub, 64, 16)?;
                true
            }
            I64AtomicRmw32SubU { memarg } => {
                self.do_atomic_rmw(memarg, AtomicRMWBinOp::Sub, 64, 32)?;
                true
            }
            // rmw and
            I32AtomicRmwAnd { memarg } => {
                self.do_atomic_rmw(memarg, AtomicRMWBinOp::And, 32, 32)?;
                true
            }
            I64AtomicRmwAnd { memarg } => {
                self.do_atomic_rmw(memarg, AtomicRMWBinOp::And, 64, 64)?;
                true
            }
            I32AtomicRmw8AndU { memarg } => {
                self.do_atomic_rmw(memarg, AtomicRMWBinOp::And, 32, 8)?;
                true
            }
            I32AtomicRmw16AndU { memarg } => {
                self.do_atomic_rmw(memarg, AtomicRMWBinOp::And, 32, 16)?;
                true
            }
            I64AtomicRmw8AndU { memarg } => {
                self.do_atomic_rmw(memarg, AtomicRMWBinOp::And, 64, 8)?;
                true
            }
            I64AtomicRmw16AndU { memarg } => {
                self.do_atomic_rmw(memarg, AtomicRMWBinOp::And, 64, 16)?;
                true
            }
            I64AtomicRmw32AndU { memarg } => {
                self.do_atomic_rmw(memarg, AtomicRMWBinOp::And, 64, 32)?;
                true
            }
            // rmw or
            I32AtomicRmwOr { memarg } => {
                self.do_atomic_rmw(memarg, AtomicRMWBinOp::Or, 32, 32)?;
                true
            }
            I64AtomicRmwOr { memarg } => {
                self.do_atomic_rmw(memarg, AtomicRMWBinOp::Or, 64, 64)?;
                true
            }
            I32AtomicRmw8OrU { memarg } => {
                self.do_atomic_rmw(memarg, AtomicRMWBinOp::Or, 32, 8)?;
                true
            }
            I32AtomicRmw16OrU { memarg } => {
                self.do_atomic_rmw(memarg, AtomicRMWBinOp::Or, 32, 16)?;
                true
            }
            I64AtomicRmw8OrU { memarg } => {
                self.do_atomic_rmw(memarg, AtomicRMWBinOp::Or, 64, 8)?;
                true
            }
            I64AtomicRmw16OrU { memarg } => {
                self.do_atomic_rmw(memarg, AtomicRMWBinOp::Or, 64, 16)?;
                true
            }
            I64AtomicRmw32OrU { memarg } => {
                self.do_atomic_rmw(memarg, AtomicRMWBinOp::Or, 64, 32)?;
                true
            }
            // rmw xor
            I32AtomicRmwXor { memarg } => {
                self.do_atomic_rmw(memarg, AtomicRMWBinOp::Xor, 32, 32)?;
                true
            }
            I64AtomicRmwXor { memarg } => {
                self.do_atomic_rmw(memarg, AtomicRMWBinOp::Xor, 64, 64)?;
                true
            }
            I32AtomicRmw8XorU { memarg } => {
                self.do_atomic_rmw(memarg, AtomicRMWBinOp::Xor, 32, 8)?;
                true
            }
            I32AtomicRmw16XorU { memarg } => {
                self.do_atomic_rmw(memarg, AtomicRMWBinOp::Xor, 32, 16)?;
                true
            }
            I64AtomicRmw8XorU { memarg } => {
                self.do_atomic_rmw(memarg, AtomicRMWBinOp::Xor, 64, 8)?;
                true
            }
            I64AtomicRmw16XorU { memarg } => {
                self.do_atomic_rmw(memarg, AtomicRMWBinOp::Xor, 64, 16)?;
                true
            }
            I64AtomicRmw32XorU { memarg } => {
                self.do_atomic_rmw(memarg, AtomicRMWBinOp::Xor, 64, 32)?;
                true
            }
            // rmw xchg
            I32AtomicRmwXchg { memarg } => {
                self.do_atomic_rmw(memarg, AtomicRMWBinOp::Xchg, 32, 32)?;
                true
            }
            I64AtomicRmwXchg { memarg } => {
                self.do_atomic_rmw(memarg, AtomicRMWBinOp::Xchg, 64, 64)?;
                true
            }
            I32AtomicRmw8XchgU { memarg } => {
                self.do_atomic_rmw(memarg, AtomicRMWBinOp::Xchg, 32, 8)?;
                true
            }
            I32AtomicRmw16XchgU { memarg } => {
                self.do_atomic_rmw(memarg, AtomicRMWBinOp::Xchg, 32, 16)?;
                true
            }
            I64AtomicRmw8XchgU { memarg } => {
                self.do_atomic_rmw(memarg, AtomicRMWBinOp::Xchg, 64, 8)?;
                true
            }
            I64AtomicRmw16XchgU { memarg } => {
                self.do_atomic_rmw(memarg, AtomicRMWBinOp::Xchg, 64, 16)?;
                true
            }
            I64AtomicRmw32XchgU { memarg } => {
                self.do_atomic_rmw(memarg, AtomicRMWBinOp::Xchg, 64, 32)?;
                true
            }
            // rmw cmpxchg
            I32AtomicRmwCmpxchg { memarg } => {
                self.do_atomic_cmpxchg(memarg, 32, 32)?;
                true
            }
            I64AtomicRmwCmpxchg { memarg } => {
                self.do_atomic_cmpxchg(memarg, 64, 64)?;
                true
            }
            I32AtomicRmw8CmpxchgU { memarg } => {
                self.do_atomic_cmpxchg(memarg, 32, 8)?;
                true
            }
            I32AtomicRmw16CmpxchgU { memarg } => {
                self.do_atomic_cmpxchg(memarg, 32, 16)?;
                true
            }
            I64AtomicRmw8CmpxchgU { memarg } => {
                self.do_atomic_cmpxchg(memarg, 64, 8)?;
                true
            }
            I64AtomicRmw16CmpxchgU { memarg } => {
                self.do_atomic_cmpxchg(memarg, 64, 16)?;
                true
            }
            I64AtomicRmw32CmpxchgU { memarg } => {
                self.do_atomic_cmpxchg(memarg, 64, 32)?;
                true
            }
            _ => false,
        })
    }

    // ----- milestone 4: tables + call_indirect -----

    fn load_i64_global(&mut self, g: GlobalValue<'ctx>, name: &str) -> TxResult<IntValue<'ctx>> {
        let v = Self::map(self.builder.build_load(
            self.ctx.i64_type(),
            g.as_pointer_value(),
            name,
        ))?;
        match v {
            BasicValueEnum::IntValue(i) => Ok(i),
            _ => Err("i64 global load not int".to_string()),
        }
    }

    fn table_state(&self, table: u32) -> TxResult<TableState<'ctx>> {
        self.tables
            .tables
            .get(table as usize)
            .copied()
            .ok_or_else(|| format!("table {table} out of range"))
    }

    fn table_len_elems(&mut self, table: u32) -> TxResult<IntValue<'ctx>> {
        let state = self.table_state(table)?;
        self.load_i64_global(state.len, "table.len")
    }

    fn ptr_at(
        &mut self,
        base: PointerValue<'ctx>,
        idx: IntValue<'ctx>,
    ) -> TxResult<PointerValue<'ctx>> {
        let ptr = unsafe {
            self.builder
                .build_in_bounds_gep(self.ctx.ptr_type(addr0()), base, &[idx], "")
        };
        Self::map(ptr)
    }

    fn load_ptr_at(
        &mut self,
        base: PointerValue<'ctx>,
        idx: IntValue<'ctx>,
    ) -> TxResult<PointerValue<'ctx>> {
        let slot = self.ptr_at(base, idx)?;
        let v = Self::map(
            self.builder
                .build_load(self.ctx.ptr_type(addr0()), slot, ""),
        )?;
        v.as_instruction_value()
            .ok_or_else(|| "table load is not an instruction".to_string())?
            .set_alignment(8)
            .map_err(|e| e.to_string())?;
        Ok(v.into_pointer_value())
    }

    fn store_ptr_at(
        &mut self,
        base: PointerValue<'ctx>,
        idx: IntValue<'ctx>,
        value: BasicValueEnum<'ctx>,
    ) -> TxResult<()> {
        let slot = self.ptr_at(base, idx)?;
        let instr = Self::map(self.builder.build_store(slot, value))?;
        instr.set_alignment(8).map_err(|e| e.to_string())
    }

    /// Push an i64 table-address value in the table's index type.
    fn push_table_addr(&mut self, table: u32, v: IntValue<'ctx>) -> TxResult<()> {
        let info = self
            .plan
            .tables
            .get(table as usize)
            .ok_or_else(|| format!("table {table} out of range"))?;
        if info.table64 {
            self.push(v.as_basic_value_enum());
        } else {
            let out = Self::map(self.builder.build_int_truncate(v, self.ctx.i32_type(), ""))?;
            self.push(out.as_basic_value_enum());
        }
        Ok(())
    }

    fn do_table_size(&mut self, table: u32) -> TxResult<()> {
        let len = self.table_len_elems(table)?;
        self.push_table_addr(table, len)
    }

    fn guard_table_range(
        &mut self,
        table: u32,
        off: IntValue<'ctx>,
        len: IntValue<'ctx>,
    ) -> TxResult<()> {
        let limit = self.table_len_elems(table)?;
        self.guard_range_limit(off, len, limit)
    }

    fn do_table_get(&mut self, table: u32) -> TxResult<()> {
        let idx = self.pop_addr_i64()?;
        self.guard_table_range(table, idx, self.ctx.i64_type().const_int(1, false))?;
        let state = self.table_state(table)?;
        let v = self.load_ptr_at(state.ptr.as_pointer_value(), idx)?;
        self.push(v.as_basic_value_enum());
        Ok(())
    }

    fn do_table_set(&mut self, table: u32) -> TxResult<()> {
        let value = self.pop_val()?;
        let idx = self.pop_addr_i64()?;
        self.guard_table_range(table, idx, self.ctx.i64_type().const_int(1, false))?;
        let state = self.table_state(table)?;
        self.store_ptr_at(state.ptr.as_pointer_value(), idx, value)
    }

    /// Fill `len` table slots starting at `offset` with `value`
    /// (a simple counted loop; the optimizer may unroll/vectorize).
    fn fill_table_range(
        &mut self,
        state: TableState<'ctx>,
        offset: IntValue<'ctx>,
        len: IntValue<'ctx>,
        value: BasicValueEnum<'ctx>,
    ) -> TxResult<()> {
        let pre = self.cur_bb()?;
        let header = self.append_bb("table.loop.header");
        let body = self.append_bb("table.loop.body");
        let exit = self.append_bb("table.loop.exit");
        Self::map(self.builder.build_unconditional_branch(header))?;
        self.position(header);
        let phi = Self::map(self.builder.build_phi(self.ctx.i64_type(), "table.loop.i"))?;
        phi.add_incoming(&[(&self.ctx.i64_type().const_zero(), pre)]);
        let i = match phi.as_basic_value() {
            BasicValueEnum::IntValue(v) => v,
            _ => return Err("loop phi not int".to_string()),
        };
        let cond = Self::map(
            self.builder
                .build_int_compare(IntPredicate::ULT, i, len, ""),
        )?;
        Self::map(self.builder.build_conditional_branch(cond, body, exit))?;
        self.position(body);
        let idx = Self::map(self.builder.build_int_add(offset, i, ""))?;
        self.store_ptr_at(state.ptr.as_pointer_value(), idx, value)?;
        let next = Self::map(self.builder.build_int_add(
            i,
            self.ctx.i64_type().const_int(1, false),
            "",
        ))?;
        phi.add_incoming(&[(&next, body)]);
        Self::map(self.builder.build_unconditional_branch(header))?;
        self.position(exit);
        Ok(())
    }

    fn do_table_fill(&mut self, table: u32) -> TxResult<()> {
        let len = self.pop_addr_i64()?;
        let value = self.pop_val()?;
        let off = self.pop_addr_i64()?;
        self.guard_table_range(table, off, len)?;
        let state = self.table_state(table)?;
        self.fill_table_range(state, off, len, value)
    }

    fn do_table_grow(&mut self, table: u32) -> TxResult<()> {
        let delta = self.pop_addr_i64()?;
        let value = self.pop_val()?;
        let state = self.table_state(table)?;
        let maximum = self
            .plan
            .tables
            .get(table as usize)
            .and_then(|t| t.maximum)
            .ok_or_else(|| format!("table.grow on unbounded table {table}"))?;
        let old = self.table_len_elems(table)?;
        let room = Self::map(self.builder.build_int_sub(
            self.ctx.i64_type().const_int(maximum, false),
            old,
            "",
        ))?;
        let fits = Self::map(
            self.builder
                .build_int_compare(IntPredicate::ULE, delta, room, ""),
        )?;
        let table64 = self
            .plan
            .tables
            .get(table as usize)
            .is_some_and(|t| t.table64);
        let addr_ty = if table64 {
            self.ctx.i64_type()
        } else {
            self.ctx.i32_type()
        };
        let fail_val = if table64 {
            self.ctx.i64_type().const_int(u64::MAX, false)
        } else {
            self.ctx.i32_type().const_int(u32::MAX as u64, false)
        };
        let grow_bb = self.append_bb("table.grow.ok");
        let fail_bb = self.append_bb("table.grow.fail");
        let join_bb = self.append_bb("table.grow.join");
        Self::map(
            self.builder
                .build_conditional_branch(fits, grow_bb, fail_bb),
        )?;
        // Failure path: result -1, table unchanged.
        self.position(fail_bb);
        Self::map(self.builder.build_unconditional_branch(join_bb))?;
        // Success path: fill the new slots, bump the length,
        // result is the previous length.
        self.position(grow_bb);
        self.fill_table_range(state, old, delta, value)?;
        let after_fill = self.cur_bb()?;
        let new_len = Self::map(self.builder.build_int_add(old, delta, ""))?;
        Self::map(
            self.builder
                .build_store(state.len.as_pointer_value(), new_len),
        )?;
        let grow_val = if table64 {
            old
        } else {
            Self::map(
                self.builder
                    .build_int_truncate(old, self.ctx.i32_type(), ""),
            )?
        };
        Self::map(self.builder.build_unconditional_branch(join_bb))?;
        self.position(join_bb);
        let phi = Self::map(self.builder.build_phi(addr_ty, "table.grow.result"))?;
        phi.add_incoming(&[(&fail_val, fail_bb), (&grow_val, after_fill)]);
        self.push(phi.as_basic_value());
        Ok(())
    }

    fn do_table_copy(&mut self, dst_table: u32, src_table: u32) -> TxResult<()> {
        let len = self.pop_addr_i64()?;
        let src = self.pop_addr_i64()?;
        let dst = self.pop_addr_i64()?;
        self.guard_table_range(dst_table, dst, len)?;
        self.guard_table_range(src_table, src, len)?;
        let dst_state = self.table_state(dst_table)?;
        let src_state = self.table_state(src_table)?;
        let dst_ptr = self.ptr_at(dst_state.ptr.as_pointer_value(), dst)?;
        let src_ptr = self.ptr_at(src_state.ptr.as_pointer_value(), src)?;
        // Table copy has memmove (as-if-temporary) overlap
        // semantics; element size is 8 on the 64-bit targets.
        let bytes = Self::map(self.builder.build_int_mul(
            len,
            self.ctx.i64_type().const_int(8, false),
            "",
        ))?;
        Self::map(self.builder.build_memmove(dst_ptr, 8, src_ptr, 8, bytes))?;
        Ok(())
    }

    fn elem_len_ptr(&mut self, elem_index: u32) -> TxResult<PointerValue<'ctx>> {
        let g = self
            .tables
            .elem_len
            .ok_or_else(|| format!("elem segment {elem_index} out of range"))?;
        let idx = self.ctx.i64_type().const_int(elem_index as u64, false);
        let ptr = unsafe {
            self.builder
                .build_in_bounds_gep(self.ctx.i64_type(), g.as_pointer_value(), &[idx], "")
        };
        Self::map(ptr)
    }

    fn elem_segment_len(&mut self, elem_index: u32) -> TxResult<IntValue<'ctx>> {
        let ptr = self.elem_len_ptr(elem_index)?;
        let v = Self::map(self.builder.build_load(self.ctx.i64_type(), ptr, ""))?;
        match v {
            BasicValueEnum::IntValue(i) => Ok(i),
            _ => Err("elem segment len load not int".to_string()),
        }
    }

    fn do_table_init(&mut self, elem_index: u32, table: u32) -> TxResult<()> {
        let len = self.pop_addr_i64()?;
        let src = self.pop_addr_i64()?;
        let dst = self.pop_addr_i64()?;
        let seg_len = self.elem_segment_len(elem_index)?;
        self.guard_range_limit(src, len, seg_len)?;
        self.guard_table_range(table, dst, len)?;
        let seg_ptr = *self
            .tables
            .elem_ptrs
            .get(elem_index as usize)
            .ok_or_else(|| format!("elem segment {elem_index} out of range"))?;
        let state = self.table_state(table)?;
        let src_ptr = self.ptr_at(seg_ptr, src)?;
        let dst_ptr = self.ptr_at(state.ptr.as_pointer_value(), dst)?;
        let bytes = Self::map(self.builder.build_int_mul(
            len,
            self.ctx.i64_type().const_int(8, false),
            "",
        ))?;
        Self::map(self.builder.build_memcpy(dst_ptr, 8, src_ptr, 8, bytes))?;
        Ok(())
    }

    fn do_elem_drop(&mut self, elem_index: u32) -> TxResult<()> {
        let ptr = self.elem_len_ptr(elem_index)?;
        Self::map(
            self.builder
                .build_store(ptr, self.ctx.i64_type().const_zero()),
        )?;
        Ok(())
    }

    fn desc_field_ptr(
        &mut self,
        desc: PointerValue<'ctx>,
        field: u32,
    ) -> TxResult<PointerValue<'ctx>> {
        Self::map(
            self.builder
                .build_struct_gep(self.tables.desc_ty, desc, field, ""),
        )
    }

    fn do_call_indirect(&mut self, type_index: u32, table: u32) -> TxResult<()> {
        let (fn_ptr, args, sig) = self.call_indirect_site(type_index, table)?;
        let call = self.build_indirect_call(&sig, fn_ptr, &args)?;
        self.push_call_results(&sig, call)
    }

    /// Bounds/null/type-checked indirect call target shared by
    /// `call_indirect` and `return_call_indirect`: resolves the
    /// descriptor and returns (fn ptr, args, sig) with the
    /// builder positioned in the ok block after the guards.
    /// The caller emits the call (tail calls pop EH handlers
    /// between the guards and the call).
    fn call_indirect_site(
        &mut self,
        type_index: u32,
        table: u32,
    ) -> TxResult<(PointerValue<'ctx>, Vec<BasicValueEnum<'ctx>>, Sig)> {
        let sig = self
            .plan
            .sig_of_type(type_index)
            .map_err(|e| e.to_string())?
            .clone();
        let expected = *self
            .tables
            .type_ids
            .get(type_index as usize)
            .ok_or_else(|| format!("type {type_index} has no canonical id"))?;
        if !self
            .plan
            .tables
            .get(table as usize)
            .is_some_and(|t| is_func_table_elem(&t.elem_ty))
        {
            return Err(format!("call_indirect on non-funcref table {table}"));
        }
        let index = self.pop_addr_i64()?;
        let args = self.pop_n(sig.params.len())?;
        let state = self.table_state(table)?;
        self.guard_table_range(table, index, self.ctx.i64_type().const_int(1, false))?;
        let desc = self.load_ptr_at(state.ptr.as_pointer_value(), index)?;
        let is_null = Self::map(self.builder.build_is_null(desc, ""))?;
        let not_null = Self::map(self.builder.build_not(is_null, ""))?;
        self.branch_unless(not_null, "call_indirect.ok", "call_indirect.trap")?;
        // Function pointer (field 0) and canonical type id (field 1).
        let fn_slot = self.desc_field_ptr(desc, 0)?;
        let fn_loaded = Self::map(self.builder.build_load(
            self.ctx.ptr_type(addr0()),
            fn_slot,
            "call_indirect.fn",
        ))?;
        fn_loaded
            .as_instruction_value()
            .ok_or_else(|| "descriptor fn load is not an instruction".to_string())?
            .set_alignment(8)
            .map_err(|e| e.to_string())?;
        let fn_ptr = fn_loaded.into_pointer_value();
        let ty_slot = self.desc_field_ptr(desc, 1)?;
        let ty_loaded = Self::map(self.builder.build_load(
            self.ctx.i32_type(),
            ty_slot,
            "call_indirect.ty",
        ))?;
        let actual = match ty_loaded {
            BasicValueEnum::IntValue(v) => v,
            _ => return Err("descriptor type load not int".to_string()),
        };
        let type_ok = Self::map(self.builder.build_int_compare(
            IntPredicate::EQ,
            actual,
            self.ctx.i32_type().const_int(expected as u64, false),
            "",
        ))?;
        self.branch_unless(type_ok, "call_indirect.ok2", "call_indirect.trap2")?;
        Ok((fn_ptr, args, sig))
    }

    fn build_indirect_call(
        &mut self,
        sig: &Sig,
        fn_ptr: PointerValue<'ctx>,
        args: &[BasicValueEnum<'ctx>],
    ) -> TxResult<inkwell::values::CallSiteValue<'ctx>> {
        let meta: Vec<inkwell::values::BasicMetadataValueEnum<'ctx>> =
            args.iter().map(|a| (*a).into()).collect();
        Self::map(self.builder.build_indirect_call(
            wasm_func_type(self.ctx, sig),
            fn_ptr,
            &meta,
            "",
        ))
    }

    /// Typed-function-reference call site (`call_ref`): pops the
    /// funcref (descriptor pointer, on top) and the arguments,
    /// traps on null, then calls the descriptor's function
    /// pointer. No type-id check: a typed funcref guarantees
    /// the signature statically.
    fn call_ref_site(
        &mut self,
        type_index: u32,
    ) -> TxResult<(PointerValue<'ctx>, Vec<BasicValueEnum<'ctx>>, Sig)> {
        let sig = self
            .plan
            .sig_of_type(type_index)
            .map_err(|e| e.to_string())?
            .clone();
        let aref = self.pop_val()?;
        let desc = match aref {
            BasicValueEnum::PointerValue(p) => p,
            _ => return Err("call_ref on non-pointer funcref".to_string()),
        };
        let args = self.pop_n(sig.params.len())?;
        let is_null = Self::map(self.builder.build_is_null(desc, ""))?;
        let not_null = Self::map(self.builder.build_not(is_null, ""))?;
        self.branch_unless(not_null, "call_ref.ok", "call_ref.trap")?;
        let fn_slot = self.desc_field_ptr(desc, 0)?;
        let fn_loaded = Self::map(self.builder.build_load(
            self.ctx.ptr_type(addr0()),
            fn_slot,
            "call_ref.fn",
        ))?;
        fn_loaded
            .as_instruction_value()
            .ok_or_else(|| "descriptor fn load is not an instruction".to_string())?
            .set_alignment(8)
            .map_err(|e| e.to_string())?;
        let fn_ptr = fn_loaded.into_pointer_value();
        Ok((fn_ptr, args, sig))
    }

    // ----- milestone 5: SIMD (v128) -----
    //
    // A v128 on the operand stack is an LLVM `<16 x i8>` vector
    // (the `llvm_type` for `ValType::V128`). Lane operations
    // bitcast to the lane vector type (`<8 x i16>`, `<4 x f32>`,
    // ...), run the native LLVM vector instruction, and bitcast
    // back. Cross-width reshaping (extend/narrow/pairwise/extmul)
    // composes shufflevector halves with sext/zext/trunc and
    // clamp-selects; lane-extract chains are used only where the
    // result is scalar (extract/bitmask/all_true/any_true) or the
    // index is dynamic (swizzle).

    fn v128_ty(&self) -> VectorType<'ctx> {
        self.ctx.i8_type().vec_type(16)
    }

    fn int_ty_bits(&self, bits: u32) -> IntType<'ctx> {
        match bits {
            8 => self.ctx.i8_type(),
            16 => self.ctx.i16_type(),
            32 => self.ctx.i32_type(),
            64 => self.ctx.i64_type(),
            _ => unreachable!("lane bits {bits}"),
        }
    }

    fn lane_vec_ty(&self, bits: u32) -> VectorType<'ctx> {
        self.int_ty_bits(bits).vec_type(128 / bits)
    }

    fn float_vec_ty(&self, bits: u32) -> VectorType<'ctx> {
        match bits {
            32 => self.ctx.f32_type().vec_type(4),
            64 => self.ctx.f64_type().vec_type(2),
            _ => unreachable!("float lane bits {bits}"),
        }
    }

    fn pop_vec(&mut self) -> TxResult<VectorValue<'ctx>> {
        match self.pop_val()? {
            BasicValueEnum::VectorValue(v) => Ok(v),
            _ => Err("expected v128 operand".to_string()),
        }
    }

    fn push_vec(&mut self, v: VectorValue<'ctx>) {
        self.push(v.as_basic_value_enum());
    }

    fn expect_int(v: BasicValueEnum<'ctx>) -> TxResult<IntValue<'ctx>> {
        match v {
            BasicValueEnum::IntValue(i) => Ok(i),
            _ => Err("expected int value".to_string()),
        }
    }

    fn expect_vec(v: BasicValueEnum<'ctx>) -> TxResult<VectorValue<'ctx>> {
        match v {
            BasicValueEnum::VectorValue(x) => Ok(x),
            _ => Err("expected vector value".to_string()),
        }
    }

    fn bc_vec(
        &mut self,
        v: VectorValue<'ctx>,
        ty: VectorType<'ctx>,
    ) -> TxResult<VectorValue<'ctx>> {
        let dest: BasicTypeEnum<'ctx> = ty.into();
        let r = Self::map(self.builder.build_bit_cast(v, dest, ""))?;
        Self::expect_vec(r)
    }

    fn as_int_lane(&mut self, v: VectorValue<'ctx>, bits: u32) -> TxResult<VectorValue<'ctx>> {
        self.bc_vec(v, self.lane_vec_ty(bits))
    }

    fn as_float_lane(&mut self, v: VectorValue<'ctx>, bits: u32) -> TxResult<VectorValue<'ctx>> {
        self.bc_vec(v, self.float_vec_ty(bits))
    }

    fn pop_int_lane(&mut self, bits: u32) -> TxResult<VectorValue<'ctx>> {
        let v = self.pop_vec()?;
        self.as_int_lane(v, bits)
    }

    fn pop_float_lane(&mut self, bits: u32) -> TxResult<VectorValue<'ctx>> {
        let v = self.pop_vec()?;
        self.as_float_lane(v, bits)
    }

    fn as_v128(&mut self, v: VectorValue<'ctx>) -> TxResult<VectorValue<'ctx>> {
        self.bc_vec(v, self.v128_ty())
    }

    fn vec_const_int(&self, bits: u32, lanes: u32, val: u64) -> VectorValue<'ctx> {
        let t = self.int_ty_bits(bits);
        let elems: Vec<IntValue<'ctx>> = (0..lanes).map(|_| t.const_int(val, false)).collect();
        VectorType::const_vector(&elems)
    }

    fn shuffle_mask(&self, mask: &[u32]) -> VectorValue<'ctx> {
        let elems: Vec<IntValue<'ctx>> = mask
            .iter()
            .map(|m| self.ctx.i32_type().const_int(*m as u64, false))
            .collect();
        VectorType::const_vector(&elems)
    }

    fn vec_shuffle(
        &mut self,
        a: VectorValue<'ctx>,
        b: VectorValue<'ctx>,
        mask: &[u32],
    ) -> TxResult<VectorValue<'ctx>> {
        let m = self.shuffle_mask(mask);
        Self::map(self.builder.build_shuffle_vector(a, b, m, ""))
    }

    /// Low or high half of a `total`-lane vector (same element type).
    fn shuffle_half(
        &mut self,
        v: VectorValue<'ctx>,
        total: u32,
        high: bool,
    ) -> TxResult<VectorValue<'ctx>> {
        let half = total / 2;
        let base = if high { half } else { 0 };
        let mask: Vec<u32> = (0..half).map(|i| base + i).collect();
        self.vec_shuffle(v, v, &mask)
    }

    fn splat_vec(
        &mut self,
        elem: BasicValueEnum<'ctx>,
        ty: VectorType<'ctx>,
    ) -> TxResult<VectorValue<'ctx>> {
        let lanes = ty.get_size() as usize;
        let ins = Self::map(self.builder.build_insert_element(
            ty.get_undef(),
            elem,
            self.ctx.i32_type().const_int(0, false),
            "",
        ))?;
        let mask = self.shuffle_mask(&vec![0; lanes]);
        Self::map(self.builder.build_shuffle_vector(ins, ins, mask, ""))
    }

    fn extract_lane(&mut self, v: VectorValue<'ctx>, lane: u32) -> TxResult<BasicValueEnum<'ctx>> {
        Self::map(self.builder.build_extract_element(
            v,
            self.ctx.i32_type().const_int(lane as u64, false),
            "",
        ))
    }

    fn insert_lane(
        &mut self,
        v: VectorValue<'ctx>,
        elem: BasicValueEnum<'ctx>,
        lane: u32,
    ) -> TxResult<VectorValue<'ctx>> {
        Self::map(self.builder.build_insert_element(
            v,
            elem,
            self.ctx.i32_type().const_int(lane as u64, false),
            "",
        ))
    }

    fn sel_vec(
        &mut self,
        cond: VectorValue<'ctx>,
        a: VectorValue<'ctx>,
        b: VectorValue<'ctx>,
    ) -> TxResult<VectorValue<'ctx>> {
        let r = Self::map(self.builder.build_select(cond, a, b, ""))?;
        Self::expect_vec(r)
    }

    /// Widen each lane to `dst_bits` (same lane count).
    fn vec_extend(
        &mut self,
        v: VectorValue<'ctx>,
        dst_bits: u32,
        lanes: u32,
        signed: bool,
    ) -> TxResult<VectorValue<'ctx>> {
        let dst = self.int_ty_bits(dst_bits).vec_type(lanes);
        if signed {
            Self::map(self.builder.build_int_s_extend(v, dst, ""))
        } else {
            Self::map(self.builder.build_int_z_extend(v, dst, ""))
        }
    }

    fn vec_trunc(
        &mut self,
        v: VectorValue<'ctx>,
        dst_bits: u32,
        lanes: u32,
    ) -> TxResult<VectorValue<'ctx>> {
        let dst = self.int_ty_bits(dst_bits).vec_type(lanes);
        Self::map(self.builder.build_int_truncate(v, dst, ""))
    }

    /// Saturating clamp of a signed source vector to the range of
    /// a `dst_bits` lane (signed dst: [min,max]; unsigned dst:
    /// [0, 2^dst-1] with signed compares on the source).
    fn vec_clamp_dst(
        &mut self,
        v: VectorValue<'ctx>,
        src_bits: u32,
        dst_bits: u32,
        dst_signed: bool,
        lanes: u32,
    ) -> TxResult<VectorValue<'ctx>> {
        let (lo, hi): (u64, u64) = if dst_signed {
            (
                (-(1i64 << (dst_bits - 1))) as u64,
                (1u64 << (dst_bits - 1)) - 1,
            )
        } else {
            (0, (1u64 << dst_bits) - 1)
        };
        let lov = self.vec_const_int(src_bits, lanes, lo);
        let hiv = self.vec_const_int(src_bits, lanes, hi);
        let ge = Self::map(
            self.builder
                .build_int_compare(IntPredicate::SGE, v, lov, ""),
        )?;
        let mid = self.sel_vec(ge, v, lov)?;
        let le = Self::map(
            self.builder
                .build_int_compare(IntPredicate::SLE, mid, hiv, ""),
        )?;
        self.sel_vec(le, mid, hiv)
    }

    fn vec_int_binop(&mut self, bits: u32, op: VecIntBin) -> TxResult<()> {
        let rhs = self.pop_vec()?;
        let lhs = self.pop_vec()?;
        let a = self.as_int_lane(lhs, bits)?;
        let b = self.as_int_lane(rhs, bits)?;
        let lanes = 128 / bits;
        let out: VectorValue<'ctx> = match op {
            VecIntBin::Add => Self::map(self.builder.build_int_add(a, b, ""))?,
            VecIntBin::Sub => Self::map(self.builder.build_int_sub(a, b, ""))?,
            VecIntBin::Mul => Self::map(self.builder.build_int_mul(a, b, ""))?,
            VecIntBin::MinS | VecIntBin::MinU | VecIntBin::MaxS | VecIntBin::MaxU => {
                let pred = match op {
                    VecIntBin::MinS => IntPredicate::SLT,
                    VecIntBin::MinU => IntPredicate::ULT,
                    VecIntBin::MaxS => IntPredicate::SGT,
                    _ => IntPredicate::UGT,
                };
                let c = Self::map(self.builder.build_int_compare(pred, a, b, ""))?;
                self.sel_vec(c, a, b)?
            }
            VecIntBin::AvgrU => {
                // Rounding average (a + b + 1) >>u 1 without lane
                // overflow: floor-avg (a&b) + ((a^b) >>u 1), plus
                // the low bit of (a^b) for the round-up.
                let and = Self::map(self.builder.build_and(a, b, ""))?;
                let xor = Self::map(self.builder.build_xor(a, b, ""))?;
                let one = self.vec_const_int(bits, lanes, 1);
                let shr = Self::map(self.builder.build_right_shift(xor, one, false, ""))?;
                let low = Self::map(self.builder.build_and(xor, one, ""))?;
                let floor = Self::map(self.builder.build_int_add(and, shr, ""))?;
                Self::map(self.builder.build_int_add(floor, low, ""))?
            }
            VecIntBin::AddSatS | VecIntBin::AddSatU | VecIntBin::SubSatS | VecIntBin::SubSatU => {
                let base = match op {
                    VecIntBin::AddSatS => "llvm.sadd.sat",
                    VecIntBin::AddSatU => "llvm.uadd.sat",
                    VecIntBin::SubSatS => "llvm.ssub.sat",
                    _ => "llvm.usub.sat",
                };
                let ty: BasicTypeEnum<'ctx> = self.lane_vec_ty(bits).into();
                let name = format!("{base}.{}", Self::ty_suffix(&ty)?);
                let r = self.intrinsic(
                    &name,
                    ty,
                    &[a.as_basic_value_enum(), b.as_basic_value_enum()],
                )?;
                Self::expect_vec(r)?
            }
        };
        let r = self.as_v128(out)?;
        self.push_vec(r);
        Ok(())
    }

    fn vec_int_cmp(&mut self, bits: u32, pred: IntPredicate) -> TxResult<()> {
        let rhs = self.pop_vec()?;
        let lhs = self.pop_vec()?;
        let a = self.as_int_lane(lhs, bits)?;
        let b = self.as_int_lane(rhs, bits)?;
        let c = Self::map(self.builder.build_int_compare(pred, a, b, ""))?;
        let ext = self.vec_extend(c, bits, 128 / bits, true)?;
        let r = self.as_v128(ext)?;
        self.push_vec(r);
        Ok(())
    }

    fn vec_float_binop(&mut self, bits: u32, op: VecFloatBin) -> TxResult<()> {
        let rhs = self.pop_vec()?;
        let lhs = self.pop_vec()?;
        let a = self.as_float_lane(lhs, bits)?;
        let b = self.as_float_lane(rhs, bits)?;
        let out: VectorValue<'ctx> = match op {
            VecFloatBin::Add => Self::map(self.builder.build_float_add(a, b, ""))?,
            VecFloatBin::Sub => Self::map(self.builder.build_float_sub(a, b, ""))?,
            VecFloatBin::Mul => Self::map(self.builder.build_float_mul(a, b, ""))?,
            VecFloatBin::Div => Self::map(self.builder.build_float_div(a, b, ""))?,
            VecFloatBin::Min | VecFloatBin::Max => {
                // NaN-propagating wasm min/max (llvm.minimum/maximum).
                let base = match op {
                    VecFloatBin::Min => "llvm.minimum",
                    _ => "llvm.maximum",
                };
                let ty: BasicTypeEnum<'ctx> = self.float_vec_ty(bits).into();
                let name = format!("{base}.{}", Self::ty_suffix(&ty)?);
                let r = self.intrinsic(
                    &name,
                    ty,
                    &[a.as_basic_value_enum(), b.as_basic_value_enum()],
                )?;
                Self::expect_vec(r)?
            }
            VecFloatBin::PMin | VecFloatBin::PMax => {
                // pmin(a,b) = b<a ? b : a; pmax(a,b) = b>a ? b : a.
                let pred = match op {
                    VecFloatBin::PMin => FloatPredicate::OLT,
                    _ => FloatPredicate::OGT,
                };
                let c = Self::map(self.builder.build_float_compare(pred, b, a, ""))?;
                self.sel_vec(c, b, a)?
            }
        };
        let r = self.as_v128(out)?;
        self.push_vec(r);
        Ok(())
    }

    fn vec_float_cmp(&mut self, bits: u32, pred: FloatPredicate) -> TxResult<()> {
        let rhs = self.pop_vec()?;
        let lhs = self.pop_vec()?;
        let a = self.as_float_lane(lhs, bits)?;
        let b = self.as_float_lane(rhs, bits)?;
        let c = Self::map(self.builder.build_float_compare(pred, a, b, ""))?;
        let ext = self.vec_extend(c, bits, 128 / bits, true)?;
        let f = self.bc_vec(ext, self.float_vec_ty(bits))?;
        let r = self.as_v128(f)?;
        self.push_vec(r);
        Ok(())
    }

    fn vec_float_unary(&mut self, bits: u32, op: VecFloatUnary) -> TxResult<()> {
        let v = self.pop_float_lane(bits)?;
        let out: VectorValue<'ctx> = match op {
            VecFloatUnary::Neg => Self::map(self.builder.build_float_neg(v, ""))?,
            _ => {
                let base = match op {
                    VecFloatUnary::Ceil => "llvm.ceil",
                    VecFloatUnary::Floor => "llvm.floor",
                    VecFloatUnary::Trunc => "llvm.trunc",
                    VecFloatUnary::Nearest => "llvm.rint",
                    VecFloatUnary::Abs => "llvm.fabs",
                    VecFloatUnary::Sqrt => "llvm.sqrt",
                    VecFloatUnary::Neg => unreachable!(),
                };
                let ty: BasicTypeEnum<'ctx> = self.float_vec_ty(bits).into();
                let name = format!("{base}.{}", Self::ty_suffix(&ty)?);
                let r = self.intrinsic(&name, ty, &[v.as_basic_value_enum()])?;
                Self::expect_vec(r)?
            }
        };
        let r = self.as_v128(out)?;
        self.push_vec(r);
        Ok(())
    }

    fn vec_int_unary(&mut self, bits: u32, op: VecIntUnary) -> TxResult<()> {
        let v = self.pop_int_lane(bits)?;
        let zero = self.lane_vec_ty(bits).const_zero();
        let out: VectorValue<'ctx> = match op {
            VecIntUnary::Neg => Self::map(self.builder.build_int_sub(zero, v, ""))?,
            VecIntUnary::Abs => {
                let neg = Self::map(self.builder.build_int_sub(zero, v, ""))?;
                let ge = Self::map(
                    self.builder
                        .build_int_compare(IntPredicate::SGE, v, zero, ""),
                )?;
                self.sel_vec(ge, v, neg)?
            }
            VecIntUnary::Popcnt => {
                let ty: BasicTypeEnum<'ctx> = self.lane_vec_ty(bits).into();
                let name = format!("llvm.ctpop.{}", Self::ty_suffix(&ty)?);
                let r = self.intrinsic(&name, ty, &[v.as_basic_value_enum()])?;
                Self::expect_vec(r)?
            }
        };
        let r = self.as_v128(out)?;
        self.push_vec(r);
        Ok(())
    }

    fn vec_shift(&mut self, bits: u32, op: VecShift) -> TxResult<()> {
        let count = self.pop_int()?;
        let masked = self.mask_shift(count, bits)?;
        let scalar_ty = self.int_ty_bits(bits);
        let scalar = if bits < 32 {
            Self::map(self.builder.build_int_truncate(masked, scalar_ty, ""))?
        } else if bits == 64 {
            Self::map(self.builder.build_int_z_extend(masked, scalar_ty, ""))?
        } else {
            masked
        };
        let sh = self.splat_vec(scalar.as_basic_value_enum(), self.lane_vec_ty(bits))?;
        let v = self.pop_int_lane(bits)?;
        let out: VectorValue<'ctx> = match op {
            VecShift::Shl => Self::map(self.builder.build_left_shift(v, sh, ""))?,
            VecShift::ShrS => Self::map(self.builder.build_right_shift(v, sh, true, ""))?,
            VecShift::ShrU => Self::map(self.builder.build_right_shift(v, sh, false, ""))?,
        };
        let r = self.as_v128(out)?;
        self.push_vec(r);
        Ok(())
    }

    fn vec_splat_int(&mut self, bits: u32) -> TxResult<()> {
        let s = self.pop_int()?;
        let scalar_ty = self.int_ty_bits(bits);
        let elem = match s.get_type().get_bit_width().cmp(&bits) {
            std::cmp::Ordering::Greater => {
                Self::map(self.builder.build_int_truncate(s, scalar_ty, ""))?
            }
            std::cmp::Ordering::Less => {
                Self::map(self.builder.build_int_z_extend(s, scalar_ty, ""))?
            }
            std::cmp::Ordering::Equal => s,
        };
        let r = self.splat_vec(elem.as_basic_value_enum(), self.lane_vec_ty(bits))?;
        let r = self.as_v128(r)?;
        self.push_vec(r);
        Ok(())
    }

    fn vec_splat_float(&mut self, bits: u32) -> TxResult<()> {
        let s = self.pop_float()?;
        let r = self.splat_vec(s.as_basic_value_enum(), self.float_vec_ty(bits))?;
        let r = self.as_v128(r)?;
        self.push_vec(r);
        Ok(())
    }

    fn vec_extract_int(&mut self, bits: u32, lane: u8, sign: Option<bool>) -> TxResult<()> {
        let v = self.pop_int_lane(bits)?;
        let e = Self::expect_int(self.extract_lane(v, lane as u32)?)?;
        let out = match (bits, sign) {
            (8, Some(true)) => {
                Self::map(self.builder.build_int_s_extend(e, self.ctx.i32_type(), ""))?
                    .as_basic_value_enum()
            }
            (8, Some(false)) => {
                Self::map(self.builder.build_int_z_extend(e, self.ctx.i32_type(), ""))?
                    .as_basic_value_enum()
            }
            (16, Some(true)) => {
                Self::map(self.builder.build_int_s_extend(e, self.ctx.i32_type(), ""))?
                    .as_basic_value_enum()
            }
            (16, Some(false)) => {
                Self::map(self.builder.build_int_z_extend(e, self.ctx.i32_type(), ""))?
                    .as_basic_value_enum()
            }
            _ => e.as_basic_value_enum(),
        };
        self.push(out);
        Ok(())
    }

    fn vec_replace_int(&mut self, bits: u32, lane: u8) -> TxResult<()> {
        let s = self.pop_int()?;
        let scalar_ty = self.int_ty_bits(bits);
        let elem = match s.get_type().get_bit_width().cmp(&bits) {
            std::cmp::Ordering::Greater => {
                Self::map(self.builder.build_int_truncate(s, scalar_ty, ""))?
            }
            std::cmp::Ordering::Less => {
                Self::map(self.builder.build_int_z_extend(s, scalar_ty, ""))?
            }
            std::cmp::Ordering::Equal => s,
        };
        let v = self.pop_int_lane(bits)?;
        let out = self.insert_lane(v, elem.as_basic_value_enum(), lane as u32)?;
        let r = self.as_v128(out)?;
        self.push_vec(r);
        Ok(())
    }

    fn vec_extract_float(&mut self, bits: u32, lane: u8) -> TxResult<()> {
        let v = self.pop_float_lane(bits)?;
        let e = self.extract_lane(v, lane as u32)?;
        self.push(e);
        Ok(())
    }

    fn vec_replace_float(&mut self, bits: u32, lane: u8) -> TxResult<()> {
        let s = self.pop_float()?;
        let v = self.pop_float_lane(bits)?;
        let out = self.insert_lane(v, s.as_basic_value_enum(), lane as u32)?;
        let r = self.as_v128(out)?;
        self.push_vec(r);
        Ok(())
    }

    fn vec_all_true(&mut self, bits: u32) -> TxResult<()> {
        let v = self.pop_int_lane(bits)?;
        let lane_ty = self.int_ty_bits(bits);
        let mut acc = self.ctx.bool_type().const_int(1, false);
        for i in 0..(128 / bits) {
            let e = Self::expect_int(self.extract_lane(v, i)?)?;
            let ne = Self::map(self.builder.build_int_compare(
                IntPredicate::NE,
                e,
                lane_ty.const_zero(),
                "",
            ))?;
            acc = Self::map(self.builder.build_and(acc, ne, ""))?;
        }
        self.push_zext_i32(acc)
    }

    fn vec_any_true(&mut self) -> TxResult<()> {
        let v = self.pop_vec()?;
        let mut acc = self.ctx.bool_type().const_int(0, false);
        for i in 0..16u32 {
            let e = Self::expect_int(self.extract_lane(v, i)?)?;
            let ne = Self::map(self.builder.build_int_compare(
                IntPredicate::NE,
                e,
                self.ctx.i8_type().const_zero(),
                "",
            ))?;
            acc = Self::map(self.builder.build_or(acc, ne, ""))?;
        }
        self.push_zext_i32(acc)
    }

    fn vec_bitmask(&mut self, bits: u32) -> TxResult<()> {
        let v = self.pop_int_lane(bits)?;
        let lane_ty = self.int_ty_bits(bits);
        let mut acc = self.ctx.i32_type().const_zero();
        for i in 0..(128 / bits) {
            let e = Self::expect_int(self.extract_lane(v, i)?)?;
            let lt = Self::map(self.builder.build_int_compare(
                IntPredicate::SLT,
                e,
                lane_ty.const_zero(),
                "",
            ))?;
            let z = Self::map(self.builder.build_int_z_extend(lt, self.ctx.i32_type(), ""))?;
            let sh = Self::map(self.builder.build_left_shift(
                z,
                self.ctx.i32_type().const_int(i as u64, false),
                "",
            ))?;
            acc = Self::map(self.builder.build_or(acc, sh, ""))?;
        }
        self.push(acc.as_basic_value_enum());
        Ok(())
    }

    fn vec_bitwise_bin(&mut self, op: VecBitBin) -> TxResult<()> {
        let b = self.pop_vec()?;
        let a = self.pop_vec()?;
        let out: VectorValue<'ctx> = match op {
            VecBitBin::And => Self::map(self.builder.build_and(a, b, ""))?,
            VecBitBin::Or => Self::map(self.builder.build_or(a, b, ""))?,
            VecBitBin::Xor => Self::map(self.builder.build_xor(a, b, ""))?,
            VecBitBin::AndNot => {
                let nb = Self::map(self.builder.build_not(b, ""))?;
                Self::map(self.builder.build_and(a, nb, ""))?
            }
        };
        self.push_vec(out);
        Ok(())
    }

    fn vec_bitselect(&mut self) -> TxResult<()> {
        let c = self.pop_vec()?;
        let b = self.pop_vec()?;
        let a = self.pop_vec()?;
        let ac = Self::map(self.builder.build_and(a, c, ""))?;
        let nc = Self::map(self.builder.build_not(c, ""))?;
        let bnc = Self::map(self.builder.build_and(b, nc, ""))?;
        let out = Self::map(self.builder.build_or(ac, bnc, ""))?;
        self.push_vec(out);
        Ok(())
    }

    fn vec_shuffle_op(&mut self, lanes: &[u8; 16]) -> TxResult<()> {
        let b = self.pop_vec()?;
        let a = self.pop_vec()?;
        let mask: Vec<u32> = lanes.iter().map(|l| *l as u32).collect();
        let out = self.vec_shuffle(a, b, &mask)?;
        self.push_vec(out);
        Ok(())
    }

    fn vec_swizzle(&mut self) -> TxResult<()> {
        let idxv = self.pop_vec()?;
        let a = self.pop_vec()?;
        let mut a_lanes = Vec::with_capacity(16);
        for i in 0..16u32 {
            a_lanes.push(Self::expect_int(self.extract_lane(a, i)?)?);
        }
        let mut out = self.v128_ty().const_zero();
        for i in 0..16u32 {
            let idx = Self::expect_int(self.extract_lane(idxv, i)?)?;
            let mut cur = self.ctx.i8_type().const_zero();
            for (j, av) in a_lanes.iter().enumerate().rev() {
                let eq = Self::map(self.builder.build_int_compare(
                    IntPredicate::EQ,
                    idx,
                    self.ctx.i8_type().const_int(j as u64, false),
                    "",
                ))?;
                cur = Self::expect_int(Self::map(self.builder.build_select(eq, *av, cur, ""))?)?;
            }
            out = self.insert_lane(out, cur.as_basic_value_enum(), i)?;
        }
        self.push_vec(out);
        Ok(())
    }

    fn vec_extend_op(&mut self, src_bits: u32, high: bool, signed: bool) -> TxResult<()> {
        let v = self.pop_int_lane(src_bits)?;
        let half = self.shuffle_half(v, 128 / src_bits, high)?;
        let dst_bits = src_bits * 2;
        let ext = self.vec_extend(half, dst_bits, 128 / dst_bits, signed)?;
        let r = self.as_v128(ext)?;
        self.push_vec(r);
        Ok(())
    }

    fn vec_extadd_pairwise(&mut self, src_bits: u32, signed: bool) -> TxResult<()> {
        let v = self.pop_int_lane(src_bits)?;
        let total = 128 / src_bits;
        let half = total / 2;
        let evens: Vec<u32> = (0..total).step_by(2).collect();
        let odds: Vec<u32> = (1..total).step_by(2).collect();
        let e = self.vec_shuffle(v, v, &evens)?;
        let o = self.vec_shuffle(v, v, &odds)?;
        let dst_bits = src_bits * 2;
        let ea = self.vec_extend(e, dst_bits, half, signed)?;
        let oa = self.vec_extend(o, dst_bits, half, signed)?;
        let out = Self::map(self.builder.build_int_add(ea, oa, ""))?;
        let r = self.as_v128(out)?;
        self.push_vec(r);
        Ok(())
    }

    fn vec_extmul(&mut self, src_bits: u32, high: bool, signed: bool) -> TxResult<()> {
        let b = self.pop_int_lane(src_bits)?;
        let a = self.pop_int_lane(src_bits)?;
        let total = 128 / src_bits;
        let ah = self.shuffle_half(a, total, high)?;
        let bh = self.shuffle_half(b, total, high)?;
        let dst_bits = src_bits * 2;
        let lanes = 128 / dst_bits;
        let ea = self.vec_extend(ah, dst_bits, lanes, signed)?;
        let eb = self.vec_extend(bh, dst_bits, lanes, signed)?;
        let out = Self::map(self.builder.build_int_mul(ea, eb, ""))?;
        let r = self.as_v128(out)?;
        self.push_vec(r);
        Ok(())
    }

    fn vec_dot_i16x8_s(&mut self) -> TxResult<()> {
        let b = self.pop_int_lane(16)?;
        let a = self.pop_int_lane(16)?;
        let evens = vec![0, 2, 4, 6];
        let odds = vec![1, 3, 5, 7];
        let a_sh = self.vec_shuffle(a, a, &evens)?;
        let ae = self.vec_extend(a_sh, 32, 4, true)?;
        let a_sh = self.vec_shuffle(a, a, &odds)?;
        let ao = self.vec_extend(a_sh, 32, 4, true)?;
        let b_sh = self.vec_shuffle(b, b, &evens)?;
        let be = self.vec_extend(b_sh, 32, 4, true)?;
        let b_sh = self.vec_shuffle(b, b, &odds)?;
        let bo = self.vec_extend(b_sh, 32, 4, true)?;
        let pe = Self::map(self.builder.build_int_mul(ae, be, ""))?;
        let po = Self::map(self.builder.build_int_mul(ao, bo, ""))?;
        let out = Self::map(self.builder.build_int_add(pe, po, ""))?;
        let r = self.as_v128(out)?;
        self.push_vec(r);
        Ok(())
    }

    fn vec_narrow(&mut self, src_bits: u32, signed: bool) -> TxResult<()> {
        let dst_bits = src_bits / 2;
        let src_lanes = 128 / src_bits;
        let dst_lanes = 128 / dst_bits;
        let b = self.pop_int_lane(src_bits)?;
        let a = self.pop_int_lane(src_bits)?;
        let ca = self.vec_clamp_dst(a, src_bits, dst_bits, signed, src_lanes)?;
        let cb = self.vec_clamp_dst(b, src_bits, dst_bits, signed, src_lanes)?;
        let ta = self.vec_trunc(ca, dst_bits, src_lanes)?;
        let tb = self.vec_trunc(cb, dst_bits, src_lanes)?;
        let mask: Vec<u32> = (0..dst_lanes).collect();
        let out = self.vec_shuffle(ta, tb, &mask)?;
        let r = self.as_v128(out)?;
        self.push_vec(r);
        Ok(())
    }

    fn vec_q15mulr_sat_s(&mut self) -> TxResult<()> {
        let b = self.pop_int_lane(16)?;
        let a = self.pop_int_lane(16)?;
        let ea = self.vec_extend(a, 32, 8, true)?;
        let eb = self.vec_extend(b, 32, 8, true)?;
        let prod = Self::map(self.builder.build_int_mul(ea, eb, ""))?;
        let round = self.vec_const_int(32, 8, 1 << 14);
        let summed = Self::map(self.builder.build_int_add(prod, round, ""))?;
        let shifted = Self::map(self.builder.build_right_shift(
            summed,
            self.vec_const_int(32, 8, 15),
            true,
            "",
        ))?;
        let clamped = self.vec_clamp_dst(shifted, 32, 16, true, 8)?;
        let out = self.vec_trunc(clamped, 16, 8)?;
        let r = self.as_v128(out)?;
        self.push_vec(r);
        Ok(())
    }

    fn vec_convert_i32x4_to_f32x4(&mut self, signed: bool) -> TxResult<()> {
        let v = self.pop_int_lane(32)?;
        let out: VectorValue<'ctx> = if signed {
            Self::map(
                self.builder
                    .build_signed_int_to_float(v, self.float_vec_ty(32), ""),
            )?
        } else {
            Self::map(
                self.builder
                    .build_unsigned_int_to_float(v, self.float_vec_ty(32), ""),
            )?
        };
        let r = self.as_v128(out)?;
        self.push_vec(r);
        Ok(())
    }

    fn vec_convert_low_i32x4_to_f64x2(&mut self, signed: bool) -> TxResult<()> {
        let v = self.pop_int_lane(32)?;
        let low = self.vec_shuffle(v, v, &[0, 1])?;
        let out: VectorValue<'ctx> = if signed {
            Self::map(
                self.builder
                    .build_signed_int_to_float(low, self.float_vec_ty(64), ""),
            )?
        } else {
            Self::map(
                self.builder
                    .build_unsigned_int_to_float(low, self.float_vec_ty(64), ""),
            )?
        };
        let r = self.as_v128(out)?;
        self.push_vec(r);
        Ok(())
    }

    fn vec_promote_low_f32x4(&mut self) -> TxResult<()> {
        let v = self.pop_float_lane(32)?;
        let low = self.vec_shuffle(v, v, &[0, 1])?;
        let out: VectorValue<'ctx> =
            Self::map(self.builder.build_float_ext(low, self.float_vec_ty(64), ""))?;
        let r = self.as_v128(out)?;
        self.push_vec(r);
        Ok(())
    }

    fn vec_demote_f64x2_zero(&mut self) -> TxResult<()> {
        let v = self.pop_float_lane(64)?;
        let t: VectorValue<'ctx> = Self::map(self.builder.build_float_trunc(
            v,
            self.ctx.f32_type().vec_type(2),
            "",
        ))?;
        // Widen <2 x f32> to <4 x f32> with zero high lanes.
        // (shufflevector operands must share one type, so this is
        // extract/insert, not a shuffle against a wider zero.)
        let mut out = self.ctx.f32_type().vec_type(4).const_zero();
        for lane in 0..2u32 {
            let e = self.extract_lane(t, lane)?;
            out = self.insert_lane(out, e, lane)?;
        }
        let r = self.as_v128(out)?;
        self.push_vec(r);
        Ok(())
    }

    fn vec_trunc_sat_f32x4(&mut self, signed: bool) -> TxResult<()> {
        let v = self.pop_float_lane(32)?;
        let src_ty: BasicTypeEnum<'ctx> = self.float_vec_ty(32).into();
        let dst_ty: BasicTypeEnum<'ctx> = self.lane_vec_ty(32).into();
        let base = if signed {
            "llvm.fptosi.sat"
        } else {
            "llvm.fptoui.sat"
        };
        let name = format!(
            "{}.{}.{}",
            base,
            Self::ty_suffix(&src_ty)?,
            Self::ty_suffix(&dst_ty)?
        );
        let r = self.intrinsic2(&name, dst_ty, src_ty, v.as_basic_value_enum())?;
        let r = self.as_v128(Self::expect_vec(r)?)?;
        self.push_vec(r);
        Ok(())
    }

    fn vec_trunc_sat_f64x2_zero(&mut self, signed: bool) -> TxResult<()> {
        let v = self.pop_float_lane(64)?;
        let src_ty: BasicTypeEnum<'ctx> = self.float_vec_ty(64).into();
        let dst2_ty: BasicTypeEnum<'ctx> = self.ctx.i32_type().vec_type(2).into();
        let base = if signed {
            "llvm.fptosi.sat"
        } else {
            "llvm.fptoui.sat"
        };
        let name = format!(
            "{}.{}.{}",
            base,
            Self::ty_suffix(&src_ty)?,
            Self::ty_suffix(&dst2_ty)?
        );
        let r = self.intrinsic2(&name, dst2_ty, src_ty, v.as_basic_value_enum())?;
        let rv = Self::expect_vec(r)?;
        // Widen <2 x i32> to <4 x i32> with zero high lanes
        // (extract/insert; see vec_demote_f64x2_zero).
        let mut out = self.lane_vec_ty(32).const_zero();
        for lane in 0..2u32 {
            let e = self.extract_lane(rv, lane)?;
            out = self.insert_lane(out, e, lane)?;
        }
        let r = self.as_v128(out)?;
        self.push_vec(r);
        Ok(())
    }

    // ----- milestone 5: SIMD memory (checked like scalar) -----

    fn checked_load_ty(
        &mut self,
        memarg: &MemArg,
        ty: BasicTypeEnum<'ctx>,
        bytes: u64,
    ) -> TxResult<BasicValueEnum<'ctx>> {
        let eff = self.effective_addr(memarg)?;
        // SIMD accesses keep explicit checks even under elision:
        // the backend may narrow a v128 load feeding a lane
        // extract to a single byte (measured), which would
        // silently succeed on a partially-OOB access that must
        // trap. Scalar full-width loads cannot narrow below
        // their access width at O0.
        self.guard_range(eff, self.ctx.i64_type().const_int(bytes, false))?;
        let ptr = self.mem_ptr(eff)?;
        let loaded = Self::map(self.builder.build_load(ty, ptr, "mem.load"))?;
        loaded
            .as_instruction_value()
            .ok_or_else(|| "load is not an instruction".to_string())?
            .set_alignment(1)
            .map_err(|e| e.to_string())?;
        Ok(loaded)
    }

    fn checked_store_ty(
        &mut self,
        memarg: &MemArg,
        bytes: u64,
        value: BasicValueEnum<'ctx>,
    ) -> TxResult<()> {
        let eff = self.effective_addr(memarg)?;
        self.guard_range(eff, self.ctx.i64_type().const_int(bytes, false))?;
        let ptr = self.mem_ptr(eff)?;
        let instr = Self::map(self.builder.build_store(ptr, value))?;
        instr.set_alignment(1).map_err(|e| e.to_string())?;
        Ok(())
    }

    fn checked_load_int(&mut self, memarg: &MemArg, bits: u32) -> TxResult<IntValue<'ctx>> {
        let ty: BasicTypeEnum<'ctx> = self.int_ty_bits(bits).into();
        let v = self.checked_load_ty(memarg, ty, (bits / 8) as u64)?;
        Self::expect_int(v)
    }

    fn do_v128_load(&mut self, memarg: &MemArg) -> TxResult<()> {
        let ty: BasicTypeEnum<'ctx> = self.v128_ty().into();
        let v = self.checked_load_ty(memarg, ty, 16)?;
        self.push(v);
        Ok(())
    }

    fn do_v128_store(&mut self, memarg: &MemArg) -> TxResult<()> {
        let v = self.pop_vec()?;
        self.checked_store_ty(memarg, 16, v.as_basic_value_enum())
    }

    fn do_v128_load_extend(
        &mut self,
        memarg: &MemArg,
        src_bits: u32,
        signed: bool,
    ) -> TxResult<()> {
        let lanes = 64 / src_bits;
        let ty: BasicTypeEnum<'ctx> = self.int_ty_bits(src_bits).vec_type(lanes).into();
        let v = Self::expect_vec(self.checked_load_ty(memarg, ty, 8)?)?;
        let ext = self.vec_extend(v, src_bits * 2, lanes, signed)?;
        let r = self.as_v128(ext)?;
        self.push_vec(r);
        Ok(())
    }

    fn do_v128_load_splat(&mut self, memarg: &MemArg, bits: u32) -> TxResult<()> {
        let s = self.checked_load_int(memarg, bits)?;
        let r = self.splat_vec(s.as_basic_value_enum(), self.lane_vec_ty(bits))?;
        let r = self.as_v128(r)?;
        self.push_vec(r);
        Ok(())
    }

    fn do_v128_load_zero(&mut self, memarg: &MemArg, bits: u32) -> TxResult<()> {
        let s = self.checked_load_int(memarg, bits)?;
        let zero = self.lane_vec_ty(bits).const_zero();
        let out = self.insert_lane(zero, s.as_basic_value_enum(), 0)?;
        let r = self.as_v128(out)?;
        self.push_vec(r);
        Ok(())
    }

    fn do_v128_load_lane(&mut self, memarg: &MemArg, bits: u32, lane: u8) -> TxResult<()> {
        let vec = self.pop_vec()?;
        let s = self.checked_load_int(memarg, bits)?;
        let lv = self.as_int_lane(vec, bits)?;
        let out = self.insert_lane(lv, s.as_basic_value_enum(), lane as u32)?;
        let r = self.as_v128(out)?;
        self.push_vec(r);
        Ok(())
    }

    fn do_v128_store_lane(&mut self, memarg: &MemArg, bits: u32, lane: u8) -> TxResult<()> {
        let vec = self.pop_vec()?;
        let lv = self.as_int_lane(vec, bits)?;
        let s = Self::expect_int(self.extract_lane(lv, lane as u32)?)?;
        self.checked_store_ty(memarg, (bits / 8) as u64, s.as_basic_value_enum())
    }

    /// Milestone-5 SIMD dispatch. Returns `true` when the operator
    /// was handled here; relaxed-SIMD operators stay unsupported
    /// (none occur in the pinned module, census 2026-12-09) and
    /// fall through to the generic unsupported error.
    #[allow(clippy::too_many_lines)]
    fn do_simd(&mut self, op: &Operator) -> TxResult<bool> {
        use Operator::*;
        Ok(match op {
            V128Const { value } => {
                let elems: Vec<IntValue<'ctx>> = value
                    .bytes()
                    .iter()
                    .map(|b| self.ctx.i8_type().const_int(*b as u64, false))
                    .collect();
                self.push_vec(VectorType::const_vector(&elems));
                true
            }
            V128Load { memarg } => {
                self.do_v128_load(memarg)?;
                true
            }
            V128Store { memarg } => {
                self.do_v128_store(memarg)?;
                true
            }
            V128Load8x8S { memarg } => {
                self.do_v128_load_extend(memarg, 8, true)?;
                true
            }
            V128Load8x8U { memarg } => {
                self.do_v128_load_extend(memarg, 8, false)?;
                true
            }
            V128Load16x4S { memarg } => {
                self.do_v128_load_extend(memarg, 16, true)?;
                true
            }
            V128Load16x4U { memarg } => {
                self.do_v128_load_extend(memarg, 16, false)?;
                true
            }
            V128Load32x2S { memarg } => {
                self.do_v128_load_extend(memarg, 32, true)?;
                true
            }
            V128Load32x2U { memarg } => {
                self.do_v128_load_extend(memarg, 32, false)?;
                true
            }
            V128Load8Splat { memarg } => {
                self.do_v128_load_splat(memarg, 8)?;
                true
            }
            V128Load16Splat { memarg } => {
                self.do_v128_load_splat(memarg, 16)?;
                true
            }
            V128Load32Splat { memarg } => {
                self.do_v128_load_splat(memarg, 32)?;
                true
            }
            V128Load64Splat { memarg } => {
                self.do_v128_load_splat(memarg, 64)?;
                true
            }
            V128Load32Zero { memarg } => {
                self.do_v128_load_zero(memarg, 32)?;
                true
            }
            V128Load64Zero { memarg } => {
                self.do_v128_load_zero(memarg, 64)?;
                true
            }
            V128Load8Lane { memarg, lane } => {
                self.do_v128_load_lane(memarg, 8, *lane)?;
                true
            }
            V128Load16Lane { memarg, lane } => {
                self.do_v128_load_lane(memarg, 16, *lane)?;
                true
            }
            V128Load32Lane { memarg, lane } => {
                self.do_v128_load_lane(memarg, 32, *lane)?;
                true
            }
            V128Load64Lane { memarg, lane } => {
                self.do_v128_load_lane(memarg, 64, *lane)?;
                true
            }
            V128Store8Lane { memarg, lane } => {
                self.do_v128_store_lane(memarg, 8, *lane)?;
                true
            }
            V128Store16Lane { memarg, lane } => {
                self.do_v128_store_lane(memarg, 16, *lane)?;
                true
            }
            V128Store32Lane { memarg, lane } => {
                self.do_v128_store_lane(memarg, 32, *lane)?;
                true
            }
            V128Store64Lane { memarg, lane } => {
                self.do_v128_store_lane(memarg, 64, *lane)?;
                true
            }
            I8x16Shuffle { lanes } => {
                self.vec_shuffle_op(lanes)?;
                true
            }
            I8x16Swizzle => {
                self.vec_swizzle()?;
                true
            }
            I8x16Splat => {
                self.vec_splat_int(8)?;
                true
            }
            I16x8Splat => {
                self.vec_splat_int(16)?;
                true
            }
            I32x4Splat => {
                self.vec_splat_int(32)?;
                true
            }
            I64x2Splat => {
                self.vec_splat_int(64)?;
                true
            }
            F32x4Splat => {
                self.vec_splat_float(32)?;
                true
            }
            F64x2Splat => {
                self.vec_splat_float(64)?;
                true
            }
            I8x16ExtractLaneS { lane } => {
                self.vec_extract_int(8, *lane, Some(true))?;
                true
            }
            I8x16ExtractLaneU { lane } => {
                self.vec_extract_int(8, *lane, Some(false))?;
                true
            }
            I16x8ExtractLaneS { lane } => {
                self.vec_extract_int(16, *lane, Some(true))?;
                true
            }
            I16x8ExtractLaneU { lane } => {
                self.vec_extract_int(16, *lane, Some(false))?;
                true
            }
            I32x4ExtractLane { lane } => {
                self.vec_extract_int(32, *lane, None)?;
                true
            }
            I64x2ExtractLane { lane } => {
                self.vec_extract_int(64, *lane, None)?;
                true
            }
            F32x4ExtractLane { lane } => {
                self.vec_extract_float(32, *lane)?;
                true
            }
            F64x2ExtractLane { lane } => {
                self.vec_extract_float(64, *lane)?;
                true
            }
            I8x16ReplaceLane { lane } => {
                self.vec_replace_int(8, *lane)?;
                true
            }
            I16x8ReplaceLane { lane } => {
                self.vec_replace_int(16, *lane)?;
                true
            }
            I32x4ReplaceLane { lane } => {
                self.vec_replace_int(32, *lane)?;
                true
            }
            I64x2ReplaceLane { lane } => {
                self.vec_replace_int(64, *lane)?;
                true
            }
            F32x4ReplaceLane { lane } => {
                self.vec_replace_float(32, *lane)?;
                true
            }
            F64x2ReplaceLane { lane } => {
                self.vec_replace_float(64, *lane)?;
                true
            }
            V128Not => {
                let v = self.pop_vec()?;
                let out = Self::map(self.builder.build_not(v, ""))?;
                self.push_vec(out);
                true
            }
            V128And => {
                self.vec_bitwise_bin(VecBitBin::And)?;
                true
            }
            V128Or => {
                self.vec_bitwise_bin(VecBitBin::Or)?;
                true
            }
            V128Xor => {
                self.vec_bitwise_bin(VecBitBin::Xor)?;
                true
            }
            V128AndNot => {
                self.vec_bitwise_bin(VecBitBin::AndNot)?;
                true
            }
            V128Bitselect => {
                self.vec_bitselect()?;
                true
            }
            V128AnyTrue => {
                self.vec_any_true()?;
                true
            }
            // i8x16
            I8x16Eq => {
                self.vec_int_cmp(8, IntPredicate::EQ)?;
                true
            }
            I8x16Ne => {
                self.vec_int_cmp(8, IntPredicate::NE)?;
                true
            }
            I8x16LtS => {
                self.vec_int_cmp(8, IntPredicate::SLT)?;
                true
            }
            I8x16LtU => {
                self.vec_int_cmp(8, IntPredicate::ULT)?;
                true
            }
            I8x16GtS => {
                self.vec_int_cmp(8, IntPredicate::SGT)?;
                true
            }
            I8x16GtU => {
                self.vec_int_cmp(8, IntPredicate::UGT)?;
                true
            }
            I8x16LeS => {
                self.vec_int_cmp(8, IntPredicate::SLE)?;
                true
            }
            I8x16LeU => {
                self.vec_int_cmp(8, IntPredicate::ULE)?;
                true
            }
            I8x16GeS => {
                self.vec_int_cmp(8, IntPredicate::SGE)?;
                true
            }
            I8x16GeU => {
                self.vec_int_cmp(8, IntPredicate::UGE)?;
                true
            }
            I8x16Abs => {
                self.vec_int_unary(8, VecIntUnary::Abs)?;
                true
            }
            I8x16Neg => {
                self.vec_int_unary(8, VecIntUnary::Neg)?;
                true
            }
            I8x16Popcnt => {
                self.vec_int_unary(8, VecIntUnary::Popcnt)?;
                true
            }
            I8x16AllTrue => {
                self.vec_all_true(8)?;
                true
            }
            I8x16Bitmask => {
                self.vec_bitmask(8)?;
                true
            }
            I8x16Shl => {
                self.vec_shift(8, VecShift::Shl)?;
                true
            }
            I8x16ShrS => {
                self.vec_shift(8, VecShift::ShrS)?;
                true
            }
            I8x16ShrU => {
                self.vec_shift(8, VecShift::ShrU)?;
                true
            }
            I8x16Add => {
                self.vec_int_binop(8, VecIntBin::Add)?;
                true
            }
            I8x16AddSatS => {
                self.vec_int_binop(8, VecIntBin::AddSatS)?;
                true
            }
            I8x16AddSatU => {
                self.vec_int_binop(8, VecIntBin::AddSatU)?;
                true
            }
            I8x16Sub => {
                self.vec_int_binop(8, VecIntBin::Sub)?;
                true
            }
            I8x16SubSatS => {
                self.vec_int_binop(8, VecIntBin::SubSatS)?;
                true
            }
            I8x16SubSatU => {
                self.vec_int_binop(8, VecIntBin::SubSatU)?;
                true
            }
            I8x16MinS => {
                self.vec_int_binop(8, VecIntBin::MinS)?;
                true
            }
            I8x16MinU => {
                self.vec_int_binop(8, VecIntBin::MinU)?;
                true
            }
            I8x16MaxS => {
                self.vec_int_binop(8, VecIntBin::MaxS)?;
                true
            }
            I8x16MaxU => {
                self.vec_int_binop(8, VecIntBin::MaxU)?;
                true
            }
            I8x16AvgrU => {
                self.vec_int_binop(8, VecIntBin::AvgrU)?;
                true
            }
            I8x16NarrowI16x8S => {
                self.vec_narrow(16, true)?;
                true
            }
            I8x16NarrowI16x8U => {
                self.vec_narrow(16, false)?;
                true
            }
            // i16x8
            I16x8Eq => {
                self.vec_int_cmp(16, IntPredicate::EQ)?;
                true
            }
            I16x8Ne => {
                self.vec_int_cmp(16, IntPredicate::NE)?;
                true
            }
            I16x8LtS => {
                self.vec_int_cmp(16, IntPredicate::SLT)?;
                true
            }
            I16x8LtU => {
                self.vec_int_cmp(16, IntPredicate::ULT)?;
                true
            }
            I16x8GtS => {
                self.vec_int_cmp(16, IntPredicate::SGT)?;
                true
            }
            I16x8GtU => {
                self.vec_int_cmp(16, IntPredicate::UGT)?;
                true
            }
            I16x8LeS => {
                self.vec_int_cmp(16, IntPredicate::SLE)?;
                true
            }
            I16x8LeU => {
                self.vec_int_cmp(16, IntPredicate::ULE)?;
                true
            }
            I16x8GeS => {
                self.vec_int_cmp(16, IntPredicate::SGE)?;
                true
            }
            I16x8GeU => {
                self.vec_int_cmp(16, IntPredicate::UGE)?;
                true
            }
            I16x8Abs => {
                self.vec_int_unary(16, VecIntUnary::Abs)?;
                true
            }
            I16x8Neg => {
                self.vec_int_unary(16, VecIntUnary::Neg)?;
                true
            }
            I16x8Q15MulrSatS => {
                self.vec_q15mulr_sat_s()?;
                true
            }
            I16x8AllTrue => {
                self.vec_all_true(16)?;
                true
            }
            I16x8Bitmask => {
                self.vec_bitmask(16)?;
                true
            }
            I16x8Shl => {
                self.vec_shift(16, VecShift::Shl)?;
                true
            }
            I16x8ShrS => {
                self.vec_shift(16, VecShift::ShrS)?;
                true
            }
            I16x8ShrU => {
                self.vec_shift(16, VecShift::ShrU)?;
                true
            }
            I16x8Add => {
                self.vec_int_binop(16, VecIntBin::Add)?;
                true
            }
            I16x8AddSatS => {
                self.vec_int_binop(16, VecIntBin::AddSatS)?;
                true
            }
            I16x8AddSatU => {
                self.vec_int_binop(16, VecIntBin::AddSatU)?;
                true
            }
            I16x8Sub => {
                self.vec_int_binop(16, VecIntBin::Sub)?;
                true
            }
            I16x8SubSatS => {
                self.vec_int_binop(16, VecIntBin::SubSatS)?;
                true
            }
            I16x8SubSatU => {
                self.vec_int_binop(16, VecIntBin::SubSatU)?;
                true
            }
            I16x8Mul => {
                self.vec_int_binop(16, VecIntBin::Mul)?;
                true
            }
            I16x8MinS => {
                self.vec_int_binop(16, VecIntBin::MinS)?;
                true
            }
            I16x8MinU => {
                self.vec_int_binop(16, VecIntBin::MinU)?;
                true
            }
            I16x8MaxS => {
                self.vec_int_binop(16, VecIntBin::MaxS)?;
                true
            }
            I16x8MaxU => {
                self.vec_int_binop(16, VecIntBin::MaxU)?;
                true
            }
            I16x8AvgrU => {
                self.vec_int_binop(16, VecIntBin::AvgrU)?;
                true
            }
            I16x8NarrowI32x4S => {
                self.vec_narrow(32, true)?;
                true
            }
            I16x8NarrowI32x4U => {
                self.vec_narrow(32, false)?;
                true
            }
            I16x8ExtendLowI8x16S => {
                self.vec_extend_op(8, false, true)?;
                true
            }
            I16x8ExtendHighI8x16S => {
                self.vec_extend_op(8, true, true)?;
                true
            }
            I16x8ExtendLowI8x16U => {
                self.vec_extend_op(8, false, false)?;
                true
            }
            I16x8ExtendHighI8x16U => {
                self.vec_extend_op(8, true, false)?;
                true
            }
            I16x8ExtAddPairwiseI8x16S => {
                self.vec_extadd_pairwise(8, true)?;
                true
            }
            I16x8ExtAddPairwiseI8x16U => {
                self.vec_extadd_pairwise(8, false)?;
                true
            }
            I16x8ExtMulLowI8x16S => {
                self.vec_extmul(8, false, true)?;
                true
            }
            I16x8ExtMulHighI8x16S => {
                self.vec_extmul(8, true, true)?;
                true
            }
            I16x8ExtMulLowI8x16U => {
                self.vec_extmul(8, false, false)?;
                true
            }
            I16x8ExtMulHighI8x16U => {
                self.vec_extmul(8, true, false)?;
                true
            }
            // i32x4
            I32x4Eq => {
                self.vec_int_cmp(32, IntPredicate::EQ)?;
                true
            }
            I32x4Ne => {
                self.vec_int_cmp(32, IntPredicate::NE)?;
                true
            }
            I32x4LtS => {
                self.vec_int_cmp(32, IntPredicate::SLT)?;
                true
            }
            I32x4LtU => {
                self.vec_int_cmp(32, IntPredicate::ULT)?;
                true
            }
            I32x4GtS => {
                self.vec_int_cmp(32, IntPredicate::SGT)?;
                true
            }
            I32x4GtU => {
                self.vec_int_cmp(32, IntPredicate::UGT)?;
                true
            }
            I32x4LeS => {
                self.vec_int_cmp(32, IntPredicate::SLE)?;
                true
            }
            I32x4LeU => {
                self.vec_int_cmp(32, IntPredicate::ULE)?;
                true
            }
            I32x4GeS => {
                self.vec_int_cmp(32, IntPredicate::SGE)?;
                true
            }
            I32x4GeU => {
                self.vec_int_cmp(32, IntPredicate::UGE)?;
                true
            }
            I32x4Abs => {
                self.vec_int_unary(32, VecIntUnary::Abs)?;
                true
            }
            I32x4Neg => {
                self.vec_int_unary(32, VecIntUnary::Neg)?;
                true
            }
            I32x4AllTrue => {
                self.vec_all_true(32)?;
                true
            }
            I32x4Bitmask => {
                self.vec_bitmask(32)?;
                true
            }
            I32x4Shl => {
                self.vec_shift(32, VecShift::Shl)?;
                true
            }
            I32x4ShrS => {
                self.vec_shift(32, VecShift::ShrS)?;
                true
            }
            I32x4ShrU => {
                self.vec_shift(32, VecShift::ShrU)?;
                true
            }
            I32x4Add => {
                self.vec_int_binop(32, VecIntBin::Add)?;
                true
            }
            I32x4Sub => {
                self.vec_int_binop(32, VecIntBin::Sub)?;
                true
            }
            I32x4Mul => {
                self.vec_int_binop(32, VecIntBin::Mul)?;
                true
            }
            I32x4MinS => {
                self.vec_int_binop(32, VecIntBin::MinS)?;
                true
            }
            I32x4MinU => {
                self.vec_int_binop(32, VecIntBin::MinU)?;
                true
            }
            I32x4MaxS => {
                self.vec_int_binop(32, VecIntBin::MaxS)?;
                true
            }
            I32x4MaxU => {
                self.vec_int_binop(32, VecIntBin::MaxU)?;
                true
            }
            I32x4DotI16x8S => {
                self.vec_dot_i16x8_s()?;
                true
            }
            I32x4ExtendLowI16x8S => {
                self.vec_extend_op(16, false, true)?;
                true
            }
            I32x4ExtendHighI16x8S => {
                self.vec_extend_op(16, true, true)?;
                true
            }
            I32x4ExtendLowI16x8U => {
                self.vec_extend_op(16, false, false)?;
                true
            }
            I32x4ExtendHighI16x8U => {
                self.vec_extend_op(16, true, false)?;
                true
            }
            I32x4ExtAddPairwiseI16x8S => {
                self.vec_extadd_pairwise(16, true)?;
                true
            }
            I32x4ExtAddPairwiseI16x8U => {
                self.vec_extadd_pairwise(16, false)?;
                true
            }
            I32x4ExtMulLowI16x8S => {
                self.vec_extmul(16, false, true)?;
                true
            }
            I32x4ExtMulHighI16x8S => {
                self.vec_extmul(16, true, true)?;
                true
            }
            I32x4ExtMulLowI16x8U => {
                self.vec_extmul(16, false, false)?;
                true
            }
            I32x4ExtMulHighI16x8U => {
                self.vec_extmul(16, true, false)?;
                true
            }
            // i64x2
            I64x2Eq => {
                self.vec_int_cmp(64, IntPredicate::EQ)?;
                true
            }
            I64x2Ne => {
                self.vec_int_cmp(64, IntPredicate::NE)?;
                true
            }
            I64x2LtS => {
                self.vec_int_cmp(64, IntPredicate::SLT)?;
                true
            }
            I64x2GtS => {
                self.vec_int_cmp(64, IntPredicate::SGT)?;
                true
            }
            I64x2LeS => {
                self.vec_int_cmp(64, IntPredicate::SLE)?;
                true
            }
            I64x2GeS => {
                self.vec_int_cmp(64, IntPredicate::SGE)?;
                true
            }
            I64x2Abs => {
                self.vec_int_unary(64, VecIntUnary::Abs)?;
                true
            }
            I64x2Neg => {
                self.vec_int_unary(64, VecIntUnary::Neg)?;
                true
            }
            I64x2AllTrue => {
                self.vec_all_true(64)?;
                true
            }
            I64x2Bitmask => {
                self.vec_bitmask(64)?;
                true
            }
            I64x2Shl => {
                self.vec_shift(64, VecShift::Shl)?;
                true
            }
            I64x2ShrS => {
                self.vec_shift(64, VecShift::ShrS)?;
                true
            }
            I64x2ShrU => {
                self.vec_shift(64, VecShift::ShrU)?;
                true
            }
            I64x2Add => {
                self.vec_int_binop(64, VecIntBin::Add)?;
                true
            }
            I64x2Sub => {
                self.vec_int_binop(64, VecIntBin::Sub)?;
                true
            }
            I64x2Mul => {
                self.vec_int_binop(64, VecIntBin::Mul)?;
                true
            }
            I64x2ExtendLowI32x4S => {
                self.vec_extend_op(32, false, true)?;
                true
            }
            I64x2ExtendHighI32x4S => {
                self.vec_extend_op(32, true, true)?;
                true
            }
            I64x2ExtendLowI32x4U => {
                self.vec_extend_op(32, false, false)?;
                true
            }
            I64x2ExtendHighI32x4U => {
                self.vec_extend_op(32, true, false)?;
                true
            }
            I64x2ExtMulLowI32x4S => {
                self.vec_extmul(32, false, true)?;
                true
            }
            I64x2ExtMulHighI32x4S => {
                self.vec_extmul(32, true, true)?;
                true
            }
            I64x2ExtMulLowI32x4U => {
                self.vec_extmul(32, false, false)?;
                true
            }
            I64x2ExtMulHighI32x4U => {
                self.vec_extmul(32, true, false)?;
                true
            }
            // f32x4
            F32x4Eq => {
                self.vec_float_cmp(32, FloatPredicate::OEQ)?;
                true
            }
            F32x4Ne => {
                self.vec_float_cmp(32, FloatPredicate::ONE)?;
                true
            }
            F32x4Lt => {
                self.vec_float_cmp(32, FloatPredicate::OLT)?;
                true
            }
            F32x4Gt => {
                self.vec_float_cmp(32, FloatPredicate::OGT)?;
                true
            }
            F32x4Le => {
                self.vec_float_cmp(32, FloatPredicate::OLE)?;
                true
            }
            F32x4Ge => {
                self.vec_float_cmp(32, FloatPredicate::OGE)?;
                true
            }
            F32x4Ceil => {
                self.vec_float_unary(32, VecFloatUnary::Ceil)?;
                true
            }
            F32x4Floor => {
                self.vec_float_unary(32, VecFloatUnary::Floor)?;
                true
            }
            F32x4Trunc => {
                self.vec_float_unary(32, VecFloatUnary::Trunc)?;
                true
            }
            F32x4Nearest => {
                self.vec_float_unary(32, VecFloatUnary::Nearest)?;
                true
            }
            F32x4Abs => {
                self.vec_float_unary(32, VecFloatUnary::Abs)?;
                true
            }
            F32x4Neg => {
                self.vec_float_unary(32, VecFloatUnary::Neg)?;
                true
            }
            F32x4Sqrt => {
                self.vec_float_unary(32, VecFloatUnary::Sqrt)?;
                true
            }
            F32x4Add => {
                self.vec_float_binop(32, VecFloatBin::Add)?;
                true
            }
            F32x4Sub => {
                self.vec_float_binop(32, VecFloatBin::Sub)?;
                true
            }
            F32x4Mul => {
                self.vec_float_binop(32, VecFloatBin::Mul)?;
                true
            }
            F32x4Div => {
                self.vec_float_binop(32, VecFloatBin::Div)?;
                true
            }
            F32x4Min => {
                self.vec_float_binop(32, VecFloatBin::Min)?;
                true
            }
            F32x4Max => {
                self.vec_float_binop(32, VecFloatBin::Max)?;
                true
            }
            F32x4PMin => {
                self.vec_float_binop(32, VecFloatBin::PMin)?;
                true
            }
            F32x4PMax => {
                self.vec_float_binop(32, VecFloatBin::PMax)?;
                true
            }
            // f64x2
            F64x2Eq => {
                self.vec_float_cmp(64, FloatPredicate::OEQ)?;
                true
            }
            F64x2Ne => {
                self.vec_float_cmp(64, FloatPredicate::ONE)?;
                true
            }
            F64x2Lt => {
                self.vec_float_cmp(64, FloatPredicate::OLT)?;
                true
            }
            F64x2Gt => {
                self.vec_float_cmp(64, FloatPredicate::OGT)?;
                true
            }
            F64x2Le => {
                self.vec_float_cmp(64, FloatPredicate::OLE)?;
                true
            }
            F64x2Ge => {
                self.vec_float_cmp(64, FloatPredicate::OGE)?;
                true
            }
            F64x2Ceil => {
                self.vec_float_unary(64, VecFloatUnary::Ceil)?;
                true
            }
            F64x2Floor => {
                self.vec_float_unary(64, VecFloatUnary::Floor)?;
                true
            }
            F64x2Trunc => {
                self.vec_float_unary(64, VecFloatUnary::Trunc)?;
                true
            }
            F64x2Nearest => {
                self.vec_float_unary(64, VecFloatUnary::Nearest)?;
                true
            }
            F64x2Abs => {
                self.vec_float_unary(64, VecFloatUnary::Abs)?;
                true
            }
            F64x2Neg => {
                self.vec_float_unary(64, VecFloatUnary::Neg)?;
                true
            }
            F64x2Sqrt => {
                self.vec_float_unary(64, VecFloatUnary::Sqrt)?;
                true
            }
            F64x2Add => {
                self.vec_float_binop(64, VecFloatBin::Add)?;
                true
            }
            F64x2Sub => {
                self.vec_float_binop(64, VecFloatBin::Sub)?;
                true
            }
            F64x2Mul => {
                self.vec_float_binop(64, VecFloatBin::Mul)?;
                true
            }
            F64x2Div => {
                self.vec_float_binop(64, VecFloatBin::Div)?;
                true
            }
            F64x2Min => {
                self.vec_float_binop(64, VecFloatBin::Min)?;
                true
            }
            F64x2Max => {
                self.vec_float_binop(64, VecFloatBin::Max)?;
                true
            }
            F64x2PMin => {
                self.vec_float_binop(64, VecFloatBin::PMin)?;
                true
            }
            F64x2PMax => {
                self.vec_float_binop(64, VecFloatBin::PMax)?;
                true
            }
            // conversions between lanes
            I32x4TruncSatF32x4S => {
                self.vec_trunc_sat_f32x4(true)?;
                true
            }
            I32x4TruncSatF32x4U => {
                self.vec_trunc_sat_f32x4(false)?;
                true
            }
            F32x4ConvertI32x4S => {
                self.vec_convert_i32x4_to_f32x4(true)?;
                true
            }
            F32x4ConvertI32x4U => {
                self.vec_convert_i32x4_to_f32x4(false)?;
                true
            }
            I32x4TruncSatF64x2SZero => {
                self.vec_trunc_sat_f64x2_zero(true)?;
                true
            }
            I32x4TruncSatF64x2UZero => {
                self.vec_trunc_sat_f64x2_zero(false)?;
                true
            }
            F64x2ConvertLowI32x4S => {
                self.vec_convert_low_i32x4_to_f64x2(true)?;
                true
            }
            F64x2ConvertLowI32x4U => {
                self.vec_convert_low_i32x4_to_f64x2(false)?;
                true
            }
            F32x4DemoteF64x2Zero => {
                self.vec_demote_f64x2_zero()?;
                true
            }
            F64x2PromoteLowF32x4 => {
                self.vec_promote_low_f32x4()?;
                true
            }
            _ => false,
        })
    }

    fn run(&mut self, body: &FunctionBody) -> TxResult<()> {
        let mut ops = body.get_operators_reader().map_err(|e| e.to_string())?;
        while !ops.eof() {
            let op = ops.read().map_err(|e| e.to_string())?;
            // Structural control is processed in dead code too;
            // everything else is skipped while unreachable.
            match &op {
                Operator::Block { blockty } => {
                    self.enter_block(blockty)?;
                    continue;
                }
                Operator::Loop { blockty } => {
                    self.enter_loop(blockty)?;
                    continue;
                }
                Operator::If { blockty } => {
                    self.enter_if(blockty)?;
                    continue;
                }
                Operator::TryTable { try_table } => {
                    self.enter_try_table(try_table)?;
                    continue;
                }
                Operator::Else => {
                    self.handle_else()?;
                    continue;
                }
                Operator::End => {
                    self.handle_end()?;
                    continue;
                }
                _ => {}
            }
            if self.unreachable {
                continue;
            }
            if self.do_simd(&op)? {
                continue;
            }
            if self.do_atomic(&op)? {
                continue;
            }
            match op {
                Operator::Unreachable => {
                    Self::map(self.builder.build_unreachable())?;
                    let base = self.frames.last().map(|f| f.base_height).unwrap_or(0);
                    self.stack.truncate(base);
                    self.unreachable = true;
                }
                Operator::Nop => {}
                Operator::Br { relative_depth } => self.do_br(relative_depth)?,
                Operator::BrIf { relative_depth } => {
                    let cond = self.pop_int()?;
                    let cond1 = Self::map(self.builder.build_int_compare(
                        IntPredicate::NE,
                        cond,
                        self.ctx.i32_type().const_zero(),
                        "",
                    ))?;
                    let idx = self.frame_index(relative_depth)?;
                    let exits = self.eh_exits(idx);
                    let fall = self.append_bb("br_if.fall");
                    if exits.is_empty() {
                        let target = self.record_branch(idx)?;
                        Self::map(self.builder.build_conditional_branch(cond1, target, fall))?;
                    } else {
                        // Taken path exits try regions: pop handlers
                        // in a trampoline; the fall-through keeps them.
                        let pop_bb = self.append_bb("br_if.ehpop");
                        Self::map(self.builder.build_conditional_branch(cond1, pop_bb, fall))?;
                        self.position(pop_bb);
                        for site in &exits {
                            self.eh_pop_site(site)?;
                        }
                        let target = self.record_branch(idx)?;
                        Self::map(self.builder.build_unconditional_branch(target))?;
                    }
                    self.position(fall);
                }
                Operator::BrTable { targets } => {
                    let index = self.pop_int()?;
                    let default = targets.default();
                    let mut depths: Vec<u32> = targets
                        .targets()
                        .collect::<Result<Vec<_>, _>>()
                        .map_err(|e| e.to_string())?;
                    depths.push(default);
                    // One record per distinct target frame: a
                    // switch terminator is a single predecessor.
                    // Targets that exit try regions get a per-target
                    // trampoline (pops + branch) as the switch edge;
                    // other targets edge straight from this block.
                    let orig_bb = self.cur_bb()?;
                    let mut seen: Vec<u32> = Vec::new();
                    // Effective block per DISTINCT depth, parallel to
                    // `seen`. (eff_bb below is per-CASE, duplicates
                    // included, so indexing it by a seen-position
                    // drifts after any repeat — measured on
                    // f152017's br_table, where repeated depths 16/6
                    // landed on depth 22's block.)
                    let mut distinct_bb: Vec<BasicBlock<'ctx>> = Vec::new();
                    let mut eff_bb: Vec<BasicBlock<'ctx>> = Vec::with_capacity(depths.len());
                    for d in depths.iter() {
                        let idx = self.frame_index(*d)?;
                        if let Some(pos) = seen.iter().position(|x| x == d) {
                            eff_bb.push(distinct_bb[pos]);
                            continue;
                        }
                        seen.push(*d);
                        let exits = self.eh_exits(idx);
                        let bb = if exits.is_empty() {
                            self.record_branch(idx)?;
                            self.frames[idx].branch_bb
                        } else {
                            let tramp = self.append_bb("br_table.ehpop");
                            self.position(tramp);
                            for site in &exits {
                                self.eh_pop_site(site)?;
                            }
                            let target = self.record_branch(idx)?;
                            Self::map(self.builder.build_unconditional_branch(target))?;
                            self.position(orig_bb);
                            tramp
                        };
                        distinct_bb.push(bb);
                        eff_bb.push(bb);
                    }
                    let default_bb = *eff_bb.last().expect("br_table default");
                    let cases: Vec<(IntValue<'ctx>, BasicBlock<'ctx>)> = eff_bb[..eff_bb.len() - 1]
                        .iter()
                        .enumerate()
                        .map(|(i, bb)| (self.ctx.i32_type().const_int(i as u64, false), *bb))
                        .collect();
                    self.position(orig_bb);
                    Self::map(self.builder.build_switch(index, default_bb, &cases))?;
                    let base = self.frames.last().map(|f| f.base_height).unwrap_or(0);
                    self.stack.truncate(base);
                    self.unreachable = true;
                }
                Operator::Return => self.do_return()?,
                Operator::Call { function_index } => {
                    self.do_call(function_index)?;
                }
                Operator::CallIndirect {
                    type_index,
                    table_index,
                } => self.do_call_indirect(type_index, table_index)?,
                Operator::ReturnCall { function_index } => self.do_return_call(function_index)?,
                Operator::ReturnCallIndirect {
                    type_index,
                    table_index,
                } => self.do_return_call_indirect(type_index, table_index)?,
                Operator::CallRef { type_index } => self.do_call_ref(type_index)?,
                Operator::ReturnCallRef { type_index } => self.do_return_call_ref(type_index)?,
                Operator::Throw { tag_index } => self.do_throw(tag_index)?,
                Operator::ThrowRef => self.do_throw_ref()?,
                Operator::TableGet { table } => self.do_table_get(table)?,
                Operator::TableSet { table } => self.do_table_set(table)?,
                Operator::TableSize { table } => self.do_table_size(table)?,
                Operator::TableGrow { table } => self.do_table_grow(table)?,
                Operator::TableFill { table } => self.do_table_fill(table)?,
                Operator::TableCopy {
                    dst_table,
                    src_table,
                } => self.do_table_copy(dst_table, src_table)?,
                Operator::TableInit { elem_index, table } => {
                    self.do_table_init(elem_index, table)?
                }
                Operator::ElemDrop { elem_index } => self.do_elem_drop(elem_index)?,
                Operator::Drop => {
                    self.pop_val()?;
                }
                Operator::Select | Operator::TypedSelect { .. } => {
                    let cond = self.pop_int()?;
                    let cond1 = Self::map(self.builder.build_int_compare(
                        IntPredicate::NE,
                        cond,
                        self.ctx.i32_type().const_zero(),
                        "",
                    ))?;
                    let false_v = self.pop_val()?;
                    let true_v = self.pop_val()?;
                    let out = Self::map(self.builder.build_select(cond1, true_v, false_v, ""))?;
                    self.push(out);
                }
                Operator::LocalGet { local_index } => {
                    let i = local_index as usize;
                    let ptr = *self
                        .locals
                        .get(i)
                        .ok_or_else(|| format!("local {local_index} out of range"))?;
                    let loaded_ty = self.ty(&self.local_tys[i]);
                    let v = Self::map(self.builder.build_load(loaded_ty, ptr, ""))?;
                    self.push(v);
                }
                Operator::LocalSet { local_index } => {
                    let v = self.pop_val()?;
                    let ptr = *self
                        .locals
                        .get(local_index as usize)
                        .ok_or_else(|| format!("local {local_index} out of range"))?;
                    Self::map(self.builder.build_store(ptr, v))?;
                }
                Operator::LocalTee { local_index } => {
                    let v = *self
                        .stack
                        .last()
                        .ok_or_else(|| "operand stack underflow".to_string())?;
                    let ptr = *self
                        .locals
                        .get(local_index as usize)
                        .ok_or_else(|| format!("local {local_index} out of range"))?;
                    Self::map(self.builder.build_store(ptr, v))?;
                }
                Operator::GlobalGet { global_index } => {
                    let g = self
                        .globals
                        .get(global_index as usize)
                        .ok_or_else(|| format!("global {global_index} out of range"))?;
                    let loaded_ty = self.ty(&self.plan.globals[global_index as usize].ty);
                    let v =
                        Self::map(self.builder.build_load(loaded_ty, g.as_pointer_value(), ""))?;
                    self.push(v);
                }
                Operator::GlobalSet { global_index } => {
                    let v = self.pop_val()?;
                    let g = self
                        .globals
                        .get(global_index as usize)
                        .ok_or_else(|| format!("global {global_index} out of range"))?;
                    Self::map(self.builder.build_store(g.as_pointer_value(), v))?;
                }
                Operator::RefNull { .. } => {
                    let v = self.ctx.ptr_type(addr0()).const_null();
                    self.push(v.as_basic_value_enum());
                }
                Operator::RefFunc { function_index } => {
                    // A funcref is a descriptor pointer (see the
                    // module docs): { fn_ptr, canonical_type_id }.
                    let d = self
                        .descs
                        .get(function_index as usize)
                        .ok_or_else(|| format!("func {function_index} out of range"))?;
                    self.push(d.as_basic_value_enum());
                }
                Operator::RefIsNull => {
                    let v = self.pop_val()?;
                    let p = match v {
                        BasicValueEnum::PointerValue(p) => p,
                        _ => return Err("ref.is_null on non-pointer".to_string()),
                    };
                    let c = Self::map(self.builder.build_is_null(p, ""))?;
                    self.push_zext_i32(c)?;
                }
                // memory loads (milestone 3)
                Operator::I32Load { memarg } => self.do_load(&memarg, &ValType::I32, 4, None)?,
                Operator::I64Load { memarg } => self.do_load(&memarg, &ValType::I64, 8, None)?,
                Operator::F32Load { memarg } => self.do_load(&memarg, &ValType::F32, 4, None)?,
                Operator::F64Load { memarg } => self.do_load(&memarg, &ValType::F64, 8, None)?,
                Operator::I32Load8S { memarg } => {
                    self.do_load(&memarg, &ValType::I32, 1, Some(true))?
                }
                Operator::I32Load8U { memarg } => {
                    self.do_load(&memarg, &ValType::I32, 1, Some(false))?
                }
                Operator::I32Load16S { memarg } => {
                    self.do_load(&memarg, &ValType::I32, 2, Some(true))?
                }
                Operator::I32Load16U { memarg } => {
                    self.do_load(&memarg, &ValType::I32, 2, Some(false))?
                }
                Operator::I64Load8S { memarg } => {
                    self.do_load(&memarg, &ValType::I64, 1, Some(true))?
                }
                Operator::I64Load8U { memarg } => {
                    self.do_load(&memarg, &ValType::I64, 1, Some(false))?
                }
                Operator::I64Load16S { memarg } => {
                    self.do_load(&memarg, &ValType::I64, 2, Some(true))?
                }
                Operator::I64Load16U { memarg } => {
                    self.do_load(&memarg, &ValType::I64, 2, Some(false))?
                }
                Operator::I64Load32S { memarg } => {
                    self.do_load(&memarg, &ValType::I64, 4, Some(true))?
                }
                Operator::I64Load32U { memarg } => {
                    self.do_load(&memarg, &ValType::I64, 4, Some(false))?
                }
                // memory stores
                Operator::I32Store { memarg } => self.do_store(&memarg, 4)?,
                Operator::I64Store { memarg } => self.do_store(&memarg, 8)?,
                Operator::F32Store { memarg } => self.do_store(&memarg, 4)?,
                Operator::F64Store { memarg } => self.do_store(&memarg, 8)?,
                Operator::I32Store8 { memarg } => self.do_store(&memarg, 1)?,
                Operator::I32Store16 { memarg } => self.do_store(&memarg, 2)?,
                Operator::I64Store8 { memarg } => self.do_store(&memarg, 1)?,
                Operator::I64Store16 { memarg } => self.do_store(&memarg, 2)?,
                Operator::I64Store32 { memarg } => self.do_store(&memarg, 4)?,
                // bulk memory + size/grow
                Operator::MemorySize { .. } => self.do_memory_size()?,
                Operator::MemoryGrow { .. } => self.do_memory_grow()?,
                Operator::MemoryFill { .. } => self.do_memory_fill()?,
                Operator::MemoryCopy { .. } => self.do_memory_copy()?,
                Operator::MemoryInit { data_index, .. } => self.do_memory_init(data_index)?,
                Operator::DataDrop { data_index } => self.do_data_drop(data_index)?,
                Operator::I32Const { value } => {
                    let v = self.ctx.i32_type().const_int(value as u32 as u64, false);
                    self.push(v.as_basic_value_enum());
                }
                Operator::I64Const { value } => {
                    let v = self.ctx.i64_type().const_int(value as u64, false);
                    self.push(v.as_basic_value_enum());
                }
                Operator::F32Const { value } => {
                    let v = self
                        .ctx
                        .f32_type()
                        .const_float(f32::from_bits(value.bits()) as f64);
                    self.push(v.as_basic_value_enum());
                }
                Operator::F64Const { value } => {
                    let v = self
                        .ctx
                        .f64_type()
                        .const_float(f64::from_bits(value.bits()));
                    self.push(v.as_basic_value_enum());
                }
                // i32
                Operator::I32Eqz => self.push_int_unary(IntUnary::Eqz)?,
                Operator::I32Eq => self.push_int_cmp(IntPredicate::EQ)?,
                Operator::I32Ne => self.push_int_cmp(IntPredicate::NE)?,
                Operator::I32LtS => self.push_int_cmp(IntPredicate::SLT)?,
                Operator::I32LtU => self.push_int_cmp(IntPredicate::ULT)?,
                Operator::I32GtS => self.push_int_cmp(IntPredicate::SGT)?,
                Operator::I32GtU => self.push_int_cmp(IntPredicate::UGT)?,
                Operator::I32LeS => self.push_int_cmp(IntPredicate::SLE)?,
                Operator::I32LeU => self.push_int_cmp(IntPredicate::ULE)?,
                Operator::I32GeS => self.push_int_cmp(IntPredicate::SGE)?,
                Operator::I32GeU => self.push_int_cmp(IntPredicate::UGE)?,
                Operator::I32Clz => self.push_int_unary(IntUnary::Clz)?,
                Operator::I32Ctz => self.push_int_unary(IntUnary::Ctz)?,
                Operator::I32Popcnt => self.push_int_unary(IntUnary::Popcnt)?,
                Operator::I32Add => self.push_int_binop(IntBin::Add)?,
                Operator::I32Sub => self.push_int_binop(IntBin::Sub)?,
                Operator::I32Mul => self.push_int_binop(IntBin::Mul)?,
                Operator::I32DivS => self.push_int_binop(IntBin::DivS)?,
                Operator::I32DivU => self.push_int_binop(IntBin::DivU)?,
                Operator::I32RemS => self.push_int_binop(IntBin::RemS)?,
                Operator::I32RemU => self.push_int_binop(IntBin::RemU)?,
                Operator::I32And => self.push_int_binop(IntBin::And)?,
                Operator::I32Or => self.push_int_binop(IntBin::Or)?,
                Operator::I32Xor => self.push_int_binop(IntBin::Xor)?,
                Operator::I32Shl => self.push_int_binop(IntBin::Shl)?,
                Operator::I32ShrS => self.push_int_binop(IntBin::ShrS)?,
                Operator::I32ShrU => self.push_int_binop(IntBin::ShrU)?,
                Operator::I32Rotl => self.push_int_binop(IntBin::Rotl)?,
                Operator::I32Rotr => self.push_int_binop(IntBin::Rotr)?,
                // i64
                Operator::I64Eqz => self.push_int_unary(IntUnary::Eqz)?,
                Operator::I64Eq => self.push_int_cmp(IntPredicate::EQ)?,
                Operator::I64Ne => self.push_int_cmp(IntPredicate::NE)?,
                Operator::I64LtS => self.push_int_cmp(IntPredicate::SLT)?,
                Operator::I64LtU => self.push_int_cmp(IntPredicate::ULT)?,
                Operator::I64GtS => self.push_int_cmp(IntPredicate::SGT)?,
                Operator::I64GtU => self.push_int_cmp(IntPredicate::UGT)?,
                Operator::I64LeS => self.push_int_cmp(IntPredicate::SLE)?,
                Operator::I64LeU => self.push_int_cmp(IntPredicate::ULE)?,
                Operator::I64GeS => self.push_int_cmp(IntPredicate::SGE)?,
                Operator::I64GeU => self.push_int_cmp(IntPredicate::UGE)?,
                Operator::I64Clz => self.push_int_unary(IntUnary::Clz)?,
                Operator::I64Ctz => self.push_int_unary(IntUnary::Ctz)?,
                Operator::I64Popcnt => self.push_int_unary(IntUnary::Popcnt)?,
                Operator::I64Add => self.push_int_binop(IntBin::Add)?,
                Operator::I64Sub => self.push_int_binop(IntBin::Sub)?,
                Operator::I64Mul => self.push_int_binop(IntBin::Mul)?,
                Operator::I64DivS => self.push_int_binop(IntBin::DivS)?,
                Operator::I64DivU => self.push_int_binop(IntBin::DivU)?,
                Operator::I64RemS => self.push_int_binop(IntBin::RemS)?,
                Operator::I64RemU => self.push_int_binop(IntBin::RemU)?,
                Operator::I64And => self.push_int_binop(IntBin::And)?,
                Operator::I64Or => self.push_int_binop(IntBin::Or)?,
                Operator::I64Xor => self.push_int_binop(IntBin::Xor)?,
                Operator::I64Shl => self.push_int_binop(IntBin::Shl)?,
                Operator::I64ShrS => self.push_int_binop(IntBin::ShrS)?,
                Operator::I64ShrU => self.push_int_binop(IntBin::ShrU)?,
                Operator::I64Rotl => self.push_int_binop(IntBin::Rotl)?,
                Operator::I64Rotr => self.push_int_binop(IntBin::Rotr)?,
                // f32
                Operator::F32Eq => self.push_float_cmp(FloatPredicate::OEQ)?,
                Operator::F32Ne => self.push_float_cmp(FloatPredicate::ONE)?,
                Operator::F32Lt => self.push_float_cmp(FloatPredicate::OLT)?,
                Operator::F32Gt => self.push_float_cmp(FloatPredicate::OGT)?,
                Operator::F32Le => self.push_float_cmp(FloatPredicate::OLE)?,
                Operator::F32Ge => self.push_float_cmp(FloatPredicate::OGE)?,
                Operator::F32Abs => self.push_float_unary(FloatUnary::Abs)?,
                Operator::F32Neg => self.push_float_unary(FloatUnary::Neg)?,
                Operator::F32Ceil => self.push_float_unary(FloatUnary::Ceil)?,
                Operator::F32Floor => self.push_float_unary(FloatUnary::Floor)?,
                Operator::F32Trunc => self.push_float_unary(FloatUnary::Trunc)?,
                Operator::F32Nearest => self.push_float_unary(FloatUnary::Nearest)?,
                Operator::F32Sqrt => self.push_float_unary(FloatUnary::Sqrt)?,
                Operator::F32Add => self.push_float_binop(FloatBin::Add)?,
                Operator::F32Sub => self.push_float_binop(FloatBin::Sub)?,
                Operator::F32Mul => self.push_float_binop(FloatBin::Mul)?,
                Operator::F32Div => self.push_float_binop(FloatBin::Div)?,
                Operator::F32Min => self.push_float_binop(FloatBin::Min)?,
                Operator::F32Max => self.push_float_binop(FloatBin::Max)?,
                Operator::F32Copysign => self.push_float_binop(FloatBin::Copysign)?,
                // f64
                Operator::F64Eq => self.push_float_cmp(FloatPredicate::OEQ)?,
                Operator::F64Ne => self.push_float_cmp(FloatPredicate::ONE)?,
                Operator::F64Lt => self.push_float_cmp(FloatPredicate::OLT)?,
                Operator::F64Gt => self.push_float_cmp(FloatPredicate::OGT)?,
                Operator::F64Le => self.push_float_cmp(FloatPredicate::OLE)?,
                Operator::F64Ge => self.push_float_cmp(FloatPredicate::OGE)?,
                Operator::F64Abs => self.push_float_unary(FloatUnary::Abs)?,
                Operator::F64Neg => self.push_float_unary(FloatUnary::Neg)?,
                Operator::F64Ceil => self.push_float_unary(FloatUnary::Ceil)?,
                Operator::F64Floor => self.push_float_unary(FloatUnary::Floor)?,
                Operator::F64Trunc => self.push_float_unary(FloatUnary::Trunc)?,
                Operator::F64Nearest => self.push_float_unary(FloatUnary::Nearest)?,
                Operator::F64Sqrt => self.push_float_unary(FloatUnary::Sqrt)?,
                Operator::F64Add => self.push_float_binop(FloatBin::Add)?,
                Operator::F64Sub => self.push_float_binop(FloatBin::Sub)?,
                Operator::F64Mul => self.push_float_binop(FloatBin::Mul)?,
                Operator::F64Div => self.push_float_binop(FloatBin::Div)?,
                Operator::F64Min => self.push_float_binop(FloatBin::Min)?,
                Operator::F64Max => self.push_float_binop(FloatBin::Max)?,
                Operator::F64Copysign => self.push_float_binop(FloatBin::Copysign)?,
                // conversions
                Operator::I32WrapI64 => {
                    let v = self.pop_int()?;
                    let out =
                        Self::map(self.builder.build_int_truncate(v, self.ctx.i32_type(), ""))?;
                    self.push(out.as_basic_value_enum());
                }
                Operator::I64ExtendI32S => {
                    let v = self.pop_int()?;
                    let out =
                        Self::map(self.builder.build_int_s_extend(v, self.ctx.i64_type(), ""))?;
                    self.push(out.as_basic_value_enum());
                }
                Operator::I64ExtendI32U => {
                    let v = self.pop_int()?;
                    let out =
                        Self::map(self.builder.build_int_z_extend(v, self.ctx.i64_type(), ""))?;
                    self.push(out.as_basic_value_enum());
                }
                Operator::I32TruncF32S | Operator::I32TruncF64S => {
                    let v = self.pop_float()?;
                    let out = Self::map(self.builder.build_float_to_signed_int(
                        v,
                        self.ctx.i32_type(),
                        "",
                    ))?;
                    self.push(out.as_basic_value_enum());
                }
                Operator::I32TruncF32U | Operator::I32TruncF64U => {
                    let v = self.pop_float()?;
                    let out = Self::map(self.builder.build_float_to_unsigned_int(
                        v,
                        self.ctx.i32_type(),
                        "",
                    ))?;
                    self.push(out.as_basic_value_enum());
                }
                Operator::I64TruncF32S | Operator::I64TruncF64S => {
                    let v = self.pop_float()?;
                    let out = Self::map(self.builder.build_float_to_signed_int(
                        v,
                        self.ctx.i64_type(),
                        "",
                    ))?;
                    self.push(out.as_basic_value_enum());
                }
                Operator::I64TruncF32U | Operator::I64TruncF64U => {
                    let v = self.pop_float()?;
                    let out = Self::map(self.builder.build_float_to_unsigned_int(
                        v,
                        self.ctx.i64_type(),
                        "",
                    ))?;
                    self.push(out.as_basic_value_enum());
                }
                Operator::F32ConvertI32S | Operator::F64ConvertI32S => {
                    let v = self.pop_int()?;
                    let ft = if matches!(op, Operator::F32ConvertI32S) {
                        self.ctx.f32_type()
                    } else {
                        self.ctx.f64_type()
                    };
                    let out = Self::map(self.builder.build_signed_int_to_float(v, ft, ""))?;
                    self.push(out.as_basic_value_enum());
                }
                Operator::F32ConvertI32U | Operator::F64ConvertI32U => {
                    let v = self.pop_int()?;
                    let ft = if matches!(op, Operator::F32ConvertI32U) {
                        self.ctx.f32_type()
                    } else {
                        self.ctx.f64_type()
                    };
                    let out = Self::map(self.builder.build_unsigned_int_to_float(v, ft, ""))?;
                    self.push(out.as_basic_value_enum());
                }
                Operator::F32ConvertI64S | Operator::F64ConvertI64S => {
                    let v = self.pop_int()?;
                    let ft = if matches!(op, Operator::F32ConvertI64S) {
                        self.ctx.f32_type()
                    } else {
                        self.ctx.f64_type()
                    };
                    let out = Self::map(self.builder.build_signed_int_to_float(v, ft, ""))?;
                    self.push(out.as_basic_value_enum());
                }
                Operator::F32ConvertI64U | Operator::F64ConvertI64U => {
                    let v = self.pop_int()?;
                    let ft = if matches!(op, Operator::F32ConvertI64U) {
                        self.ctx.f32_type()
                    } else {
                        self.ctx.f64_type()
                    };
                    let out = Self::map(self.builder.build_unsigned_int_to_float(v, ft, ""))?;
                    self.push(out.as_basic_value_enum());
                }
                Operator::F32DemoteF64 => {
                    let v = self.pop_float()?;
                    let out =
                        Self::map(self.builder.build_float_trunc(v, self.ctx.f32_type(), ""))?;
                    self.push(out.as_basic_value_enum());
                }
                Operator::F64PromoteF32 => {
                    let v = self.pop_float()?;
                    let out = Self::map(self.builder.build_float_ext(v, self.ctx.f64_type(), ""))?;
                    self.push(out.as_basic_value_enum());
                }
                Operator::I32ReinterpretF32 => self.push_bitcast(&ValType::I32)?,
                Operator::I64ReinterpretF64 => self.push_bitcast(&ValType::I64)?,
                Operator::F32ReinterpretI32 => self.push_bitcast(&ValType::F32)?,
                Operator::F64ReinterpretI64 => self.push_bitcast(&ValType::F64)?,
                Operator::I32Extend8S => self.push_extend_small(8)?,
                Operator::I32Extend16S => self.push_extend_small(16)?,
                Operator::I64Extend8S => self.push_extend_small(8)?,
                Operator::I64Extend16S => self.push_extend_small(16)?,
                Operator::I64Extend32S => self.push_extend_small(32)?,
                Operator::I32TruncSatF32S | Operator::I32TruncSatF64S => {
                    self.push_trunc_sat(true, 32)?
                }
                Operator::I32TruncSatF32U | Operator::I32TruncSatF64U => {
                    self.push_trunc_sat(false, 32)?
                }
                Operator::I64TruncSatF32S | Operator::I64TruncSatF64S => {
                    self.push_trunc_sat(true, 64)?
                }
                Operator::I64TruncSatF32U | Operator::I64TruncSatF64U => {
                    self.push_trunc_sat(false, 64)?
                }
                other => {
                    return Err(format!("unsupported operator {}", op_variant_name(&other)));
                }
            }
        }
        if !self.frames.is_empty() {
            return Err("function ended with open frames".to_string());
        }
        // Dead-region blocks created structurally may lack a
        // terminator; close them with unreachable.
        for bb in self.func.get_basic_blocks() {
            if bb.get_terminator().is_none() {
                self.builder.position_at_end(bb);
                Self::map(self.builder.build_unreachable())?;
            }
        }
        Ok(())
    }

    fn do_call(&mut self, function_index: u32) -> TxResult<()> {
        let callee = *self
            .funcs
            .get(function_index as usize)
            .ok_or_else(|| format!("call to func {function_index} out of range"))?;
        let sig = self
            .plan
            .sig_of_func(function_index)
            .map_err(|e| e.to_string())?
            .clone();
        let args = self.pop_n(sig.params.len())?;
        let meta: Vec<inkwell::values::BasicMetadataValueEnum<'ctx>> =
            args.iter().map(|a| (*a).into()).collect();
        let call = Self::map(self.builder.build_call(callee, &meta, ""))?;
        self.push_call_results(&sig, call)
    }

    /// A call's result values (struct results extracted).
    /// Shared by direct/indirect/ref calls, plain and tail.
    fn call_results_vals(
        &mut self,
        sig: &Sig,
        call: inkwell::values::CallSiteValue<'ctx>,
    ) -> TxResult<Vec<BasicValueEnum<'ctx>>> {
        match sig.results.len() {
            0 => Ok(Vec::new()),
            1 => match call.try_as_basic_value() {
                ValueKind::Basic(v) => Ok(vec![v]),
                ValueKind::Instruction(_) => Err("call result missing".to_string()),
            },
            n => {
                let agg = match call.try_as_basic_value() {
                    ValueKind::Basic(BasicValueEnum::StructValue(s)) => s,
                    _ => return Err("multi-result call did not return a struct".to_string()),
                };
                let mut out = Vec::with_capacity(n);
                for i in 0..n as u32 {
                    let field = Self::map(self.builder.build_extract_value(agg, i, ""))?;
                    out.push(field);
                }
                Ok(out)
            }
        }
    }

    /// Push a call's results onto the operand stack.
    fn push_call_results(
        &mut self,
        sig: &Sig,
        call: inkwell::values::CallSiteValue<'ctx>,
    ) -> TxResult<()> {
        let vals = self.call_results_vals(sig, call)?;
        self.stack.extend(vals);
        Ok(())
    }

    /// Finish a tail call (`return_call*`) after the call:
    /// mark it tail, return its values, and mark the path
    /// unreachable like `return`. Callers pop every EH handler
    /// of this frame *before* emitting the call (the frame is
    /// replaced — a throw from the callee must not land in
    /// this frame's handlers). True stack recycling is the
    /// backend's sibling-call/TRE business (optimizer
    /// pipeline); at O0 this is call+ret.
    fn finish_tail_call(
        &mut self,
        sig: &Sig,
        call: inkwell::values::CallSiteValue<'ctx>,
    ) -> TxResult<()> {
        call.set_tail_call(true);
        let vals = self.call_results_vals(sig, call)?;
        self.build_return_vals(vals)?;
        let base = self.frames.last().map(|f| f.base_height).unwrap_or(0);
        self.stack.truncate(base);
        self.unreachable = true;
        Ok(())
    }

    fn do_return_call(&mut self, function_index: u32) -> TxResult<()> {
        let callee = *self
            .funcs
            .get(function_index as usize)
            .ok_or_else(|| format!("return_call to func {function_index} out of range"))?;
        let sig = self
            .plan
            .sig_of_func(function_index)
            .map_err(|e| e.to_string())?
            .clone();
        let args = self.pop_n(sig.params.len())?;
        self.eh_pop_exits(0)?;
        let meta: Vec<inkwell::values::BasicMetadataValueEnum<'ctx>> =
            args.iter().map(|a| (*a).into()).collect();
        let call = Self::map(self.builder.build_call(callee, &meta, ""))?;
        self.finish_tail_call(&sig, call)
    }

    fn do_return_call_indirect(&mut self, type_index: u32, table: u32) -> TxResult<()> {
        let (fn_ptr, args, sig) = self.call_indirect_site(type_index, table)?;
        self.eh_pop_exits(0)?;
        let call = self.build_indirect_call(&sig, fn_ptr, &args)?;
        self.finish_tail_call(&sig, call)
    }

    fn do_call_ref(&mut self, type_index: u32) -> TxResult<()> {
        let (fn_ptr, args, sig) = self.call_ref_site(type_index)?;
        let call = self.build_indirect_call(&sig, fn_ptr, &args)?;
        self.push_call_results(&sig, call)
    }

    fn do_return_call_ref(&mut self, type_index: u32) -> TxResult<()> {
        let (fn_ptr, args, sig) = self.call_ref_site(type_index)?;
        self.eh_pop_exits(0)?;
        let call = self.build_indirect_call(&sig, fn_ptr, &args)?;
        self.finish_tail_call(&sig, call)
    }
}

/// Milestone-5 SIMD helper operation selectors (see `do_simd`).
#[derive(Clone, Copy, PartialEq, Eq)]
enum VecIntBin {
    Add,
    Sub,
    Mul,
    MinS,
    MinU,
    MaxS,
    MaxU,
    AvgrU,
    AddSatS,
    AddSatU,
    SubSatS,
    SubSatU,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum VecIntUnary {
    Abs,
    Neg,
    Popcnt,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum VecShift {
    Shl,
    ShrS,
    ShrU,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum VecFloatBin {
    Add,
    Sub,
    Mul,
    Div,
    Min,
    Max,
    PMin,
    PMax,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum VecFloatUnary {
    Ceil,
    Floor,
    Trunc,
    Nearest,
    Abs,
    Neg,
    Sqrt,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum VecBitBin {
    And,
    Or,
    Xor,
    AndNot,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum IntUnary {
    Eqz,
    Clz,
    Ctz,
    Popcnt,
}

/// Translate one defined function body. Errors are plain strings
/// (the caller falls back to a trapping stub; see module docs).
#[allow(clippy::too_many_arguments)]
pub fn translate_function<'ctx>(
    ctx: &'ctx Context,
    module: &Module<'ctx>,
    func: FunctionValue<'ctx>,
    sig: &Sig,
    body: &FunctionBody,
    plan: &Plan,
    funcs: &[FunctionValue<'ctx>],
    descs: &[PointerValue<'ctx>],
    globals: &[GlobalValue<'ctx>],
    mem: &MemoryCtx<'ctx>,
    tables: &TableCtx<'ctx>,
    eh: Option<&EhCtx<'ctx>>,
    eh_try_sites: usize,
) -> TxResult<()> {
    let builder = ctx.create_builder();
    let entry = ctx.append_basic_block(func, "entry");
    builder.position_at_end(entry);

    // Locals: allocas for params + declared locals.
    let mut local_tys: Vec<ValType> = sig.params.clone();
    {
        let locals = body.get_locals_reader().map_err(|e| e.to_string())?;
        for item in locals {
            let (count, ty) = item.map_err(|e| e.to_string())?;
            for _ in 0..count {
                local_tys.push(ty);
            }
        }
    }
    let mut allocas: Vec<PointerValue<'ctx>> = Vec::with_capacity(local_tys.len());
    for (i, ty) in local_tys.iter().enumerate() {
        let name = format!("local{i}");
        let p = FuncTx::map(builder.build_alloca(llvm_type(ctx, ty), &name))?;
        allocas.push(p);
    }
    let params = func.get_params();
    if params.len() != sig.params.len() {
        return Err("param count mismatch".to_string());
    }
    for (i, p) in params.iter().enumerate() {
        FuncTx::map(builder.build_store(allocas[i], *p))?;
    }
    // Declared locals are zero-initialized by wasm semantics;
    // allocas are not.
    for i in params.len()..local_tys.len() {
        let zero = match &local_tys[i] {
            ValType::I32 => ctx.i32_type().const_zero().as_basic_value_enum(),
            ValType::I64 => ctx.i64_type().const_zero().as_basic_value_enum(),
            ValType::F32 => ctx.f32_type().const_zero().as_basic_value_enum(),
            ValType::F64 => ctx.f64_type().const_zero().as_basic_value_enum(),
            ValType::V128 => ctx
                .i8_type()
                .vec_type(16)
                .const_zero()
                .as_basic_value_enum(),
            ValType::Ref(_) => ctx.ptr_type(addr0()).const_null().as_basic_value_enum(),
        };
        FuncTx::map(builder.build_store(allocas[i], zero))?;
    }

    // EH site allocas (milestone 8): one handler node per
    // catch-bearing try_table in the body, allocated here in the
    // entry block (allocas elsewhere are not valid across
    // setjmp/longjmp). The site count comes from the caller's
    // prescan (`eh_try_sites`); dead-code sites simply go unused.
    let mut eh_allocas: Vec<PointerValue<'ctx>> = Vec::new();
    if let Some(eh_ctx) = eh {
        for i in 0..eh_try_sites {
            let node = FuncTx::map(builder.build_alloca(eh_ctx.node_ty, &format!("eh{i}.node")))?;
            eh_allocas.push(node);
        }
    }

    let exit_bb = ctx.append_basic_block(func, "func.exit");
    let mut tx = FuncTx {
        ctx,
        module,
        builder,
        func,
        sig: sig.clone(),
        plan,
        funcs,
        descs,
        globals,
        mem: mem.clone(),
        tables: tables.clone(),
        eh: eh.cloned(),
        eh_allocas,
        eh_next: 0,
        locals: allocas,
        local_tys: local_tys.clone(),
        stack: Vec::new(),
        frames: vec![Frame {
            kind: FrameKind::Function,
            params: vec![],
            results: sig.results.clone(),
            branch_bb: exit_bb,
            merge_bb: Some(exit_bb),
            else_bb: None,
            had_else: false,
            dead_entered: false,
            base_height: 0,
            if_params: vec![],
            merge_preds: vec![],
            loop_phis: vec![],
            eh: None,
        }],
        cur: Some(entry),
        unreachable: false,
    };
    tx.run(body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::emit::{build_module_with_bodies, BuildStats};
    use inkwell::OptimizationLevel;

    /// Build a module and call `f` with the JIT-compiled `name`;
    /// the execution engine (and its code) dies after `f` runs.
    fn with_jit<F: Copy>(wat: &str, name: &str, f: impl FnOnce(F)) {
        let bytes = wat::parse_str(wat).expect("assembles");
        let plan = crate::plan::parse_plan(&bytes).expect("plan");
        let ctx = Context::create();
        let (module, stats) = build_module_with_bodies(&ctx, &plan, &bytes).expect("build");
        assert_eq!(stats.stubbed, 0, "unexpected stubs: {stats:?}");
        let ee = module
            .create_jit_execution_engine(OptimizationLevel::None)
            .expect("jit engine");
        let addr = ee.get_function_address(name).expect("function");
        let fun: F = unsafe { std::mem::transmute_copy(&addr) };
        f(fun);
    }

    /// Linked-object harness for memory tests: MCJIT bakes
    /// defined-global addresses at finalize time (measured: our
    /// `add_global_mapping` slots were ignored, `memory.size`
    /// read the JIT's own zero), so JIT tests cannot set
    /// `weblox_memory_base/len`. Instead emit a real object, link
    /// it with a small C driver implementing the host contract
    /// (malloc'd memory assigned to base/len, failing grow), run
    /// it, and return stdout. `body` runs inside main() after
    /// `weblox_init()`, with `mem` (one zero page) available.
    fn run_linked(wat: &str, memory64: bool, decls: &str, body: &str) -> String {
        let (stdout, status) = run_linked_inner(wat, memory64, decls, body);
        assert!(
            status.success(),
            "gate failed status {status:?} stdout:\n{stdout}"
        );
        stdout
    }

    /// `run_linked` without the success assertion, for trap tests
    /// (the driver must die by a trap/fault signal — `llvm.trap`
    /// for checked paths, SIGSEGV on the guard page for elided
    /// memory32 accesses).
    fn run_linked_inner(
        wat: &str,
        memory64: bool,
        decls: &str,
        body: &str,
    ) -> (String, std::process::ExitStatus) {
        run_linked_inner_opt(wat, memory64, decls, body, 0)
    }

    fn run_linked_inner_opt(
        wat: &str,
        memory64: bool,
        decls: &str,
        body: &str,
        opt_level: u32,
    ) -> (String, std::process::ExitStatus) {
        use std::process::Command;
        use std::sync::atomic::{AtomicUsize, Ordering};
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let bytes = wat::parse_str(wat).expect("assembles");
        let plan = crate::plan::parse_plan(&bytes).expect("plan");
        let ctx = Context::create();
        let (module, stats) = build_module_with_bodies(&ctx, &plan, &bytes).expect("build");
        assert_eq!(stats.stubbed, 0, "unexpected stubs: {stats:?}");
        let dir = std::env::temp_dir().join(format!(
            "wasm2llvm-memtest-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::SeqCst)
        ));
        std::fs::create_dir_all(&dir).expect("test dir");
        let obj = dir.join("engine.o");
        let triple = inkwell::targets::TargetMachine::get_default_triple()
            .as_str()
            .to_str()
            .expect("host triple")
            .to_string();
        crate::emit::write_object(&module, &triple, opt_level, &obj, opt_level > 0)
            .expect("object");
        let addr_ty = if memory64 { "int64_t" } else { "int32_t" };
        // The harness wait functions never park: they return 1
        // (not-equal) or 2 (timeout) per the current guest word,
        // so tests only exercise wait's non-blocking outcomes
        // (timeout 0, or value already different). Notify wakes
        // nobody (no waiters exist in the harness).
        let driver = format!(
            "#include <stdint.h>\n#include <stdio.h>\n#include <stdlib.h>\n#include <string.h>\n#include <sys/mman.h>\n\
             extern void *weblox_memory_base;\nextern uint64_t weblox_memory_len;\n\
             {addr_ty} weblox_memory_grow({addr_ty} d) {{ (void)d; return -1; }}\n\
             void weblox_init(void);\n\
             static unsigned char *mem;\n\
             int32_t weblox_mem_atomic_notify(uint64_t addr, int32_t count) {{ (void)addr; (void)count; return 0; }}\n\
             int32_t weblox_mem_atomic_wait32(uint64_t addr, int32_t expected, int64_t timeout) {{ (void)timeout; uint32_t cur; memcpy(&cur, mem + addr, 4); return cur != (uint32_t)expected ? 1 : 2; }}\n\
             int32_t weblox_mem_atomic_wait64(uint64_t addr, int64_t expected, int64_t timeout) {{ (void)timeout; uint64_t cur; memcpy(&cur, mem + addr, 8); return cur != (uint64_t)expected ? 1 : 2; }}\n\
             {decls}\n\
             int main(void) {{\n\
               /* Guard-page reservation (elision contract): 4 GiB PROT_NONE + one RW page; OOB accesses fault. */\n\
               mem = mmap(NULL, (size_t)4*1024*1024*1024 + 65536, PROT_NONE, MAP_PRIVATE | MAP_ANONYMOUS | MAP_NORESERVE, -1, 0);\n\
               if (mem == MAP_FAILED) {{ perror(\"mmap\"); return 1; }}\n\
               mprotect(mem, 65536, PROT_READ | PROT_WRITE);\n\
               weblox_memory_base = mem;\n\
               weblox_memory_len = 65536;\n\
               weblox_init();\n\
               {body}\n\
               return 0;\n\
             }}\n",
            decls = decls,
            body = body,
        );
        let c_path = dir.join("driver.c");
        std::fs::write(&c_path, &driver).expect("driver");
        let exe = dir.join("gate");
        let cc = Command::new("cc")
            .args(["-O0", "-o"])
            .arg(&exe)
            .arg(&c_path)
            .arg(&obj)
            .arg("-lm")
            .output()
            .expect("cc runs");
        assert!(
            cc.status.success(),
            "cc failed: {}",
            String::from_utf8_lossy(&cc.stderr)
        );
        let out = Command::new(&exe).output().expect("gate runs");
        let stdout = String::from_utf8_lossy(&out.stdout).to_string();
        let _ = std::fs::remove_dir_all(&dir);
        (stdout, out.status)
    }

    fn ir_and_stats(wat: &str) -> (String, BuildStats) {
        let bytes = wat::parse_str(wat).expect("assembles");
        let plan = crate::plan::parse_plan(&bytes).expect("plan");
        let ctx = Context::create();
        let (module, stats) = build_module_with_bodies(&ctx, &plan, &bytes).expect("build");
        (module.print_to_string().to_string(), stats)
    }

    #[test]
    fn arith_and_masked_shifts() {
        with_jit::<unsafe extern "C" fn(i32, i32) -> i32>(
            r#"(module (func (export "f") (param i32 i32) (result i32)
                  (i32.add (i32.mul (i32.add (local.get 0) (local.get 1))
                                     (i32.xor (local.get 0) (local.get 1)))
                           (i32.shl (local.get 0) (local.get 1)))))"#,
            "f",
            |f| unsafe {
                assert_eq!(f(7, 3), 96); // 10*4 + 7<<3
                assert_eq!(f(1, 33), 1090); // shift masked: 33&31=1
            },
        );
        with_jit::<unsafe extern "C" fn(i32, i32) -> i32>(
            r#"(module (func (export "f") (param i32 i32) (result i32)
                  (i32.add (i32.div_s (local.get 0) (local.get 1))
                           (i32.rem_s (local.get 0) (local.get 1)))))"#,
            "f",
            |f| unsafe {
                assert_eq!(f(17, 5), 5);
                assert_eq!(f(-17, 5), -5); // -3 + -2 (truncation)
            },
        );
    }

    #[test]
    fn clz_ctz_popcnt_rotl() {
        with_jit::<unsafe extern "C" fn(i32) -> i32>(
            r#"(module (func (export "f") (param i32) (result i32)
                  (i32.add (i32.add (i32.clz (local.get 0)) (i32.ctz (local.get 0)))
                           (i32.popcnt (local.get 0)))))"#,
            "f",
            |f| unsafe {
                assert_eq!(f(0), 64);
                assert_eq!(f(1), 32); // 31 + 0 + 1
                assert_eq!(f(0xF0), 32); // 24 + 4 + 4
            },
        );
        with_jit::<unsafe extern "C" fn(i32, i32) -> i32>(
            r#"(module (func (export "f") (param i32 i32) (result i32)
                  (i32.rotl (local.get 0) (local.get 1))))"#,
            "f",
            |f| unsafe {
                assert_eq!(f(0x1234_5678, 8), 0x3456_7812);
                assert_eq!(f(1, 40), 256); // 40 & 31 = 8
            },
        );
    }

    #[test]
    fn comparisons_and_eqz() {
        with_jit::<unsafe extern "C" fn(i32) -> i32>(
            r#"(module (func (export "f") (param i32) (result i32)
                  (i32.add (i32.eqz (local.get 0))
                           (i32.lt_s (local.get 0) (i32.const 10)))))"#,
            "f",
            |f| unsafe {
                assert_eq!(f(0), 2);
                assert_eq!(f(5), 1);
                assert_eq!(f(20), 0);
            },
        );
    }

    #[test]
    fn extend_and_reinterpret() {
        with_jit::<unsafe extern "C" fn(i32) -> i64>(
            r#"(module (func (export "f") (param i32) (result i64)
                  (i64.extend_i32_s (i32.extend8_s (local.get 0)))))"#,
            "f",
            |f| unsafe {
                assert_eq!(f(511), -1);
                assert_eq!(f(127), 127);
            },
        );
        with_jit::<unsafe extern "C" fn(f32) -> i32>(
            r#"(module (func (export "f") (param f32) (result i32)
                  (i32.reinterpret_f32 (local.get 0))))"#,
            "f",
            |f| unsafe {
                assert_eq!(f(1.0), 0x3f80_0000);
            },
        );
    }

    #[test]
    fn float_ops() {
        with_jit::<unsafe extern "C" fn(f64, f64) -> f64>(
            r#"(module (func (export "f") (param f64 f64) (result f64)
                  (f64.add (f64.mul (local.get 0) (local.get 0)) (f64.sqrt (local.get 1)))))"#,
            "f",
            |f| unsafe {
                assert_eq!(f(3.0, 16.0).to_bits(), 13.0f64.to_bits());
            },
        );
        with_jit::<unsafe extern "C" fn(f64) -> f64>(
            r#"(module (func (export "f") (param f64) (result f64)
                  (f64.add (f64.nearest (local.get 0)) (f64.trunc (local.get 0)))))"#,
            "f",
            |f| unsafe {
                assert_eq!(f(2.6), 5.0);
                assert_eq!(f(-2.6), -5.0);
            },
        );
        with_jit::<unsafe extern "C" fn(f64, f64) -> f64>(
            r#"(module (func (export "f") (param f64 f64) (result f64)
                  (f64.min (local.get 0) (local.get 1))))"#,
            "f",
            |f| unsafe {
                assert_eq!(f(5.0, 2.0), 2.0);
                assert!(f(f64::NAN, 1.0).is_nan()); // wasm min propagates NaN
            },
        );
        with_jit::<unsafe extern "C" fn(f64) -> f64>(
            r#"(module (func (export "f") (param f64) (result f64)
                  (f64.copysign (f64.const 3) (local.get 0))))"#,
            "f",
            |f| unsafe {
                assert_eq!(f(-1.0), -3.0);
                assert_eq!(f(1.0), 3.0);
            },
        );
        with_jit::<unsafe extern "C" fn(i32) -> f32>(
            r#"(module (func (export "f") (param i32) (result f32)
                  (f32.convert_i32_s (local.get 0))))"#,
            "f",
            |f| unsafe {
                assert_eq!(f(42), 42.0f32);
            },
        );
        with_jit::<unsafe extern "C" fn(f32) -> f64>(
            r#"(module (func (export "f") (param f32) (result f64)
                  (f64.promote_f32 (local.get 0))))"#,
            "f",
            |f| unsafe {
                assert_eq!(f(1.5), 1.5f64);
            },
        );
    }

    #[test]
    fn trunc_sat_saturates() {
        with_jit::<unsafe extern "C" fn(f64) -> i32>(
            r#"(module (func (export "f") (param f64) (result i32)
                  (i32.trunc_sat_f64_s (local.get 0))))"#,
            "f",
            |f| unsafe {
                assert_eq!(f(42.9), 42);
                assert_eq!(f(1e30), i32::MAX);
                assert_eq!(f(-1e30), i32::MIN);
                assert_eq!(f(f64::NAN), 0);
            },
        );
    }

    #[test]
    fn if_else_and_if_without_else() {
        with_jit::<unsafe extern "C" fn(i32) -> i32>(
            r#"(module (func (export "f") (param i32) (result i32)
                  (if (result i32) (local.get 0)
                    (then (i32.const 111)) (else (i32.const 222)))))"#,
            "f",
            |f| unsafe {
                assert_eq!(f(1), 111);
                assert_eq!(f(0), 222);
            },
        );
        with_jit::<unsafe extern "C" fn(i32, i32) -> i32>(
            r#"(module (func (export "f") (param i32 i32) (result i32)
                  (if (param i32) (result i32) (local.get 0) (local.get 1)
                    (then (i32.const 1) (i32.add)))))"#,
            "f",
            |f| unsafe {
                assert_eq!(f(7, 1), 8);
                assert_eq!(f(7, 0), 7); // synthetic else path: params pass through
            },
        );
    }

    #[test]
    fn block_br_phi_and_nested_outer_br() {
        with_jit::<unsafe extern "C" fn(i32) -> i32>(
            r#"(module (func (export "f") (param i32) (result i32)
                  (block $b (result i32)
                    (br_if $b (i32.const 10) (local.get 0))
                    (i32.const 20))))"#,
            "f",
            |f| unsafe {
                assert_eq!(f(1), 10); // br_if predecessor -> phi
                assert_eq!(f(0), 20); // fall-through predecessor
            },
        );
        with_jit::<unsafe extern "C" fn(i32) -> i32>(
            r#"(module (func (export "f") (param i32) (result i32)
                  (block $outer (result i32)
                    (block $inner (result i32)
                      (br_if $outer (i32.const 77) (local.get 0))
                      (i32.const 88))
                    (i32.const 1) (i32.add))))"#,
            "f",
            |f| unsafe {
                assert_eq!(f(1), 77);
                assert_eq!(f(0), 89);
            },
        );
    }

    #[test]
    fn loop_with_locals_and_exit_block() {
        with_jit::<unsafe extern "C" fn(i32) -> i32>(
            r#"(module (func (export "sum") (param i32) (result i32) (local i32 i32)
                  (block $exit
                    (loop $loop
                      (br_if $exit (i32.ge_s (local.get 2) (local.get 0)))
                      (local.set 1 (i32.add (local.get 1) (local.get 2)))
                      (local.set 2 (i32.add (local.get 2) (i32.const 1)))
                      (br $loop)))
                  (local.get 1)))"#,
            "sum",
            |f| unsafe {
                assert_eq!(f(5), 10);
                assert_eq!(f(0), 0);
                assert_eq!(f(100), 4950);
            },
        );
    }

    #[test]
    fn loop_with_params_backedge_phi() {
        with_jit::<unsafe extern "C" fn(i32) -> i32>(
            r#"(module (func (export "cd") (param i32) (result i32) (local i32 i32)
                  (local.get 0)
                  (loop (param i32) (result i32)
                    (local.set 2)
                    (local.set 1 (i32.add (local.get 1) (i32.const 1)))
                    (if (result i32) (i32.eqz (local.get 2))
                      (then (local.get 1))
                      (else (i32.sub (local.get 2) (i32.const 1)) (br 1))))))"#,
            "cd",
            |f| unsafe {
                assert_eq!(f(5), 6);
                assert_eq!(f(0), 1);
            },
        );
    }

    #[test]
    fn br_table_dispatch() {
        with_jit::<unsafe extern "C" fn(i32) -> i32>(
            r#"(module (func (export "f") (param i32) (result i32)
                  (block $exit (result i32)
                    (block $dflt
                      (block $c2
                        (block $c1
                          (block $c0
                            (br_table $c0 $c1 $c2 $dflt (local.get 0)))
                          (i32.const 10) (br $exit))
                        (i32.const 20) (br $exit))
                      (i32.const 30) (br $exit))
                    (i32.const 99))))"#,
            "f",
            |f| unsafe {
                assert_eq!(f(0), 10);
                assert_eq!(f(1), 20);
                assert_eq!(f(2), 30);
                assert_eq!(f(9), 99);
                assert_eq!(f(-1), 99);
            },
        );
    }

    #[test]
    fn div_rem_values() {
        // Normal-path results, incl. the two poison corners:
        // rem_s INT_MIN % -1 == 0 (wasm) and div by -1.
        with_jit::<unsafe extern "C" fn(i32, i32) -> i32>(
            r#"(module (func (export "dv") (param i32 i32) (result i32) (i32.div_s (local.get 0) (local.get 1)))
                      (func (export "rm") (param i32 i32) (result i32) (i32.rem_s (local.get 0) (local.get 1)))
                      (func (export "du") (param i32 i32) (result i32) (i32.div_u (local.get 0) (local.get 1)))
                      (func (export "ru") (param i32 i32) (result i32) (i32.rem_u (local.get 0) (local.get 1))))"#,
            "dv",
            |dv| unsafe {
                assert_eq!(dv(7, 2), 3);
                assert_eq!(dv(-7, 2), -3);
                assert_eq!(dv(i32::MIN, 1), i32::MIN);
                assert_eq!(dv(i32::MIN, i32::MIN), 1);
            },
        );
        with_jit::<unsafe extern "C" fn(i32, i32) -> i32>(
            r#"(module (func (export "rm") (param i32 i32) (result i32) (i32.rem_s (local.get 0) (local.get 1))))"#,
            "rm",
            |rm| unsafe {
                assert_eq!(rm(-7, 2), -1);
                assert_eq!(rm(i32::MIN, -1), 0);
                assert_eq!(rm(5, -1), 0);
            },
        );
        with_jit::<unsafe extern "C" fn(u32, u32) -> u32>(
            r#"(module (func (export "du") (param i32 i32) (result i32) (i32.div_u (local.get 0) (local.get 1)))
                      (func (export "ru") (param i32 i32) (result i32) (i32.rem_u (local.get 0) (local.get 1))))"#,
            "du",
            |du| unsafe {
                assert_eq!(du(7, 2), 3);
                assert_eq!(du(u32::MAX, 16), u32::MAX / 16);
            },
        );
        with_jit::<unsafe extern "C" fn(i64, i64) -> i64>(
            r#"(module (func (export "dv") (param i64 i64) (result i64) (i64.div_s (local.get 0) (local.get 1)))
                      (func (export "rm") (param i64 i64) (result i64) (i64.rem_s (local.get 0) (local.get 1))))"#,
            "rm",
            |rm| unsafe {
                assert_eq!(rm(i64::MIN, -1), 0);
                assert_eq!(rm(-9, 2), -1);
            },
        );
    }

    #[test]
    fn div_rem_traps() {
        // By-zero (all four ops) and signed overflow must die by
        // llvm.trap (signal), at O0 and at O2 (the pinned-module
        // SIGFPE at O2 came from the unguarded lowering).
        let cases: &[(&str, &str, &str)] = &[
            (
                "(i32.div_u (local.get 0) (local.get 1))",
                "int32_t f(int32_t, int32_t);",
                "printf(\"%d\\n\", f(7, 0));",
            ),
            (
                "(i32.div_s (local.get 0) (local.get 1))",
                "int32_t f(int32_t, int32_t);",
                "printf(\"%d\\n\", f(-2147483647 - 1, -1));",
            ),
            (
                "(i32.rem_u (local.get 0) (local.get 1))",
                "int32_t f(int32_t, int32_t);",
                "printf(\"%d\\n\", f(7, 0));",
            ),
            (
                "(i64.div_s (local.get 0) (local.get 1))",
                "int64_t f(int64_t, int64_t);",
                "printf(\"%lld\\n\", (long long)f(7, 0));",
            ),
            (
                "(i64.rem_s (local.get 0) (local.get 1))",
                "int64_t f(int64_t, int64_t);",
                "printf(\"%lld\\n\", (long long)f(7, 0));",
            ),
        ];
        for (expr, decls, body) in cases {
            let wat = format!(
                "(module (memory 1) (func (export \"f\") (param i32 i32) (result i32) {}))",
                // i64 cases adapt the signature below instead.
                expr
            );
            let (wat, decls, body) = if expr.contains("i64") {
                (
                    format!(
                        "(module (memory 1) (func (export \"f\") (param i64 i64) (result i64) {}))",
                        expr
                    ),
                    *decls,
                    *body,
                )
            } else {
                (wat, *decls, *body)
            };
            for opt in [0u32, 2u32] {
                let (_out, status) = run_linked_inner_opt(&wat, false, decls, body, opt);
                assert!(
                    !status.success(),
                    "div/rem trap case {expr} at opt {opt} must die by signal"
                );
            }
        }
        // rem_s INT_MIN % -1 is 0, not a trap (opt 2 included).
        let (out, status) = run_linked_inner_opt(
            r#"(module (memory 1)
                  (func (export "f") (param i32 i32) (result i32)
                    (i32.rem_s (local.get 0) (local.get 1))))"#,
            false,
            "int32_t f(int32_t, int32_t);",
            "printf(\"%d\\n\", f(-2147483647 - 1, -1));",
            2,
        );
        assert!(status.success(), "rem_s INT_MIN % -1 must not trap");
        assert_eq!(out, "0\n");
    }

    #[test]
    fn br_table_deep_nesting() {
        // 30 nested void blocks; br_table at the bottom targets
        // every depth. After each block's end (inside its parent)
        // a distinct constant is stored, so the result identifies
        // exactly which depth the dispatch exited to.
        let depth = 30i32;
        let mut wat = String::from(
            r#"(module (func (export "f") (param i32) (result i32) (local $r i32)
                  (block $done (block $exit"#,
        );
        for i in 0..depth {
            wat.push_str(&format!(" (block $b{i}"));
        }
        wat.push_str(" (br_table ");
        for d in 0..depth {
            wat.push_str(&format!("{d} "));
        }
        wat.push_str(&format!("{} (local.get 0))", depth));
        for i in (0..depth).rev() {
            wat.push_str(&format!(") (local.set $r (i32.const {})) (br $done)", 1000 + (29 - i) * 7));
        }
        wat.push_str(") (local.set $r (i32.const 9999))) (local.get $r)))");
        with_jit::<unsafe extern "C" fn(i32) -> i32>(&wat, "f", |f| unsafe {
            for k in 0..depth {
                assert_eq!(f(k), 1000 + k * 7, "br_table depth {k}");
            }
            assert_eq!(f(depth), 9999, "br_table default");
            assert_eq!(f(-1), 9999, "br_table negative default");
            assert_eq!(f(1000), 9999, "br_table large default");
        });
    }

    #[test]
    fn br_table_deep_value_blocks() {
        let depth = 30i32;
        let mut wat = String::from(
            r#"(module (func (export "f") (param i32) (result i32) (local $r i32)
                  (block $done (block $dflt (block $exit (result i32)"#,
        );
        for i in 0..depth {
            wat.push_str(&format!(" (block $b{i} (result i32)"));
        }
        wat.push_str(" (i32.const 777) (br_table ");
        for d in 0..=depth {
            wat.push_str(&format!("{d} "));
        }
        wat.push_str(&format!("{} (local.get 0))", depth + 1));
        for i in (0..depth).rev() {
            wat.push_str(&format!(
                ") (drop) (local.set $r (i32.const {})) (br $done) (i32.const 0)",
                1000 + (29 - i) * 7
            ));
        }
        wat.push_str(") (drop) (local.set $r (i32.const 8888)) (br $done)) (local.set $r (i32.const 9999))) (local.get $r)))");
        with_jit::<unsafe extern "C" fn(i32) -> i32>(&wat, "f", |f| unsafe {
            for k in 0..depth {
                assert_eq!(f(k), 1000 + k * 7, "value br_table depth {k}");
            }
            assert_eq!(f(depth), 8888, "value br_table exit depth");
            assert_eq!(f(depth + 5), 9999, "value br_table default");
            assert_eq!(f(-1), 9999, "value br_table negative default");
        });
    }

    #[test]
    fn br_table_repeated_depths() {
        // Regression (pinned-module func 152017 pattern): repeated
        // br_table depths after other depths intervened. The
        // dedupe reused eff_bb[seen_position], but eff_bb is
        // per-case (duplicates included), so indices drifted and
        // repeated depths landed on the wrong block (depth 16
        // went to depth 22's merge), corrupting guest snprintf
        // float formatting and every downstream initialize() path
        // that depended on it (measured 2026-12-11 via driver).
        let depth = 30i32;
        let pattern: [i32; 19] = [4, 22, 22, 16, 22, 9, 6, 16, 16, 16, 22, 6, 22, 2, 5, 3, 10, 1, 4];
        let mut wat = String::from(
            r#"(module (func (export "f") (param i32) (result i32) (local $r i32)
                  (block $done (block $exit"#,
        );
        for i in 0..depth {
            wat.push_str(&format!(" (block $b{i}"));
        }
        wat.push_str(" (br_table ");
        for d in pattern {
            wat.push_str(&format!("{d} "));
        }
        wat.push_str(&format!("{} (local.get 0))", depth));
        for i in (0..depth).rev() {
            wat.push_str(&format!(") (local.set $r (i32.const {})) (br $done)", 1000 + (29 - i) * 7));
        }
        wat.push_str(") (local.set $r (i32.const 9999))) (local.get $r)))");
        with_jit::<unsafe extern "C" fn(i32) -> i32>(&wat, "f", |f| unsafe {
            for (case, d) in pattern.iter().enumerate() {
                assert_eq!(f(case as i32), 1000 + d * 7, "case {case} depth {d}");
            }
            assert_eq!(f(100), 9999, "default");
        });
    }

    #[test]
    fn return_inside_if_preserves_values_below_frame() {
        // Regression (pinned-module func 146746 pattern): a value
        // computed before an `if` is still live after it on the
        // not-taken path, while the taken path returns early.
        // do_return used to clear the whole operand stack.
        with_jit::<unsafe extern "C" fn(i32) -> i32>(
            r#"(module (func (export "f") (param i32) (result i32)
                  (local.get 0) (local.get 0)
                  (if (then (i32.const 5) (return)))
                  (i32.const 1) (i32.add)))"#,
            "f",
            |f| unsafe {
                assert_eq!(f(41), 5); // taken path: early return
                assert_eq!(f(0), 1); // skipped path: v1 (0) + 1
            },
        );
    }

    #[test]
    fn br_to_outer_preserves_below_frame_values() {
        // Regression (pinned-module func 112922 pattern): a value
        // below inner frames must survive a `br` to an outer
        // block on one path when another path merges at the
        // inner frames and still needs that value.
        with_jit::<unsafe extern "C" fn(i32) -> i32>(
            r#"(module (func (export "f") (param i32) (result i32)
                  (block $b (result i32)
                    (i32.const 10)
                    (block $c (result i32)
                      (block $e
                        (br_if $e (local.get 0))
                        (br $b (i32.const 99)))
                      (i32.const 1)
                      (i32.add)))))"#,
            "f",
            |f| unsafe {
                assert_eq!(f(1), 11); // br_if path: x (10) + 1 survives
                assert_eq!(f(0), 99); // fallthrough path: br to outer
            },
        );
    }

    #[test]
    fn early_return_merges_at_exit() {
        with_jit::<unsafe extern "C" fn(i32) -> i32>(
            r#"(module (func (export "f") (param i32) (result i32)
                  (if (i32.eqz (local.get 0)) (then (i32.const 5) (return)))
                  (i32.const 9)))"#,
            "f",
            |f| unsafe {
                assert_eq!(f(0), 5);
                assert_eq!(f(1), 9);
            },
        );
    }

    #[test]
    fn dead_code_after_br() {
        with_jit::<unsafe extern "C" fn() -> i32>(
            r#"(module (func (export "f") (result i32)
                  (block $b (result i32)
                    (br $b (i32.const 44))
                    (unreachable)
                    (i32.const 55))))"#,
            "f",
            |f| unsafe {
                assert_eq!(f(), 44);
            },
        );
    }

    #[test]
    fn select_locals_and_globals() {
        with_jit::<unsafe extern "C" fn(i32, i32, i32) -> i32>(
            r#"(module (func (export "f") (param i32 i32 i32) (result i32) (local i32)
                  (local.set 3 (i32.add (local.get 0) (local.get 1)))
                  (select (local.get 3) (local.get 1) (local.get 2))))"#,
            "f",
            |f| unsafe {
                assert_eq!(f(10, 20, 1), 30);
                assert_eq!(f(10, 20, 0), 20);
            },
        );
        with_jit::<unsafe extern "C" fn(i32) -> i32>(
            r#"(module (global $g (mut i32) (i32.const 5))
                  (func (export "bump") (param i32) (result i32)
                    (global.set $g (i32.add (global.get $g) (local.get 0)))
                    (global.get $g)))"#,
            "bump",
            |f| unsafe {
                assert_eq!(f(1), 6);
                assert_eq!(f(2), 8); // global persists across calls
            },
        );
    }

    #[test]
    fn direct_call_and_multi_result() {
        with_jit::<unsafe extern "C" fn(i32) -> i32>(
            r#"(module
                  (func $pair (param i32) (result i32 i64)
                    (local.get 0) (i64.extend_i32_s (local.get 0)))
                  (func (export "f") (param i32) (result i32) (local i64)
                    (call $pair (local.get 0))
                    (local.set 1)
                    (i32.add (local.get 0) (i32.wrap_i64 (local.get 1)))))"#,
            "f",
            |f| unsafe {
                assert_eq!(f(21), 42);
                assert_eq!(f(-3), -6);
            },
        );
    }

    #[test]
    fn unsupported_simd_op_stubs_and_counts() {
        // Relaxed-SIMD stays unsupported in milestone 5 (zero sites
        // in the pinned module); its containing body stubs+counts.
        let (ir, stats) = ir_and_stats(
            r#"(module
                  (func (export "f") (result v128)
                    (i8x16.relaxed_swizzle
                      (v128.const i8x16 0 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15)
                      (i8x16.splat (i32.const 0)))))"#,
        );
        assert_eq!(stats.translated, 0, "{stats:?}");
        assert_eq!(stats.stubbed, 1, "{stats:?}");
        assert_eq!(
            stats.unsupported,
            vec![("I8x16RelaxedSwizzle".to_string(), 1)],
            "{stats:?}"
        );
        assert!(ir.contains("unreachable"), "{ir}");
    }

    #[test]
    fn simd_int_arith_and_lanes() {
        with_jit::<unsafe extern "C" fn(i32, i32) -> i32>(
            r#"(module (func (export "f") (param i32 i32) (result i32)
                  (i32x4.extract_lane 2
                    (i32x4.add (i32x4.splat (local.get 0))
                               (i32x4.splat (local.get 1))))))"#,
            "f",
            |f| unsafe {
                assert_eq!(f(19, 23), 42);
            },
        );
        // Saturating add wraps no lane; 200 + 100 saturates to 255.
        with_jit::<unsafe extern "C" fn() -> i32>(
            r#"(module (func (export "f") (result i32)
                  (i8x16.extract_lane_u 0
                    (i8x16.add_sat_u (i8x16.splat (i32.const 200))
                                     (i8x16.splat (i32.const 100))))))"#,
            "f",
            |f| unsafe {
                assert_eq!(f(), 255);
            },
        );
        with_jit::<unsafe extern "C" fn() -> i32>(
            r#"(module (func (export "f") (result i32)
                  (i8x16.extract_lane_s 0
                    (i8x16.sub_sat_s (i8x16.splat (i32.const -100))
                                     (i8x16.splat (i32.const 100))))))"#,
            "f",
            |f| unsafe {
                assert_eq!(f(), -128);
            },
        );
        // Shift count is masked modulo the lane width (17 & 15 = 1).
        with_jit::<unsafe extern "C" fn() -> i32>(
            r#"(module (func (export "f") (result i32)
                  (i16x8.extract_lane_u 3
                    (i16x8.shl (i16x8.splat (i32.const 3))
                               (i32.const 17)))))"#,
            "f",
            |f| unsafe {
                assert_eq!(f(), 6);
            },
        );
        // avgr_u: (100 + 101 + 1) / 2 = 101.
        with_jit::<unsafe extern "C" fn() -> i32>(
            r#"(module (func (export "f") (result i32)
                  (i8x16.extract_lane_u 0
                    (i8x16.avgr_u (i8x16.splat (i32.const 100))
                                  (i8x16.splat (i32.const 101))))))"#,
            "f",
            |f| unsafe {
                assert_eq!(f(), 101);
            },
        );
        with_jit::<unsafe extern "C" fn() -> i32>(
            r#"(module (func (export "f") (result i32)
                  (i8x16.extract_lane_s 0
                    (i8x16.min_s (i8x16.splat (i32.const -5))
                                (i8x16.splat (i32.const 3))))))"#,
            "f",
            |f| unsafe {
                assert_eq!(f(), -5);
            },
        );
        // Comparison lanes are all-ones masks.
        with_jit::<unsafe extern "C" fn() -> i32>(
            r#"(module (func (export "f") (result i32)
                  (i32x4.extract_lane 1
                    (i32x4.eq (i32x4.splat (i32.const 7))
                              (i32x4.splat (i32.const 7))))))"#,
            "f",
            |f| unsafe {
                assert_eq!(f(), -1);
            },
        );
        // Bitmask takes each lane's sign bit.
        with_jit::<unsafe extern "C" fn() -> i32>(
            r#"(module (func (export "f") (result i32)
                  (i8x16.bitmask (i8x16.splat (i32.const -1)))))"#,
            "f",
            |f| unsafe {
                assert_eq!(f(), 0xFFFF);
            },
        );
        with_jit::<unsafe extern "C" fn() -> i32>(
            r#"(module (func (export "f") (result i32)
                  (i32.add (i8x16.all_true (i8x16.splat (i32.const 5)))
                           (i32.mul (v128.any_true (v128.const i8x16 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0))
                                     (i32.const 10)))))"#,
            "f",
            |f| unsafe {
                assert_eq!(f(), 1);
            },
        );
        // Popcnt counts bits per i8 lane.
        with_jit::<unsafe extern "C" fn() -> i32>(
            r#"(module (func (export "f") (result i32)
                  (i8x16.extract_lane_u 0
                    (i8x16.popcnt (i8x16.splat (i32.const 0xF0))))))"#,
            "f",
            |f| unsafe {
                assert_eq!(f(), 4);
            },
        );
        //_abs wraps on INT_MIN (wasm semantics).
        with_jit::<unsafe extern "C" fn() -> i32>(
            r#"(module (func (export "f") (result i32)
                  (i8x16.extract_lane_s 0
                    (i8x16.abs (i8x16.splat (i32.const -128))))))"#,
            "f",
            |f| unsafe {
                assert_eq!(f(), -128);
            },
        );
    }

    #[test]
    fn simd_shuffle_swizzle_and_bitwise() {
        with_jit::<unsafe extern "C" fn() -> i32>(
            r#"(module (func (export "f") (result i32)
                  (i32.add
                    (i8x16.extract_lane_u 0
                      (i8x16.shuffle 16 0 17 1 18 2 19 3 20 4 21 5 22 6 23 7
                        (v128.const i8x16 0 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15)
                        (v128.const i8x16 100 101 102 103 104 105 106 107 108 109 110 111 112 113 114 115)))
                    (i32.mul
                      (i8x16.extract_lane_u 1
                        (i8x16.shuffle 16 0 17 1 18 2 19 3 20 4 21 5 22 6 23 7
                          (v128.const i8x16 0 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15)
                          (v128.const i8x16 100 101 102 103 104 105 106 107 108 109 110 111 112 113 114 115)))
                      (i32.const 1000)))))"#,
            "f",
            |f| unsafe {
                // lane0 picks b[0]=100, lane1 picks a[0]=0
                assert_eq!(f(), 100);
            },
        );
        // Swizzle: in-range indices select, out-of-range gives 0.
        with_jit::<unsafe extern "C" fn() -> i32>(
            r#"(module (func (export "f") (result i32)
                  (i32.add
                    (i8x16.extract_lane_u 0
                      (i8x16.swizzle
                        (v128.const i8x16 10 11 12 13 14 15 16 17 18 19 20 21 22 23 24 25)
                        (v128.const i8x16 3 200 0 15 0 0 0 0 0 0 0 0 0 0 0 0)))
                    (i32.mul
                      (i8x16.extract_lane_u 1
                        (i8x16.swizzle
                          (v128.const i8x16 10 11 12 13 14 15 16 17 18 19 20 21 22 23 24 25)
                          (v128.const i8x16 3 200 0 15 0 0 0 0 0 0 0 0 0 0 0 0)))
                      (i32.const 100)))))"#,
            "f",
            |f| unsafe {
                assert_eq!(f(), 13); // lane0 = a[3] = 13, lane1 = 0
            },
        );
        with_jit::<unsafe extern "C" fn() -> i32>(
            r#"(module (func (export "f") (result i32)
                  (i32.add
                    (i8x16.extract_lane_u 0
                      (v128.bitselect (i8x16.splat (i32.const -1))
                                      (i8x16.splat (i32.const 0))
                                      (i8x16.splat (i32.const 0x0F))))
                    (i32.mul
                      (i8x16.extract_lane_u 0
                        (v128.andnot (i8x16.splat (i32.const -1))
                                     (i8x16.splat (i32.const 0x0F))))
                      (i32.const 100)))))"#,
            "f",
            |f| unsafe {
                assert_eq!(f(), 0x0F + 0xF0 * 100); // bitselect 15, andnot 240
            },
        );
        // Replace lane truncates the i32 scalar to the lane width.
        with_jit::<unsafe extern "C" fn() -> i32>(
            r#"(module (func (export "f") (result i32)
                  (i8x16.extract_lane_u 4
                    (i8x16.replace_lane 4
                      (v128.const i8x16 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0)
                      (i32.const 300)))))"#,
            "f",
            |f| unsafe {
                assert_eq!(f(), 44); // 300 & 0xFF
            },
        );
    }

    #[test]
    fn simd_float_lanes() {
        with_jit::<unsafe extern "C" fn() -> f32>(
            r#"(module (func (export "f") (result f32)
                  (f32x4.extract_lane 1
                    (f32x4.add (f32x4.splat (f32.const 1.5))
                               (f32x4.splat (f32.const 2.25))))))"#,
            "f",
            |f| unsafe {
                assert_eq!(f().to_bits(), 3.75f32.to_bits());
            },
        );
        with_jit::<unsafe extern "C" fn() -> f32>(
            r#"(module (func (export "f") (result f32)
                  (f32x4.extract_lane 0
                    (f32x4.min (f32x4.splat (f32.const nan))
                               (f32x4.splat (f32.const 1))))))"#,
            "f",
            |f| unsafe {
                assert!(f().is_nan()); // wasm min propagates NaN
            },
        );
        with_jit::<unsafe extern "C" fn() -> f32>(
            r#"(module (func (export "f") (result f32)
                  (f32x4.extract_lane 0
                    (f32x4.pmin (f32x4.splat (f32.const 1))
                                (f32x4.splat (f32.const nan))))))"#,
            "f",
            |f| unsafe {
                assert_eq!(f(), 1.0); // pmin(1, nan) = 1 (nan < 1 is false)
            },
        );
        with_jit::<unsafe extern "C" fn() -> f64>(
            r#"(module (func (export "f") (result f64)
                  (f64x2.extract_lane 0
                    (f64x2.floor (f64x2.splat (f64.const 2.6))))))"#,
            "f",
            |f| unsafe {
                assert_eq!(f(), 2.0);
            },
        );
        with_jit::<unsafe extern "C" fn() -> i32>(
            r#"(module (func (export "f") (result i32)
                  (i32x4.extract_lane 0
                    (i32x4.trunc_sat_f32x4_s
                      (f32x4.splat (f32.const 1e30))))))"#,
            "f",
            |f| unsafe {
                assert_eq!(f(), i32::MAX);
            },
        );
        with_jit::<unsafe extern "C" fn() -> f64>(
            r#"(module (func (export "f") (result f64)
                  (f64x2.extract_lane 1
                    (f64x2.promote_low_f32x4
                      (f32x4.splat (f32.const 1.5))))))"#,
            "f",
            |f| unsafe {
                assert_eq!(f(), 1.5); // both low f32 lanes are 1.5
            },
        );
    }

    #[test]
    fn simd_cross_width() {
        with_jit::<unsafe extern "C" fn() -> i32>(
            r#"(module (func (export "f") (result i32)
                  (i32.add
                    (i16x8.extract_lane_u 0
                      (i16x8.extend_low_i8x16_u
                        (v128.const i8x16 200 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0)))
                    (i32.mul
                      (i16x8.extract_lane_s 0
                        (i16x8.extend_low_i8x16_s
                          (v128.const i8x16 200 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0)))
                      (i32.const 1000)))))"#,
            "f",
            |f| unsafe {
                assert_eq!(f(), 200 + (-56) * 1000);
            },
        );
        with_jit::<unsafe extern "C" fn() -> i32>(
            r#"(module (func (export "f") (result i32)
                  (i32.add
                    (i16x8.extract_lane_u 0
                      (i16x8.extadd_pairwise_i8x16_u
                        (v128.const i8x16 1 2 3 4 0 0 0 0 0 0 0 0 0 0 0 0)))
                    (i32.mul
                      (i16x8.extract_lane_u 1
                        (i16x8.extadd_pairwise_i8x16_u
                          (v128.const i8x16 1 2 3 4 0 0 0 0 0 0 0 0 0 0 0 0)))
                      (i32.const 100)))))"#,
            "f",
            |f| unsafe {
                assert_eq!(f(), 3 + 7 * 100); // (1+2) + (3+4)*100
            },
        );
        with_jit::<unsafe extern "C" fn() -> i32>(
            r#"(module (func (export "f") (result i32)
                  (i32x4.extract_lane 0
                    (i32x4.dot_i16x8_s (i16x8.splat (i32.const 3))
                                        (i16x8.splat (i32.const 4))))))"#,
            "f",
            |f| unsafe {
                assert_eq!(f(), 24); // 3*4 + 3*4
            },
        );
        with_jit::<unsafe extern "C" fn() -> i32>(
            r#"(module (func (export "f") (result i32)
                  (i32.add
                    (i8x16.extract_lane_s 0
                      (i8x16.narrow_i16x8_s (i16x8.splat (i32.const 300))
                                             (i16x8.splat (i32.const -300))))
                    (i32.mul
                      (i8x16.extract_lane_s 8
                        (i8x16.narrow_i16x8_s (i16x8.splat (i32.const 300))
                                               (i16x8.splat (i32.const -300))))
                      (i32.const 1000)))))"#,
            "f",
            |f| unsafe {
                assert_eq!(f(), 127 + (-128) * 1000); // clamped both ways
            },
        );
        with_jit::<unsafe extern "C" fn() -> i32>(
            r#"(module (func (export "f") (result i32)
                  (i32.add
                    (i16x8.extract_lane_s 0
                      (i16x8.q15mulr_sat_s (i16x8.splat (i32.const 16384))
                                            (i16x8.splat (i32.const 16384))))
                    (i32.mul
                      (i16x8.extract_lane_s 1
                        (i16x8.q15mulr_sat_s (i16x8.splat (i32.const 32767))
                                              (i16x8.splat (i32.const 32767))))
                      (i32.const 100000)))))"#,
            "f",
            |f| unsafe {
                // (32767^2 + 2^14) >> 15 = 32766 exactly (no clamp)
                assert_eq!(f(), 8192i32.wrapping_add(32766i32.wrapping_mul(100_000)));
            },
        );
        with_jit::<unsafe extern "C" fn() -> i64>(
            r#"(module (func (export "f") (result i64)
                  (i64x2.extract_lane 0
                    (i64x2.extmul_low_i32x4_s
                      (i32x4.splat (i32.const -3))
                      (i32x4.splat (i32.const 4))))))"#,
            "f",
            |f| unsafe {
                assert_eq!(f(), -12);
            },
        );
        // trunc_sat_f64x2_zero: high lanes are zero.
        with_jit::<unsafe extern "C" fn() -> i32>(
            r#"(module (func (export "f") (result i32)
                  (i32x4.extract_lane 3
                    (i32x4.trunc_sat_f64x2_s_zero
                      (f64x2.splat (f64.const 5.5))))))"#,
            "f",
            |f| unsafe {
                assert_eq!(f(), 0);
            },
        );
        // demote zero: high lanes zero.
        with_jit::<unsafe extern "C" fn() -> f32>(
            r#"(module (func (export "f") (result f32)
                  (f32x4.extract_lane 2
                    (f32x4.demote_f64x2_zero
                      (f64x2.splat (f64.const 1.5))))))"#,
            "f",
            |f| unsafe {
                assert_eq!(f(), 0.0);
            },
        );
    }

    #[test]
    fn simd_memory_linked() {
        let out = run_linked(
            r#"(module (memory 1)
                  (func (export "ld64splat") (result i32)
                    (i32.wrap_i64
                      (i64x2.extract_lane 0
                        (v128.load64_splat (i32.const 8)))))
                  (func (export "ld8x8u0") (result i32)
                    (i16x8.extract_lane_u 0
                      (v128.load8x8_u (i32.const 0))))
                  (func (export "ld8x8s0") (result i32)
                    (i16x8.extract_lane_s 0
                      (v128.load8x8_s (i32.const 0))))
                  (func (export "ld32zero") (result i32)
                    (i32x4.extract_lane 0 (v128.load32_zero (i32.const 4))))
                  (func (export "lane_rt") (result i32)
                    (v128.store8_lane 5 (i32.const 20)
                      (i8x16.splat (i32.const 77)))
                    (i8x16.extract_lane_u 5
                      (v128.load8_lane 5 (i32.const 20)
                        (v128.const i8x16 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0))))
                  (func (export "vload") (result i32)
                    (i8x16.extract_lane_u 15 (v128.load (i32.const 32))))
                  (func (export "vstore") (result i32)
                    (v128.store (i32.const 48)
                      (v128.const i8x16 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16))
                    (i8x16.extract_lane_u 3 (v128.load offset=1 (i32.const 48)))))"#,
            false,
            "int32_t ld64splat(void); int32_t ld8x8u0(void);\n\
             int32_t ld8x8s0(void); int32_t ld32zero(void);\n\
             int32_t lane_rt(void); int32_t vload(void); int32_t vstore(void);",
            r#"mem[0] = 0x80; mem[1] = 1; mem[4] = 42; mem[8] = 5;
               memcpy(mem + 32, "\x01\x02\x03\x04\x05\x06\x07\x08\x09\x0a\x0b\x0c\x0d\x0e\x0f\x10", 16);
               int vs = vstore();
               printf("splat %d u0 %d s0 %d z %d lane %d vl %d vs %d byte48 %d\n",
                      ld64splat(), ld8x8u0(), ld8x8s0(), ld32zero(),
                      lane_rt(), vload(), vs, mem[48]);"#,
        );
        // vs: load offset=1 lane3 reads byte 52 = 5 (stored byte 4).
        assert_eq!(
            out,
            "splat 5 u0 128 s0 -128 z 42 lane 77 vl 16 vs 5 byte48 1\n"
        );
        // Out-of-bounds v128 load traps via the checked guard.
        let (_out, status) = run_linked_inner(
            r#"(module (memory 1)
                  (func (export "f") (param i32) (result i32)
                    (i8x16.extract_lane_u 0 (v128.load (local.get 0)))))"#,
            false,
            "int32_t f(int32_t);",
            "printf(\"v %d\\n\", f(65530));",
        );
        assert!(!status.success(), "oob v128.load must trap");
    }

    const MEM_WAT: &str = r#"(module (memory 1)
          (func (export "ld8s") (param i32) (result i32) (i32.load8_s (local.get 0)))
          (func (export "ld8u") (param i32) (result i32) (i32.load8_u (local.get 0)))
          (func (export "ld16s") (param i32) (result i32) (i32.load16_s (local.get 0)))
          (func (export "ld16u") (param i32) (result i32) (i32.load16_u (local.get 0)))
          (func (export "ld32s64") (param i32) (result i64) (i64.load32_s (local.get 0)))
          (func (export "unalign") (result i32) (i32.load offset=1 (i32.const 0)))
          (func (export "roundtrip") (param i32 i64) (result i64)
            (i64.store (local.get 0) (local.get 1)) (i64.load (local.get 0)))
          (func (export "store8") (param i32 i32) (result i32)
            (i32.store8 (local.get 0) (local.get 1)) (i32.load8_u (local.get 0)))
          (func (export "f64rt") (param i32 f64) (result f64)
            (f64.store (local.get 0) (local.get 1)) (f64.load (local.get 0))))"#;

    #[test]
    fn scalar_loads_and_stores_linked() {
        let out = run_linked(
            MEM_WAT,
            false,
            "int32_t ld8s(int32_t); int32_t ld8u(int32_t);\n\
             int32_t ld16s(int32_t); int32_t ld16u(int32_t);\n\
             int64_t ld32s64(int32_t); int32_t unalign(void);\n\
             int64_t roundtrip(int32_t, int64_t);\n\
             int32_t store8(int32_t, int32_t); double f64rt(int32_t, double);",
            r#"mem[0] = 0x80;
               printf("ld8 %d %d\n", ld8s(0), ld8u(0));
               mem[1] = 0xFF;
               printf("ld16 %d %d\n", ld16s(0), ld16u(0));
               mem[2] = 0x7F; mem[3] = 0xFF; mem[4] = 0x11;
               printf("ld32 %lld unalign %d\n", (long long)ld32s64(0), unalign());
               { int64_t rt = roundtrip(16, -42);
                 printf("rt %lld %d\n", (long long)rt, (int)mem[16]); }
               printf("store8 %d\n", store8(32, 0x1AB));
               { double d = f64rt(40, 1.5); uint64_t bits; memcpy(&bits, &d, 8);
                 printf("f64 %llx\n", (unsigned long long)bits); }"#,
        );
        let expected = format!(
            "ld8 -128 128\nld16 -128 {}\nld32 {} unalign {}\nrt -42 214\nstore8 171\nf64 {:x}\n",
            0xFF80,
            0xFF7FFF80u32 as i32 as i64,
            0x11FF7FFFu32 as i32,
            1.5f64.to_bits(),
        );
        assert_eq!(out, expected);
    }

    #[test]
    fn memory_size_and_grow_forwarding() {
        const WAT: &str = r#"(module (memory 2)
              (func (export "size") (result i32) (memory.size))
              (func (export "grow") (param i32) (result i32)
                (memory.grow (local.get 0))))"#;
        let out = run_linked(
            WAT,
            false,
            "int32_t size(void); int32_t grow(int32_t);",
            "printf(\"size %d grow %d\\n\", size(), grow(1));",
        );
        assert_eq!(out, "size 1 grow -1\n"); // grow: host failure forwarded
    }

    #[test]
    fn bulk_fill_and_copy_linked() {
        const WAT: &str = r#"(module (memory 1)
              (func (export "fill") (param i32 i32 i32) (result i32)
                (memory.fill (local.get 0) (local.get 1) (local.get 2))
                (i32.load8_u (i32.add (local.get 0) (i32.const 1))))
              (func (export "copy") (param i32 i32 i32) (result i32)
                (memory.copy (local.get 0) (local.get 1) (local.get 2))
                (i32.load (local.get 0))))"#;
        let out = run_linked(
            WAT,
            false,
            "int32_t fill(int32_t, int32_t, int32_t);\n\
             int32_t copy(int32_t, int32_t, int32_t);",
            r#"{ int32_t r = fill(100, 0x1EF, 10);
                 printf("fill %d %d %d\n", r, (int)mem[100], (int)mem[110]); }
               memcpy(mem, "abcd", 4);
               printf("copy %d %.4s\n", copy(1, 0, 3), mem);"#,
        );
        // copy() loads at its dest argument (1): bytes 61 62 63 00.
        assert_eq!(
            out,
            format!("fill 239 239 0\ncopy {} aabc\n", 0x0063_6261i32)
        );
    }

    #[test]
    fn bulk_init_drop_and_active_lengths_linked() {
        const WAT: &str = r#"(module (memory 1)
              (data $seg "hello")
              (data (i32.const 0) "zz")
              (func (export "seq") (result i32)
                (memory.init $seg (i32.const 100) (i32.const 1) (i32.const 3))
                (data.drop $seg)
                (memory.init $seg (i32.const 200) (i32.const 0) (i32.const 0))
                (i32.add (i32.load8_u (i32.const 100))
                         (i32.load8_u (i32.const 200)))))"#;
        let out = run_linked(
            WAT,
            false,
            "int32_t seq(void);",
            "mem[200] = 2; printf(\"seq %d %.3s\\n\", seq(), mem + 100);",
        );
        assert_eq!(out, format!("seq {} ell\n", b'e' as i32 + 2));
        // Static length table: passive 5, active already dropped (0).
        let (ir, _stats) = ir_and_stats(WAT);
        assert!(ir.contains("[2 x i64] [i64 5, i64 0]"), "{ir}");
    }

    #[test]
    fn memory64_load_and_size_linked() {
        const WAT: &str = r#"(module (memory i64 1)
              (func (export "ld") (param i64) (result i32) (i32.load (local.get 0)))
              (func (export "size") (result i64) (memory.size)))"#;
        let out = run_linked(
            WAT,
            true,
            "int32_t ld(int64_t); int64_t size(void);",
            r#"{ int32_t v = 0x12345678; memcpy(mem + 8, &v, 4); }
               printf("ld %d size %lld\n", ld(8), (long long)size());"#,
        );
        assert_eq!(out, format!("ld {} size 1\n", 0x1234_5678));
    }

    #[test]
    fn memory_ops_emit_bounds_checks_and_bulk_intrinsics() {
        let (ir, stats) = ir_and_stats(
            r#"(module (memory 1)
                  (func (export "f") (param i32) (result i32)
                    (i32.load (local.get 0)))
                  (func (export "g") (param i32 i32 i32)
                    (memory.copy (local.get 0) (local.get 1) (local.get 2))
                    (memory.fill (local.get 0) (local.get 1) (local.get 2))))"#,
        );
        assert_eq!(stats.translated, 2, "{stats:?}");
        assert!(ir.contains("@weblox_memory_len"), "{ir}");
        assert!(ir.contains("declare i32 @weblox_memory_grow(i32)"), "{ir}");
        assert!(ir.contains("mem.trap"), "{ir}");
        assert!(ir.contains("align 1"), "{ir}");
        assert!(ir.contains("@llvm.memmove"), "{ir}");
        assert!(ir.contains("@llvm.memset"), "{ir}");
    }

    #[test]
    fn call_indirect_dispatch_and_duplicate_type() {
        // $inc is declared with $sig, $dbl with the structurally
        // identical $sig_dup, and the call site uses $sig_dup:
        // canonical (structural) type ids must match all of these.
        with_jit::<unsafe extern "C" fn(i32, i32) -> i32>(
            r#"(module
                  (type $sig (func (param i32) (result i32)))
                  (type $sig_dup (func (param i32) (result i32)))
                  (table 2 funcref)
                  (func $inc (type $sig) (i32.add (local.get 0) (i32.const 1)))
                  (func $dbl (type $sig_dup) (i32.mul (local.get 0) (i32.const 2)))
                  (elem (i32.const 0) $inc $dbl)
                  (func (export "f") (param i32 i32) (result i32)
                    (call_indirect (type $sig_dup) (local.get 1) (local.get 0))))"#,
            "f",
            |f| unsafe {
                assert_eq!(f(0, 41), 42);
                assert_eq!(f(1, 21), 42);
            },
        );
        // Multi-result indirect call: struct results extracted.
        with_jit::<unsafe extern "C" fn() -> i32>(
            r#"(module
                  (table 1 funcref)
                  (func $pair (result i32 i64) (i32.const 20) (i64.const 22))
                  (elem (i32.const 0) $pair)
                  (func (export "f") (result i32) (local i64)
                    (call_indirect (result i32 i64) (i32.const 0))
                    (local.set 0)
                    (i32.add (i32.wrap_i64 (local.get 0)))))"#,
            "f",
            |f| unsafe {
                assert_eq!(f(), 42);
            },
        );
    }

    #[test]
    fn call_indirect_table64() {
        const WAT: &str = r#"(module
              (table i64 2 funcref)
              (func $inc (param i32) (result i32) (i32.add (local.get 0) (i32.const 1)))
              (elem (i64.const 0) $inc)
              (func (export "f") (param i64) (result i32)
                (call_indirect (param i32) (result i32) (i32.const 41) (local.get 0)))
              (func (export "size") (result i64) (table.size)))"#;
        with_jit::<unsafe extern "C" fn(i64) -> i32>(WAT, "f", |f| unsafe {
            assert_eq!(f(0), 42);
        });
        with_jit::<unsafe extern "C" fn() -> i64>(WAT, "size", |f| unsafe {
            assert_eq!(f(), 2);
        });
    }

    #[test]
    fn table_get_set_fill() {
        with_jit::<unsafe extern "C" fn() -> i32>(
            r#"(module
                  (table 4 funcref)
                  (func $a (result i32) (i32.const 10))
                  (func $b (result i32) (i32.const 20))
                  (elem (i32.const 0) $a)
                  (elem declare func $b)
                  (func $get (param i32) (result i32)
                    (local.get 0) (local.tee 0) (table.get) (drop)
                    (local.get 0) (call_indirect (result i32)))
                  (func (export "f") (result i32)
                    (table.set (i32.const 1) (ref.func $b))
                    (table.fill (i32.const 2) (ref.func $a) (i32.const 2))
                    (i32.add (i32.add (call $get (i32.const 0)) (call $get (i32.const 1)))
                             (i32.add (call $get (i32.const 2)) (call $get (i32.const 3))))))"#,
            "f",
            |f| unsafe {
                assert_eq!(f(), 50);
            },
        );
    }

    #[test]
    fn table_copy_overlap_is_memmove() {
        // dst > src with overlap: memmove semantics copy the
        // original $c into slot 3 (a forward loop would put $a).
        with_jit::<unsafe extern "C" fn() -> i32>(
            r#"(module
                  (table 6 funcref)
                  (func $a (result i32) (i32.const 1))
                  (func $b (result i32) (i32.const 2))
                  (func $c (result i32) (i32.const 3))
                  (elem (i32.const 0) $a $b $c)
                  (func (export "f") (result i32)
                    (table.copy (i32.const 1) (i32.const 0) (i32.const 3))
                    (call_indirect (result i32) (i32.const 3))))"#,
            "f",
            |f| unsafe {
                assert_eq!(f(), 3);
            },
        );
    }

    #[test]
    fn table_init_and_elem_drop() {
        with_jit::<unsafe extern "C" fn() -> i32>(
            r#"(module
                  (table 5 funcref)
                  (func $a (result i32) (i32.const 10))
                  (func $b (result i32) (i32.const 20))
                  (elem $seg func $a $b)
                  (func (export "f") (result i32)
                    (table.init $seg (i32.const 1) (i32.const 0) (i32.const 2))
                    (elem.drop $seg)
                    (table.init $seg (i32.const 3) (i32.const 0) (i32.const 0))
                    (i32.add (call_indirect (result i32) (i32.const 1))
                             (call_indirect (result i32) (i32.const 2)))))"#,
            "f",
            |f| unsafe {
                assert_eq!(f(), 30);
            },
        );
    }

    #[test]
    fn table_grow_and_size() {
        const WAT: &str = r#"(module
              (table 2 4 funcref)
              (global $grew (mut i32) (i32.const 0))
              (func $a (result i32) (i32.const 10))
              (elem (i32.const 0) $a)
              (func (export "f") (result i32)
                (if (i32.eqz (global.get $grew))
                  (then (global.set $grew (i32.const 1))
                        (drop (table.grow (ref.func $a) (i32.const 2)))))
                (i32.add (i32.mul (table.size) (i32.const 100))
                         (call_indirect (result i32) (i32.const 3)))))"#;
        with_jit::<unsafe extern "C" fn() -> i32>(WAT, "f", |f| unsafe {
            assert_eq!(f(), 410); // size 4 * 100 + slot3 (10)
            assert_eq!(f(), 410); // grow-once guard: no regrow
        });
        // Growing past the maximum returns -1 and changes nothing.
        with_jit::<unsafe extern "C" fn() -> i32>(
            r#"(module
                  (table 2 2 funcref)
                  (func $a (result i32) (i32.const 10))
                  (elem declare func $a)
                  (func (export "f") (result i32)
                    (table.grow (ref.func $a) (i32.const 1))))"#,
            "f",
            |f| unsafe {
                assert_eq!(f(), -1);
            },
        );
    }

    #[test]
    fn call_indirect_traps_linked() {
        // Null slot.
        let (_out, status) = run_linked_inner(
            r#"(module (memory 1) (table 2 funcref)
                  (func $a (result i32) (i32.const 7))
                  (elem (i32.const 0) $a)
                  (func (export "f") (param i32) (result i32)
                    (call_indirect (result i32) (local.get 0))))"#,
            false,
            "int32_t f(int32_t);",
            "printf(\"v %d\\n\", f(1));",
        );
        assert!(!status.success(), "null call_indirect must trap");
        // Out-of-bounds index.
        let (_out, status) = run_linked_inner(
            r#"(module (memory 1) (table 2 funcref)
                  (func $a (result i32) (i32.const 7))
                  (elem (i32.const 0) $a)
                  (func (export "f") (param i32) (result i32)
                    (call_indirect (result i32) (local.get 0))))"#,
            false,
            "int32_t f(int32_t);",
            "printf(\"v %d\\n\", f(99));",
        );
        assert!(!status.success(), "oob call_indirect must trap");
        // Type mismatch: slot holds (i32)->i32, call site wants (i64)->i32.
        let (_out, status) = run_linked_inner(
            r#"(module (memory 1) (table 1 funcref)
                  (type $want (func (param i64) (result i32)))
                  (func $a (param i32) (result i32) (i32.const 7))
                  (elem (i32.const 0) $a)
                  (func (export "f") (param i32) (result i32)
                    (call_indirect (type $want)
                      (i64.extend_i32_u (local.get 0)) (i32.const 0))))"#,
            false,
            "int32_t f(int32_t);",
            "printf(\"v %d\\n\", f(1));",
        );
        assert!(!status.success(), "type-mismatched call_indirect must trap");
    }

    #[test]
    fn call_indirect_ir_and_unbounded_grow_stub() {
        let (ir, stats) = ir_and_stats(
            r#"(module (table 2 4 funcref)
                  (func $a (result i32) (i32.const 10))
                  (elem (i32.const 0) $a)
                  (func (export "f") (result i32)
                    (drop (table.grow (ref.func $a) (i32.const 1)))
                    (call_indirect (result i32) (i32.const 0))))"#,
        );
        assert_eq!(stats.translated, 2, "{stats:?}");
        assert!(ir.contains("@weblox_desc0"), "{ir}");
        assert!(ir.contains("@weblox_table0_len"), "{ir}");
        assert!(ir.contains("icmp eq i32"), "{ir}");
        // Unbounded grow stays unsupported (counted stub).
        let (_ir, stats) = ir_and_stats(
            r#"(module (table 2 funcref)
                  (func (export "f") (result i32)
                    (table.grow (ref.null func) (i32.const 1))))"#,
        );
        assert_eq!(stats.stubbed, 1, "{stats:?}");
        assert_eq!(
            stats.unsupported,
            vec![("TableGrow".to_string(), 1)],
            "{stats:?}"
        );
    }

    #[test]
    fn import_call_is_direct() {
        let (ir, stats) = ir_and_stats(
            r#"(module (import "env" "log" (func (param i32)))
                  (func (export "f") (param i32) (call 0 (local.get 0))))"#,
        );
        assert_eq!(stats.translated, 1, "{stats:?}");
        assert!(ir.contains("call void @w2c_env_log("), "{ir}");
    }

    const ATOMIC_WAT: &str = r#"(module (memory 1 1 shared)
          (func (export "fence") (atomic.fence))
          (func (export "ld") (param i32) (result i32) (i32.atomic.load (local.get 0)))
          (func (export "st") (param i32 i32) (i32.atomic.store (local.get 0) (local.get 1)))
          (func (export "add") (param i32 i32) (result i32) (i32.atomic.rmw.add (local.get 0) (local.get 1)))
          (func (export "sub") (param i32 i32) (result i32) (i32.atomic.rmw.sub (local.get 0) (local.get 1)))
          (func (export "band") (param i32 i32) (result i32) (i32.atomic.rmw.and (local.get 0) (local.get 1)))
          (func (export "bor") (param i32 i32) (result i32) (i32.atomic.rmw.or (local.get 0) (local.get 1)))
          (func (export "bxor") (param i32 i32) (result i32) (i32.atomic.rmw.xor (local.get 0) (local.get 1)))
          (func (export "xchg") (param i32 i32) (result i32) (i32.atomic.rmw.xchg (local.get 0) (local.get 1)))
          (func (export "cas") (param i32 i32 i32) (result i32) (i32.atomic.rmw.cmpxchg (local.get 0) (local.get 1) (local.get 2)))
          (func (export "ld8") (param i32) (result i32) (i32.atomic.load8_u (local.get 0)))
          (func (export "st8") (param i32 i32) (i32.atomic.store8 (local.get 0) (local.get 1)))
          (func (export "add8") (param i32 i32) (result i32) (i32.atomic.rmw8.add_u (local.get 0) (local.get 1)))
          (func (export "cas8") (param i32 i32 i32) (result i32) (i32.atomic.rmw8.cmpxchg_u (local.get 0) (local.get 1) (local.get 2)))
          (func (export "ld16u") (param i32) (result i32) (i32.atomic.load16_u (local.get 0)))
          (func (export "cas16") (param i32 i32 i32) (result i32) (i32.atomic.rmw16.cmpxchg_u (local.get 0) (local.get 1) (local.get 2)))
          (func (export "ld64") (param i32) (result i64) (i64.atomic.load (local.get 0)))
          (func (export "st64") (param i32 i64) (i64.atomic.store (local.get 0) (local.get 1)))
          (func (export "add64") (param i32 i64) (result i64) (i64.atomic.rmw.add (local.get 0) (local.get 1)))
          (func (export "add32u64") (param i32 i64) (result i64) (i64.atomic.rmw32.add_u (local.get 0) (local.get 1))))"#;

    #[test]
    fn atomic_load_store_rmw_linked() {
        // Each printf's calls are sequenced into separate
        // statements: C argument evaluation order is unspecified
        // and an RMW mutates what a following ld would read.
        let out = run_linked(
            ATOMIC_WAT,
            false,
            "void fence(void);\n\
             int32_t ld(int32_t); void st(int32_t, int32_t);\n\
             int32_t add(int32_t, int32_t); int32_t sub(int32_t, int32_t);\n\
             int32_t band(int32_t, int32_t); int32_t bor(int32_t, int32_t);\n\
             int32_t bxor(int32_t, int32_t); int32_t xchg(int32_t, int32_t);\n\
             int32_t cas(int32_t, int32_t, int32_t);\n\
             int32_t ld8(int32_t); void st8(int32_t, int32_t);\n\
             int32_t add8(int32_t, int32_t); int32_t cas8(int32_t, int32_t, int32_t);\n\
             int32_t ld16u(int32_t); int32_t cas16(int32_t, int32_t, int32_t);\n\
             int64_t ld64(int32_t); void st64(int32_t, int64_t);\n\
             int64_t add64(int32_t, int64_t); int64_t add32u64(int32_t, int64_t);",
            r#"fence();
               st(0, 10);
               { int v = ld(0); printf("ld %d\n", v); }
               { int o = add(0, 5); int v = ld(0); printf("add %d %d\n", o, v); }
               { int o = sub(0, 3); int v = ld(0); printf("sub %d %d\n", o, v); }
               { int o = band(0, 10); int v = ld(0); printf("and %d %d\n", o, v); }
               { int o = bor(0, 7); int v = ld(0); printf("or %d %d\n", o, v); }
               { int o = bxor(0, 15); int v = ld(0); printf("xor %d %d\n", o, v); }
               { int o = xchg(0, 77); int v = ld(0); printf("xchg %d %d\n", o, v); }
               { int o = cas(0, 77, 99); int v = ld(0); printf("casok %d %d\n", o, v); }
               { int o = cas(0, 77, 7); int v = ld(0); printf("casfail %d %d\n", o, v); }
               st64(8, 0x1122334455667788LL);
               { long long v = ld64(8); printf("ld64 %llx\n", (unsigned long long)v); }
               { long long o = add64(8, 8); long long v = ld64(8);
                 printf("add64 %llx %llx\n", (unsigned long long)o, (unsigned long long)v); }
               { int o = add8(8, 128); int v9 = ld8(9); printf("add8 %d b9 %d\n", o, v9); }
               { int o = cas8(8, 16, 200); int v = ld8(8); printf("cas8ok %d %d\n", o, v); }
               { int o = cas8(8, 16, 7); int v = ld8(8); printf("cas8fail %d %d\n", o, v); }
               { int o = cas16(8, 0x77c8, 0x1234); int v = ld16u(8);
                 printf("cas16 %d %x\n", o, v); }
               { long long o = add32u64(8, 1); printf("add32 %llx\n", (unsigned long long)o); }
               { st8(16, 0x1AB); int v = ld8(16); printf("st8 %d\n", v); }"#,
        );
        assert_eq!(
            out,
            "ld 10\n\
             add 10 15\n\
             sub 15 12\n\
             and 12 8\n\
             or 8 15\n\
             xor 15 0\n\
             xchg 0 77\n\
             casok 77 99\n\
             casfail 99 99\n\
             ld64 1122334455667788\n\
             add64 1122334455667788 1122334455667790\n\
             add8 144 b9 119\n\
             cas8ok 16 200\n\
             cas8fail 200 200\n\
             cas16 30664 1234\n\
             add32 55661234\n\
             st8 171\n"
        );
        // cas16: old = 0x77c8 = 30664 (printed decimal), stored
        // 0x1234 (printed hex).
        let (_ir, stats) = ir_and_stats(ATOMIC_WAT);
        assert_eq!(stats.translated, 20, "{stats:?}");
        assert_eq!(stats.stubbed, 0, "{stats:?}");
    }

    #[test]
    fn atomic_wait_notify_linked() {
        // Harness host wait never parks (see run_linked_inner):
        // equal+timeout0 -> 2, not-equal -> 1, notify -> 0.
        let out = run_linked(
            r#"(module (memory 1 1 shared)
                  (func (export "wait32") (param i32 i32 i64) (result i32)
                    (memory.atomic.wait32 (local.get 0) (local.get 1) (local.get 2)))
                  (func (export "wait64") (param i32 i64 i64) (result i32)
                    (memory.atomic.wait64 (local.get 0) (local.get 1) (local.get 2)))
                  (func (export "notify") (param i32 i32) (result i32)
                    (memory.atomic.notify (local.get 0) (local.get 1)))
                  (func (export "wait32off") (param i32 i32 i64) (result i32)
                    (memory.atomic.wait32 offset=4 (local.get 0) (local.get 1) (local.get 2))))"#,
            false,
            "int32_t wait32(int32_t, int32_t, int64_t);\n\
             int32_t wait64(int32_t, int64_t, int64_t);\n\
             int32_t notify(int32_t, int32_t);\n\
             int32_t wait32off(int32_t, int32_t, int64_t);",
            r#"{ uint32_t v = 0x11223344; memcpy(mem, &v, 4);
                  uint32_t w = 777; memcpy(mem + 4, &w, 4);
                  uint64_t u = 12345; memcpy(mem + 8, &u, 8); }
               printf("w32eq %d\n", wait32(0, 0x11223344, 0));
               printf("w32ne %d\n", wait32(0, 99, 0));
               printf("w32neinf %d\n", wait32(0, 99, -1));
               printf("w32off %d\n", wait32off(0, 777, 0));
               printf("w64eq %d\n", wait64(8, 12345, 0));
               printf("w64ne %d\n", wait64(8, 1, 0));
               printf("notify %d\n", notify(0, 3));"#,
        );
        assert_eq!(
            out,
            "w32eq 2\nw32ne 1\nw32neinf 1\nw32off 2\nw64eq 2\nw64ne 1\nnotify 0\n"
        );
    }

    #[test]
    fn atomic_traps_linked() {
        // Each case must die via the guard trap blocks (no
        // success exit, and the driver's printf never runs).
        let cases: &[(&str, &str, &str)] = &[
            // unaligned i32 atomic load (addr 2)
            (
                r#"(module (memory 1 1 shared)
                      (func (export "f") (param i32) (result i32)
                        (i32.atomic.load (local.get 0))))"#,
                "int32_t f(int32_t);",
                "printf(\"v %d\\n\", f(2));",
            ),
            // unaligned i64 atomic rmw (addr 4)
            (
                r#"(module (memory 1 1 shared)
                      (func (export "f") (param i32 i64) (result i64)
                        (i64.atomic.rmw.add (local.get 0) (local.get 1))))"#,
                "int64_t f(int32_t, int64_t);",
                "printf(\"v %lld\\n\", (long long)f(4, 1));",
            ),
            // out-of-bounds atomic store (aligned, one past end)
            (
                r#"(module (memory 1 1 shared)
                      (func (export "f") (param i32 i32)
                        (i32.atomic.store (local.get 0) (local.get 1))))"#,
                "void f(int32_t, int32_t);",
                "f(65536, 1); printf(\"survived\\n\");",
            ),
            // unaligned wait32 (addr 2)
            (
                r#"(module (memory 1 1 shared)
                      (func (export "f") (param i32 i32 i64) (result i32)
                        (memory.atomic.wait32 (local.get 0) (local.get 1) (local.get 2))))"#,
                "int32_t f(int32_t, int32_t, int64_t);",
                "printf(\"v %d\\n\", f(2, 0, 0));",
            ),
            // wait32 on a non-shared memory traps even when the
            // value would not match (Node oracle 2026-12-09)
            (
                r#"(module (memory 1)
                      (func (export "f") (param i32 i32 i64) (result i32)
                        (memory.atomic.wait32 (local.get 0) (local.get 1) (local.get 2))))"#,
                "int32_t f(int32_t, int32_t, int64_t);",
                "printf(\"v %d\\n\", f(0, 99, 0));",
            ),
            // notify crossing the end (65533 + 4 > 65536)
            (
                r#"(module (memory 1 1 shared)
                      (func (export "f") (param i32 i32) (result i32)
                        (memory.atomic.notify (local.get 0) (local.get 1))))"#,
                "int32_t f(int32_t, int32_t);",
                "printf(\"v %d\\n\", f(65533, 1));",
            ),
        ];
        for (wat, decls, body) in cases {
            let (out, status) = run_linked_inner(wat, false, decls, body);
            assert!(!status.success(), "atomic trap case must fail: {wat}");
            assert!(
                !out.contains("survived") && !out.starts_with("v "),
                "trap case printed a result: {out:?} for {wat}"
            );
        }
    }

    #[test]
    fn atomic_ir_seq_cst_and_guards() {
        let (ir, stats) = ir_and_stats(
            r#"(module (memory 1 1 shared)
                  (func (export "f") (param i32 i32 i32) (result i32)
                    (atomic.fence)
                    (i32.atomic.store (local.get 0) (local.get 1))
                    (drop (i32.atomic.rmw.add (local.get 0) (local.get 1)))
                    (i32.add
                      (i32.atomic.load (local.get 0))
                      (i32.atomic.rmw.cmpxchg
                        (local.get 0) (local.get 1) (local.get 2))))
                  (func (export "w") (param i32 i32 i64) (result i32)
                    (memory.atomic.wait32 (local.get 0) (local.get 1) (local.get 2))))"#,
        );
        assert_eq!(stats.translated, 2, "{stats:?}");
        assert_eq!(stats.stubbed, 0, "{stats:?}");
        assert!(ir.contains("load atomic i32"), "{ir}");
        assert!(ir.contains("store atomic i32"), "{ir}");
        assert!(ir.contains("atomicrmw"), "{ir}");
        assert!(ir.contains("cmpxchg"), "{ir}");
        assert!(ir.contains("fence seq_cst"), "{ir}");
        assert!(ir.contains("seq_cst"), "{ir}");
        // natural alignment claimed on the atomic load/store
        assert!(ir.contains("align 4"), "{ir}");
        // Memory32 + guard-page elision: bounds guard gone,
        // alignment guard trap block remains.
        assert!(!ir.contains("mem.trap"), "{ir}");
        assert!(ir.contains("atomic.trap"), "{ir}");
        // wait forwards to the host contract
        assert!(
            ir.contains("@weblox_mem_atomic_wait32(i64, i32, i64)"),
            "{ir}"
        );
    }

    /// EH fixtures run on the linked harness (setjmp/longjmp
    /// across JIT frames is not the shape under test; the object
    /// path is). Expected values are the Deno/V8 15 oracle results
    /// for the same modules, measured 2026-12-09.
    #[test]
    fn eh_basic_linked() {
        let out = run_linked(
            r#"(module (memory 1)
              (tag $t (param i32))
              (tag $v (param i32))
              (func $thrower (param i32) (throw $t (local.get 0)))
              (func (export "basic") (result i32)
                (block $outer (result i32)
                  (try_table (result i32) (catch $t $outer)
                    (throw $t (i32.const 41)))
                  (drop) (i32.const 0)))
              (func (export "below") (param i32) (result i32)
                (block $o (result i32)
                  (local.get 0)
                  (try_table (catch $t $o) (throw $t (i32.const 41)))
                  (unreachable)))
              (func (export "crossfn") (result i32)
                (block $o (result i32)
                  (try_table (catch $t $o) (call $thrower (i32.const 63)))
                  (unreachable)))
              (func (export "normal") (result i32)
                (block $done (result i32)
                  (block $x
                    (i32.const 30)
                    (try_table (param i32) (result i32) (catch_all $x)
                      (i32.const 12) (i32.add))
                    (drop))
                  (i32.const 42)))
              (func (export "nomatch") (result i32)
                (block $done (result i32)
                  (block $x
                    (try_table (catch_all $x)
                      (block $mid (result i32)
                        (try_table (catch $v $mid) (throw $t (i32.const 9)))
                        (i32.const 100))
                      (drop)
                      (br $done (i32.const 100))))
                    (i32.const 77)))
              (func (export "ref") (result i32)
                (block $h (result i32 exnref)
                  (try_table (catch_ref $t $h) (throw $t (i32.const 55)))
                  (unreachable))
                (drop))
              (func (export "rethrow") (result i32)
                (block $final (result i32)
                  (block $h (result i32 exnref)
                    (try_table (catch_ref $t $h) (throw $t (i32.const 55)))
                    (unreachable))
                  (try_table (param exnref) (result i32) (catch $t $final)
                    (throw_ref))
                  (drop) (drop) (i32.const 0)))
              (func (export "brkills") (result i32)
                (block $done (result i32)
                  (try_table (result i32) (catch $t $done)
                    (block $in
                      (try_table (catch_all $in) (br $in) (unreachable))
                      (unreachable))
                    (throw $t (i32.const 88)))
                  (drop) (i32.const 0))))"#,
            false,
            "int32_t basic(void); int32_t below(int32_t); int32_t crossfn(void);\n\
             int32_t normal(void); int32_t nomatch(void); int32_t ref(void);\n\
             int32_t rethrow(void); int32_t brkills(void);",
            "printf(\"basic %d\\n\", basic());\n\
             printf(\"below %d\\n\", below(1));\n\
             printf(\"crossfn %d\\n\", crossfn());\n\
             printf(\"normal %d\\n\", normal());\n\
             printf(\"nomatch %d\\n\", nomatch());\n\
             printf(\"ref %d\\n\", ref());\n\
             printf(\"rethrow %d\\n\", rethrow());\n\
             printf(\"brkills %d\\n\", brkills());",
        );
        assert_eq!(
            out,
            "basic 41\nbelow 41\ncrossfn 63\nnormal 42\nnomatch 77\nref 55\nrethrow 55\nbrkills 88\n"
        );
    }

    /// Handler-pop paths: br_if (taken and not), br_table to an
    /// exiting and a non-exiting target, loop back-edge, try in
    /// loop re-entry, return-in-try, prefix restore, locals.
    #[test]
    fn eh_exits_linked() {
        let out = run_linked(
            r#"(module (memory 1)
              (tag $t (param i32))
              (func $inner_ret (result i32)
                (block $done (result i32)
                  (block $x
                    (try_table (catch_all $x) (return (i32.const 5))))
                  (i32.const 6)))
              (func (export "retkills") (result i32)
                (block $o (result i32)
                  (try_table (catch $t $o)
                    (drop (call $inner_ret))
                    (throw $t (i32.const 66)))
                  (unreachable)))
              (func (export "prefix") (result i32)
                (block $wrap (result i32)
                  (i32.const 100)
                  (block $o (result i32)
                    (try_table (catch $t $o) (throw $t (i32.const 5)))
                    (unreachable))
                  (i32.add)))
              (func (export "brif_taken") (result i32)
                (block $done (result i32)
                  (try_table (result i32) (catch $t $done)
                    (block $in
                      (try_table (result i32) (catch_all $in)
                        (br_if $in (i32.const 1) (i32.const 1)))
                      (drop))
                    (throw $t (i32.const 88)))
                  (drop) (i32.const 0)))
              (func (export "brif_notaken") (result i32)
                (block $done (result i32)
                  (block $in (result i32)
                    (try_table (result i32) (catch $t $in)
                      (br_if $in (i32.const 0) (i32.const 0))
                      (throw $t (i32.const 71)))
                    (drop) (i32.const 1))))
              (func (export "brtable") (param i32) (result i32)
                (block $done (result i32)
                  (try_table (result i32) (catch $t $done)
                    (block $out
                      (try_table (catch_all $out)
                        (block $in (br_table $in $out (local.get 0)))
                        (br $done (i32.const 7))))
                    (throw $t (i32.const 88))
                  (drop) (i32.const 0))))
              (func (export "loopin") (result i32)
                (local $n i32)
                (block $done (result i32)
                  (block $x
                    (try_table (catch_all $x)
                      (loop $l
                        (local.set $n (i32.add (local.get $n) (i32.const 1)))
                        (br_if $l (i32.lt_s (local.get $n) (i32.const 3)))
                        (throw $t (i32.const 1))))
                    (unreachable))
                  (i32.const 44)))
              (func (export "tryinloop") (result i32)
                (local $n i32)
                (block $done (result i32)
                  (loop $l
                    (local.set $n (i32.add (local.get $n) (i32.const 1)))
                    (try_table (catch $t $done)
                      (i32.eq (local.get $n) (i32.const 2))
                      (if (then (throw $t (i32.const 31))))
                      (br $l))
                    (unreachable))
                  (unreachable)))
              (func (export "locals") (result i32)
                (local $x i32)
                (local.set $x (i32.const 10))
                (block $o (result i32)
                  (try_table (catch $t $o) (throw $t (i32.const 5)))
                  (unreachable))
                (i32.add (local.get $x)))
              (func (export "twice") (result i32)
                (block $final (result i32)
                  (block $h (result exnref)
                    (try_table (catch_all_ref $h) (throw $t (i32.const 19)))
                    (unreachable))
                  (try_table (param exnref) (result i32) (catch $t $final)
                    (throw_ref))
                  (drop) (i32.const 0))))"#,
            false,
            "int32_t retkills(void); int32_t prefix(void); int32_t brif_taken(void);\n\
             int32_t brif_notaken(void); int32_t brtable(int32_t); int32_t loopin(void);\n\
             int32_t tryinloop(void); int32_t locals(void); int32_t twice(void);",
            "printf(\"retkills %d\\n\", retkills());\n\
             printf(\"prefix %d\\n\", prefix());\n\
             printf(\"brif_taken %d\\n\", brif_taken());\n\
             printf(\"brif_notaken %d\\n\", brif_notaken());\n\
             printf(\"brtable0 %d\\n\", brtable(0));\n\
             printf(\"brtable1 %d\\n\", brtable(1));\n\
             printf(\"loopin %d\\n\", loopin());\n\
             printf(\"tryinloop %d\\n\", tryinloop());\n\
             printf(\"locals %d\\n\", locals());\n\
             printf(\"twice %d\\n\", twice());",
        );
        assert_eq!(
            out,
            "retkills 66\nprefix 105\nbrif_taken 88\nbrif_notaken 71\nbrtable0 7\nbrtable1 88\nloopin 44\ntryinloop 31\nlocals 15\ntwice 19\n"
        );
    }

    /// Uncaught throws and throw_ref of null trap (llvm.trap);
    /// null is not catchable (oracle: RuntimeError, not the
    /// catch_all result).
    #[test]
    fn eh_traps_linked() {
        let cases: &[(&str, &str)] = &[
            (
                r#"(module (memory 1) (tag $t (param i32))
                      (func (export "f") (result i32) (throw $t (i32.const 5))))"#,
                "printf(\"v %d\\n\", f());",
            ),
            (
                r#"(module (memory 1) (tag $t (param i32))
                      (func (export "f") (result i32)
                        (block $done (result i32)
                          (block $o
                            (try_table (catch_all $o)
                              (throw_ref (ref.null exn))))
                          (i32.const 66))))"#,
                "printf(\"v %d\\n\", f());",
            ),
        ];
        for (wat, body) in cases {
            let (out, status) = run_linked_inner(wat, false, "int32_t f(void);", body);
            assert!(!status.success(), "EH trap case must fail: {wat}");
            assert!(
                !out.contains("66"),
                "trap case printed 66: {out:?} for {wat}"
            );
        }
    }

    /// Tail calls (milestone 7): direct/indirect/ref forms
    /// return the callee's values; a tail call out of a
    /// try_table pops its handler (normal return passes
    /// through; a throwing callee is NOT caught by the
    /// departed frame — see tail_traps_linked).
    #[test]
    fn tail_call_linked() {
        let out = run_linked(
            r#"(module (memory 1)
              (type $sig (func (param i32) (result i32)))
              (func $down (param i32) (result i32)
                (if (result i32) (i32.eqz (local.get 0))
                  (then (i32.const 42))
                  (else (return_call $down
                          (i32.sub (local.get 0) (i32.const 1))))))
              (func $inc (type $sig)
                (i32.add (local.get 0) (i32.const 1)))
              (func $seven (result i32) (i32.const 7))
              (func $pair (result i32 i64) (i32.const 5) (i64.const 6))
              (table $t 1 funcref)
              (elem (i32.const 0) $inc)
              (tag $t (param i32))
              (func (export "tail") (result i32)
                (return_call $down (i32.const 1000)))
              (func (export "tailind") (param i32) (result i32)
                (return_call_indirect (type $sig) (local.get 0) (i32.const 0)))
              (func (export "viaref") (result i32)
                (call_ref $sig (i32.const 7) (ref.func $inc)))
              (func (export "tailref") (result i32)
                (return_call_ref $sig (i32.const 9) (ref.func $inc)))
              (func (export "ehret") (result i32)
                (block $done (result i32)
                  (block $x
                    (try_table (catch_all $x)
                      (return_call $seven)))
                  (i32.const 3)))
              (func (export "tailpair") (result i32 i64)
                (return_call $pair)))"#,
            false,
            "int32_t tail(void); int32_t tailind(int32_t);\n\
             int32_t viaref(void); int32_t tailref(void); int32_t ehret(void);\n\
             struct pair { int32_t a; int64_t b; }; struct pair tailpair(void);",
            "printf(\"tail %d\\n\", tail());\n\
             printf(\"tailind %d\\n\", tailind(41));\n\
             printf(\"viaref %d\\n\", viaref());\n\
             printf(\"tailref %d\\n\", tailref());\n\
             printf(\"ehret %d\\n\", ehret());\n\
             { struct pair p = tailpair(); printf(\"pair %d %lld\\n\", p.a, (long long)p.b); }",
        );
        assert_eq!(
            out,
            "tail 42\ntailind 42\nviaref 8\ntailref 10\nehret 7\npair 5 6\n"
        );
    }

    /// Tail-call traps: call_ref of null traps; a throwing
    /// tail callee escapes past the departed frame's handler
    /// (uncaught), while a plain call in the same shape is
    /// caught (control case via eh_basic_linked's crossfn).
    #[test]
    fn tail_traps_linked() {
        let cases: &[(&str, &str)] = &[
            (
                r#"(module (memory 1)
                      (type $sig (func (param i32) (result i32)))
                      (func (export "f") (result i32)
                        (call_ref $sig (i32.const 1) (ref.null func))))"#,
                "printf(\"v %d\\n\", f());",
            ),
            (
                r#"(module (memory 1)
                      (tag $t (param i32))
                      (func $thrower (result i32) (throw $t (i32.const 1)))
                      (func (export "f") (result i32)
                        (block $o (result i32)
                          (try_table (catch $t $o)
                            (return_call $thrower))
                          (unreachable))))"#,
                "printf(\"v %d\\n\", f());",
            ),
        ];
        for (wat, body) in cases {
            let (out, status) = run_linked_inner(wat, false, "int32_t f(void);", body);
            assert!(!status.success(), "tail trap case must die: {wat}");
            assert!(!out.contains("v "), "trap case printed: {out:?} for {wat}");
        }
    }

    /// EH survives the O2 pipeline (mem2reg promotes locals
    /// across setjmp/longjmp boundaries — the linked results
    /// must match the O0 oracle values exactly).
    #[test]
    fn eh_o2_linked() {
        let (out, status) = run_linked_inner_opt(
            r#"(module (memory 1)
              (tag $t (param i32))
              (func $thrower (param i32) (throw $t (local.get 0)))
              (func (export "basic") (result i32)
                (block $outer (result i32)
                  (try_table (result i32) (catch $t $outer)
                    (throw $t (i32.const 41)))
                  (drop) (i32.const 0)))
              (func (export "crossfn") (result i32)
                (block $o (result i32)
                  (try_table (catch $t $o) (call $thrower (i32.const 63)))
                  (unreachable)))
              (func (export "locals") (result i32)
                (local $x i32)
                (local.set $x (i32.const 10))
                (block $o (result i32)
                  (try_table (catch $t $o) (throw $t (i32.const 5)))
                  (unreachable))
                (i32.add (local.get $x)))
              (func (export "loopin") (result i32)
                (local $n i32)
                (block $done (result i32)
                  (block $x
                    (try_table (catch_all $x)
                      (loop $l
                        (local.set $n (i32.add (local.get $n) (i32.const 1)))
                        (br_if $l (i32.lt_s (local.get $n) (i32.const 3)))
                        (throw $t (i32.const 1))))
                    (unreachable))
                  (i32.const 44))))"#,
            false,
            "int32_t basic(void); int32_t crossfn(void); int32_t locals(void); int32_t loopin(void);",
            "printf(\"basic %d\\n\", basic());\n\
             printf(\"crossfn %d\\n\", crossfn());\n\
             printf(\"locals %d\\n\", locals());\n\
             printf(\"loopin %d\\n\", loopin());",
            2,
        );
        assert!(status.success(), "O2 EH gate failed: {status:?} {out}");
        assert_eq!(out, "basic 41\ncrossfn 63\nlocals 15\nloopin 44\n");
    }

    /// Elision audit at O2: partially-OOB scalar loads must
    /// still fault (full-width accesses), in-bounds edge
    /// loads must succeed. (SIMD keeps explicit checks —
    /// measured backend narrowing there.)
    #[test]
    fn elision_o2_linked() {
        let wat = r#"(module (memory 1)
          (func (export "inb32") (result i32) (i32.load (i32.const 65532)))
          (func (export "inb64") (result i64) (i64.load (i32.const 65528)))
          (func (export "oob32") (result i32) (i32.load (i32.const 65534)))
          (func (export "oob64") (result i64) (i64.load (i32.const 65533))))"#;
        let decls = "int32_t inb32(void); int64_t inb64(void); int32_t oob32(void); int64_t oob64(void);";
        let (out, status) = run_linked_inner_opt(
            wat,
            false,
            decls,
            "{ uint32_t v = 0xAABBCCDD; memcpy(mem + 65532, &v, 4);\n\
              uint64_t w = 0x1122334455667788ULL; memcpy(mem + 65528, &w, 8); }\n\
             printf(\"inb32 %d\\n\", (int)inb32());\n\
             printf(\"inb64 %lld\\n\", (long long)inb64());",
            2,
        );
        assert!(status.success(), "in-bounds O2 loads failed: {status:?} {out}");
        // The 8-byte store at 65528 overwrites 65532..65536, so
        // inb32 reads w's high word 0x11223344 = 287454020.
        assert_eq!(out, "inb32 287454020\ninb64 1234605616436508552\n");
        for body in ["printf(\"v %d\\n\", oob32());", "printf(\"v %lld\\n\", (long long)oob64());"] {
            let (out, status) = run_linked_inner_opt(wat, false, decls, body, 2);
            assert!(!status.success(), "OOB scalar load at O2 must fault: {body} -> {out}");
        }
    }

    /// IR shape: registration (node store + setjmp), throw
    /// (malloc + longjmp), and the dispatch blocks exist.
    #[test]
    fn eh_ir_shape() {
        let (ir, stats) = ir_and_stats(
            r#"(module (tag $t (param i32))
                  (func (export "f") (result i32)
                    (block $o (result i32)
                      (try_table (catch $t $o) (throw $t (i32.const 3)))
                      (unreachable))))"#,
        );
        assert_eq!(stats.translated, 1, "{stats:?}");
        assert_eq!(stats.stubbed, 0, "{stats:?}");
        assert!(ir.contains("@setjmp"), "{ir}");
        assert!(ir.contains("@longjmp"), "{ir}");
        assert!(
            ir.contains("@__libc_malloc") || ir.contains("declare ptr @malloc("),
            "{ir}"
        );
        assert!(ir.contains("eh.dispatch"), "{ir}");
        assert!(ir.contains("eh.land"), "{ir}");
    }
}
