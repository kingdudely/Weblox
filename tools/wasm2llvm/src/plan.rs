//! Structured module plan: the translator's LLVM-free front half.
//!
//! `parse_plan` walks the module structure once (types, imports,
//! globals with evaluated constant initializers, tables, tags,
//! exports, element/data segments, start) and captures everything
//! the skeleton emitter needs — without touching function bodies.
//! That is deliberate: plan parsing is the fast local iteration loop
//! (a full-module plan parse skips all 42M operators), while LLVM
//! emission is feature-gated and exercised on fixtures locally and
//! on the pinned module in CI.
//!
//! Milestone-1 scope limits (errors, not silent miscompiles):
//! - function types only (the pinned module has no GC types);
//! - at most one memory, imported or defined — both are served by
//!   the host-provided `weblox_memory_base` variable;
//! - no imported globals/tables/tags;
//! - constant expressions: numeric/v128 consts, `ref.null`,
//!   `ref.func`, `global.get` of an already-evaluated defined
//!   global, and extended-const `i32/i64` add/sub/mul.

use std::error::Error;

use wasmparser::{
    CompositeInnerType, ConstExpr, DataKind, ElementKind, ElementItems, ExternalKind, MemoryType,
    Operator, Parser, Payload, RefType, TableInit, TableType, TypeRef, ValType,
};

pub type Result<T> = std::result::Result<T, Box<dyn Error>>;

#[derive(Debug, Clone, PartialEq)]
pub enum ConstVal {
    I32(i32),
    I64(i64),
    F32(u32),
    F64(u64),
    V128([u8; 16]),
    NullRef,
    FuncRef(u32),
}

impl ConstVal {
    pub fn kind_name(&self) -> &'static str {
        match self {
            Self::I32(_) => "i32",
            Self::I64(_) => "i64",
            Self::F32(_) => "f32",
            Self::F64(_) => "f64",
            Self::V128(_) => "v128",
            Self::NullRef => "ref.null",
            Self::FuncRef(_) => "ref.func",
        }
    }

    /// Address/offset value (data/elem segment offsets).
    pub fn as_offset(&self) -> Result<u64> {
        match self {
            Self::I32(v) => Ok(*v as u32 as u64),
            Self::I64(v) => Ok(*v as u64),
            other => Err(format!("expected integer const offset, got {}", other.kind_name()).into()),
        }
    }

    fn as_i32(&self) -> Result<i32> {
        match self {
            Self::I32(v) => Ok(*v),
            other => Err(format!("expected i32 const, got {}", other.kind_name()).into()),
        }
    }

    fn as_i64(&self) -> Result<i64> {
        match self {
            Self::I64(v) => Ok(*v),
            other => Err(format!("expected i64 const, got {}", other.kind_name()).into()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sig {
    pub params: Vec<ValType>,
    pub results: Vec<ValType>,
}

#[derive(Debug, Clone)]
pub enum PlanImportKind {
    Func { func_index: u32, type_idx: u32 },
    Memory(MemoryType),
}

#[derive(Debug, Clone)]
pub struct PlanImport {
    pub module: String,
    pub name: String,
    pub kind: PlanImportKind,
}

impl PlanImport {
    pub fn host_symbol(&self) -> String {
        crate::parse::host_symbol_for(
            &self.module,
            &self.name,
            matches!(self.kind, PlanImportKind::Memory(_)),
        )
    }

    pub fn is_func(&self) -> bool {
        matches!(self.kind, PlanImportKind::Func { .. })
    }
}

#[derive(Debug, Clone)]
pub struct MemoryInfo {
    pub ty: MemoryType,
    pub imported: bool,
}

#[derive(Debug, Clone)]
pub struct GlobalInfo {
    pub ty: ValType,
    pub mutable: bool,
    pub init: ConstVal,
}

#[derive(Debug, Clone)]
pub struct TableInfo {
    pub elem_ty: RefType,
    pub initial: u64,
    pub maximum: Option<u64>,
    pub table64: bool,
    /// `None` = all-null (plain table); `Some` = `(table .. (elem ..))`
    /// style expression fill.
    pub init: Option<ConstVal>,
}

#[derive(Debug, Clone)]
pub enum ElemSegKind {
    Active { table: u32, offset: ConstVal },
    Passive,
    Declared,
}

#[derive(Debug, Clone)]
pub enum ElemItem {
    Func(u32),
    Const(ConstVal),
}

#[derive(Debug, Clone)]
pub struct ElemSeg {
    pub kind: ElemSegKind,
    pub items: Vec<ElemItem>,
}

#[derive(Debug, Clone)]
pub enum DataSegKind {
    Active { memory: u32, offset: ConstVal },
    Passive,
}

#[derive(Debug, Clone)]
pub struct DataSeg {
    pub kind: DataSegKind,
    pub bytes: Vec<u8>,
}

#[derive(Debug, Clone)]
pub struct PlanExport {
    pub name: String,
    pub kind: ExternalKind,
    pub index: u32,
}

#[derive(Debug, Clone, Default)]
pub struct Plan {
    pub types: Vec<Sig>,
    /// Type index per function (imports first).
    pub func_type_indices: Vec<u32>,
    pub imports: Vec<PlanImport>,
    pub defined_func_start: u32,
    pub memory: Option<MemoryInfo>,
    pub globals: Vec<GlobalInfo>,
    pub tables: Vec<TableInfo>,
    /// Func type index per defined tag.
    pub tags: Vec<u32>,
    pub exports: Vec<PlanExport>,
    pub start: Option<u32>,
    pub elems: Vec<ElemSeg>,
    pub data: Vec<DataSeg>,
}

impl Plan {
    pub fn sig_of_type(&self, type_idx: u32) -> Result<&Sig> {
        self.types
            .get(type_idx as usize)
            .ok_or_else(|| format!("func type index {type_idx} out of range").into())
    }

    pub fn sig_of_func(&self, func_index: u32) -> Result<&Sig> {
        let type_idx = *self
            .func_type_indices
            .get(func_index as usize)
            .ok_or_else(|| format!("func index {func_index} out of range"))?;
        self.sig_of_type(type_idx)
    }

    pub fn imported_funcs(&self) -> impl Iterator<Item = &PlanImport> {
        self.imports.iter().filter(|i| i.is_func())
    }

    pub fn defined_funcs(&self) -> u32 {
        (self.func_type_indices.len() as u32).saturating_sub(self.defined_func_start)
    }

    fn global_inits(&self) -> Vec<ConstVal> {
        self.globals.iter().map(|g| g.init.clone()).collect()
    }
}

/// Evaluate a constant expression against the defined-global initial
/// values evaluated so far (global index space has no imports in
/// milestone 1, so indices line up directly).
pub fn eval_const(expr: &ConstExpr, globals_so_far: &[ConstVal]) -> Result<ConstVal> {
    let mut stack: Vec<ConstVal> = Vec::new();
    let mut ops = expr.get_operators_reader();
    while !ops.eof() {
        match ops.read()? {
            Operator::I32Const { value } => stack.push(ConstVal::I32(value)),
            Operator::I64Const { value } => stack.push(ConstVal::I64(value)),
            Operator::F32Const { value } => stack.push(ConstVal::F32(value.bits())),
            Operator::F64Const { value } => stack.push(ConstVal::F64(value.bits())),
            Operator::V128Const { value } => stack.push(ConstVal::V128(*value.bytes())),
            Operator::GlobalGet { global_index } => {
                let v = globals_so_far.get(global_index as usize).ok_or_else(|| {
                    format!(
                        "global.get {global_index} in const expr does not name an \
                         already-evaluated defined global (imported globals are \
                         unsupported in milestone 1)"
                    )
                })?;
                stack.push(v.clone());
            }
            Operator::RefNull { .. } => stack.push(ConstVal::NullRef),
            Operator::RefFunc { function_index } => {
                stack.push(ConstVal::FuncRef(function_index))
            }
            Operator::I32Add => {
                let b = stack.pop().ok_or("const stack underflow")?.as_i32()?;
                let a = stack.pop().ok_or("const stack underflow")?.as_i32()?;
                stack.push(ConstVal::I32(a.wrapping_add(b)));
            }
            Operator::I32Sub => {
                let b = stack.pop().ok_or("const stack underflow")?.as_i32()?;
                let a = stack.pop().ok_or("const stack underflow")?.as_i32()?;
                stack.push(ConstVal::I32(a.wrapping_sub(b)));
            }
            Operator::I32Mul => {
                let b = stack.pop().ok_or("const stack underflow")?.as_i32()?;
                let a = stack.pop().ok_or("const stack underflow")?.as_i32()?;
                stack.push(ConstVal::I32(a.wrapping_mul(b)));
            }
            Operator::I64Add => {
                let b = stack.pop().ok_or("const stack underflow")?.as_i64()?;
                let a = stack.pop().ok_or("const stack underflow")?.as_i64()?;
                stack.push(ConstVal::I64(a.wrapping_add(b)));
            }
            Operator::I64Sub => {
                let b = stack.pop().ok_or("const stack underflow")?.as_i64()?;
                let a = stack.pop().ok_or("const stack underflow")?.as_i64()?;
                stack.push(ConstVal::I64(a.wrapping_sub(b)));
            }
            Operator::I64Mul => {
                let b = stack.pop().ok_or("const stack underflow")?.as_i64()?;
                let a = stack.pop().ok_or("const stack underflow")?.as_i64()?;
                stack.push(ConstVal::I64(a.wrapping_mul(b)));
            }
            Operator::End => {}
            other => {
                return Err(format!(
                    "unsupported const-expr operator {other:?} (milestone 1)"
                )
                .into())
            }
        }
    }
    if stack.len() != 1 {
        return Err(format!("const expr left {} values, expected 1", stack.len()).into());
    }
    Ok(stack.pop().expect("len checked"))
}

/// Parse the module structure into a `Plan`. Function bodies are
/// skipped entirely (only counted), so this stays fast on the
/// 104 MB pinned module.
pub fn parse_plan(bytes: &[u8]) -> Result<Plan> {
    let mut plan = Plan::default();
    let mut code_bodies = 0usize;
    let mut next_func_index = 0u32;

    for payload in Parser::new(0).parse_all(bytes) {
        match payload? {
            Payload::Version { .. } | Payload::End(_) => {}
            Payload::TypeSection(reader) => {
                for rec in reader {
                    for ty in rec?.into_types() {
                        match ty.composite_type.inner {
                            CompositeInnerType::Func(f) => plan.types.push(Sig {
                                params: f.params().to_vec(),
                                results: f.results().to_vec(),
                            }),
                            other => {
                                return Err(format!(
                                    "non-function type in type section ({other:?}) \
                                     unsupported in milestone 1"
                                )
                                .into())
                            }
                        }
                    }
                }
            }
            Payload::ImportSection(reader) => {
                for imp in reader.into_imports() {
                    let imp = imp?;
                    let (module, name) = (imp.module.to_string(), imp.name.to_string());
                    let kind = match imp.ty {
                        TypeRef::Func(i) | TypeRef::FuncExact(i) => {
                            plan.func_type_indices.push(i);
                            let func_index = next_func_index;
                            next_func_index += 1;
                            PlanImportKind::Func {
                                func_index,
                                type_idx: i,
                            }
                        }
                        TypeRef::Memory(m) => {
                            if plan.memory.is_some() {
                                return Err("multi-memory modules unsupported (milestone 1)".into());
                            }
                            plan.memory = Some(MemoryInfo {
                                ty: m,
                                imported: true,
                            });
                            PlanImportKind::Memory(m)
                        }
                        TypeRef::Global(_) => {
                            return Err(format!(
                                "imported global {module}.{name} unsupported (milestone 1)"
                            )
                            .into())
                        }
                        TypeRef::Table(_) => {
                            return Err(format!(
                                "imported table {module}.{name} unsupported (milestone 1)"
                            )
                            .into())
                        }
                        TypeRef::Tag(_) => {
                            return Err(format!(
                                "imported tag {module}.{name} unsupported (milestone 1)"
                            )
                            .into())
                        }
                    };
                    plan.imports.push(PlanImport { module, name, kind });
                }
                plan.defined_func_start = next_func_index;
            }
            Payload::FunctionSection(reader) => {
                for idx in reader {
                    plan.func_type_indices.push(idx?);
                    next_func_index += 1;
                }
            }
            Payload::TableSection(reader) => {
                for table in reader {
                    let table = table?;
                    let TableType {
                        element_type,
                        table64,
                        initial,
                        maximum,
                        ..
                    } = table.ty;
                    let init = match table.init {
                        TableInit::RefNull => None,
                        TableInit::Expr(expr) => Some(eval_const(&expr, &[])?),
                    };
                    plan.tables.push(TableInfo {
                        elem_ty: element_type,
                        initial,
                        maximum,
                        table64,
                        init,
                    });
                }
            }
            Payload::MemorySection(reader) => {
                for mem in reader {
                    let mem = mem?;
                    if plan.memory.is_some() {
                        return Err("multi-memory modules unsupported (milestone 1)".into());
                    }
                    plan.memory = Some(MemoryInfo {
                        ty: mem,
                        imported: false,
                    });
                }
            }
            Payload::TagSection(reader) => {
                for tag in reader {
                    plan.tags.push(tag?.func_type_idx);
                }
            }
            Payload::GlobalSection(reader) => {
                for global in reader {
                    let global = global?;
                    let init = eval_const(&global.init_expr, &plan.global_inits())?;
                    plan.globals.push(GlobalInfo {
                        ty: global.ty.content_type,
                        mutable: global.ty.mutable,
                        init,
                    });
                }
            }
            Payload::ExportSection(reader) => {
                for export in reader {
                    let export = export?;
                    plan.exports.push(PlanExport {
                        name: export.name.to_string(),
                        kind: export.kind,
                        index: export.index,
                    });
                }
            }
            Payload::StartSection { func, .. } => plan.start = Some(func),
            Payload::ElementSection(reader) => {
                for seg in reader {
                    let seg = seg?;
                    let kind = match seg.kind {
                        ElementKind::Active {
                            table_index,
                            offset_expr,
                        } => ElemSegKind::Active {
                            table: table_index.unwrap_or(0),
                            offset: eval_const(&offset_expr, &plan.global_inits())?,
                        },
                        ElementKind::Passive => ElemSegKind::Passive,
                        ElementKind::Declared => ElemSegKind::Declared,
                    };
                    let items = match seg.items {
                        ElementItems::Functions(reader) => {
                            let mut v = Vec::new();
                            for f in reader {
                                v.push(ElemItem::Func(f?));
                            }
                            v
                        }
                        ElementItems::Expressions(_ty, reader) => {
                            let mut v = Vec::new();
                            for expr in reader {
                                v.push(ElemItem::Const(eval_const(
                                    &expr?,
                                    &plan.global_inits(),
                                )?));
                            }
                            v
                        }
                    };
                    plan.elems.push(ElemSeg { kind, items });
                }
            }
            Payload::DataCountSection { .. } => {}
            Payload::DataSection(reader) => {
                for seg in reader {
                    let seg = seg?;
                    let kind = match seg.kind {
                        DataKind::Active {
                            memory_index,
                            offset_expr,
                        } => DataSegKind::Active {
                            memory: memory_index,
                            offset: eval_const(&offset_expr, &plan.global_inits())?,
                        },
                        DataKind::Passive => DataSegKind::Passive,
                    };
                    plan.data.push(DataSeg {
                        kind,
                        bytes: seg.data.to_vec(),
                    });
                }
            }
            Payload::CodeSectionStart { .. } => {}
            Payload::CodeSectionEntry(_) => {
                code_bodies += 1;
            }
            Payload::CustomSection(_) => {}
            other => {
                return Err(format!("unsupported wasm payload {other:?}").into());
            }
        }
    }

    if code_bodies != plan.defined_funcs() as usize {
        return Err(format!(
            "code bodies ({code_bodies}) != defined functions ({})",
            plan.defined_funcs()
        )
        .into());
    }
    Ok(plan)
}

/// One-fact-per-line plan summary for the `plan` CLI command and for
/// diffing across client updates.
pub fn render_plan_summary(plan: &Plan) -> String {
    let mut out = String::new();
    let func_imports = plan.imported_funcs().count();
    out.push_str(&format!("types {}\n", plan.types.len()));
    out.push_str(&format!("funcs_total {}\n", plan.func_type_indices.len()));
    out.push_str(&format!("imports_func {func_imports}\n"));
    out.push_str(&format!("defined_funcs {}\n", plan.defined_funcs()));
    match &plan.memory {
        Some(m) => out.push_str(&format!(
            "memory imported={} memory64={} shared={} initial_pages={} maximum_pages={:?}\n",
            m.imported, m.ty.memory64, m.ty.shared, m.ty.initial, m.ty.maximum
        )),
        None => out.push_str("memory none\n"),
    }
    out.push_str(&format!("tables {}\n", plan.tables.len()));
    for (i, t) in plan.tables.iter().enumerate() {
        out.push_str(&format!(
            "  table {i} elem={} initial={} maximum={:?} table64={} init={}\n",
            t.elem_ty,
            t.initial,
            t.maximum,
            t.table64,
            t.init.as_ref().map(|v| v.kind_name()).unwrap_or("ref.null"),
        ));
    }
    out.push_str(&format!("globals {}\n", plan.globals.len()));
    for (i, g) in plan.globals.iter().enumerate() {
        out.push_str(&format!(
            "  global {i} ty={} mutable={} init={}\n",
            g.ty,
            g.mutable,
            g.init.kind_name()
        ));
    }
    out.push_str(&format!("tags {}\n", plan.tags.len()));
    for (i, t) in plan.tags.iter().enumerate() {
        out.push_str(&format!("  tag {i} type={t}\n"));
    }
    out.push_str(&format!("exports {}\n", plan.exports.len()));
    out.push_str(&format!("start {:?}\n", plan.start));
    let mut elem_active = 0;
    let mut elem_passive = 0;
    let mut elem_declared = 0;
    let mut elem_items = 0usize;
    for e in &plan.elems {
        match e.kind {
            ElemSegKind::Active { .. } => elem_active += 1,
            ElemSegKind::Passive => elem_passive += 1,
            ElemSegKind::Declared => elem_declared += 1,
        }
        elem_items += e.items.len();
    }
    out.push_str(&format!(
        "elems active={elem_active} passive={elem_passive} declared={elem_declared} items={elem_items}\n"
    ));
    let mut data_active = 0;
    let mut data_passive = 0;
    let mut active_bytes = 0usize;
    let mut passive_bytes = 0usize;
    for d in &plan.data {
        match d.kind {
            DataSegKind::Active { .. } => {
                data_active += 1;
                active_bytes += d.bytes.len();
            }
            DataSegKind::Passive => {
                data_passive += 1;
                passive_bytes += d.bytes.len();
            }
        }
    }
    out.push_str(&format!(
        "data active={data_active} ({active_bytes} B) passive={data_passive} ({passive_bytes} B)\n"
    ));
    out
}

fn c_type(ty: &ValType) -> &'static str {
    match ty {
        ValType::I32 => "int32_t",
        ValType::I64 => "int64_t",
        ValType::F32 => "float",
        ValType::F64 => "double",
        ValType::V128 => "weblox_v128_t",
        ValType::Ref(_) => "void *",
    }
}

fn c_zero(ty: &ValType) -> &'static str {
    match ty {
        ValType::I32 | ValType::I64 => "0",
        ValType::F32 => "0.0f",
        ValType::F64 => "0.0",
        ValType::V128 => "(weblox_v128_t){0, 0}",
        ValType::Ref(_) => "NULL",
    }
}

/// C stub host defining every imported function symbol (returning
/// zero) plus the `weblox_memory_base` variable. Used by the CI
/// link gate: the skeleton object must link against this file with
/// no unresolved symbols beyond libc. Multi-result imports get a
/// generated struct return typedef, matching the emitter's ABI.
pub fn render_stub_host(plan: &Plan) -> Result<String> {
    let mut out = String::new();
    out.push_str("/* Generated by wasm2llvm stub-host: zero-returning host stubs\n");
    out.push_str("   for every wasm import, for the link gate. Not a real host. */\n");
    out.push_str("#include <stddef.h>\n#include <stdint.h>\n\n");
    // The variables themselves are defined by the engine object;
    // the stub host only declares them (a real host assigns its
    // mapping and length before weblox_init).
    if let Some(memory) = &plan.memory {
        out.push_str("extern void *weblox_memory_base;\nextern uint64_t weblox_memory_len;\n");
        // Grow always fails in the stub host (prev pages = -1);
        // the declaration is here so link gates resolve it.
        let addr_ty = if memory.ty.memory64 {
            "int64_t"
        } else {
            "int32_t"
        };
        out.push_str(&format!(
            "{addr_ty} weblox_memory_grow({addr_ty} delta) {{ (void)delta; return -1; }}\n"
        ));
        // Milestone-6 host atomics, link-gate stubs: notify wakes
        // nobody (0) and wait always reports a timeout (2). The
        // real host owns the parking semantics (see emit.rs).
        out.push_str("int32_t weblox_mem_atomic_notify(uint64_t addr, int32_t count) { (void)addr; (void)count; return 0; }\n");
        out.push_str("int32_t weblox_mem_atomic_wait32(uint64_t addr, int32_t expected, int64_t timeout) { (void)addr; (void)expected; (void)timeout; return 2; }\n");
        out.push_str("int32_t weblox_mem_atomic_wait64(uint64_t addr, int64_t expected, int64_t timeout) { (void)addr; (void)expected; (void)timeout; return 2; }\n");
    }
    out.push('\n');

    let mut uses_v128 = false;
    for imp in plan.imported_funcs() {
        let PlanImportKind::Func { type_idx, func_index } = imp.kind else {
            continue;
        };
        let sig = plan.sig_of_type(type_idx)?;
        if sig.params.iter().chain(sig.results.iter()).any(|t| *t == ValType::V128) {
            uses_v128 = true;
        }
        if sig.results.len() > 1 {
            out.push_str(&format!(
                "typedef struct {{ {} }} weblox_ret_{func_index}_t;\n",
                sig.results
                    .iter()
                    .enumerate()
                    .map(|(i, t)| format!("{} f{i};", c_type(t)))
                    .collect::<Vec<_>>()
                    .join(" ")
            ));
        }
    }
    if uses_v128 {
        out.push_str("typedef struct { uint64_t lo; uint64_t hi; } weblox_v128_t;\n");
    }
    if plan.imported_funcs().any(|i| {
        matches!(i.kind, PlanImportKind::Func { type_idx, .. }
            if plan.sig_of_type(type_idx).map(|s| s.results.len() > 1).unwrap_or(false))
    }) {
        out.push('\n');
    }

    for imp in plan.imported_funcs() {
        let PlanImportKind::Func { type_idx, func_index } = imp.kind else {
            continue;
        };
        let sig = plan.sig_of_type(type_idx)?;
        let params = sig
            .params
            .iter()
            .enumerate()
            .map(|(i, t)| format!("{} a{i}", c_type(t)))
            .collect::<Vec<_>>()
            .join(", ");
        let params = if params.is_empty() { "void".to_string() } else { params };
        let (ret_ty, ret_expr) = match sig.results.len() {
            0 => ("void".to_string(), String::new()),
            1 => (
                c_type(&sig.results[0]).to_string(),
                format!("return {};", c_zero(&sig.results[0])),
            ),
            _ => (
                format!("weblox_ret_{func_index}_t"),
                format!(
                    "return (weblox_ret_{func_index}_t){{{}}};",
                    sig.results.iter().map(c_zero).collect::<Vec<_>>().join(", ")
                ),
            ),
        };
        out.push_str(&format!(
            "{} {}({}) {{ {} }}\n",
            ret_ty,
            imp.host_symbol(),
            params,
            ret_expr
        ));
    }
    // Link-gate executable entry point (this file is a gate stub,
    // never linked into the real host).
    out.push_str("\nint main(void) { return 0; }\n");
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
          (global $h i64 (i64.add (i64.const 40) (i64.const 2)))
          (data (i32.const 0) "hi")
          (data $passive "bye"))
    "#;

    fn tiny_plan() -> Plan {
        let bytes = wat::parse_str(TINY).expect("tiny assembles");
        parse_plan(&bytes).expect("plan")
    }

    #[test]
    fn plan_captures_structure_and_consts() {
        let p = tiny_plan();
        assert_eq!(p.imported_funcs().count(), 2);
        assert_eq!(p.defined_funcs(), 1);
        assert_eq!(p.defined_func_start, 2);
        assert!(p.memory.is_some());
        assert!(!p.memory.as_ref().unwrap().imported);
        assert_eq!(p.globals.len(), 2);
        assert_eq!(p.globals[0].init, ConstVal::I32(3));
        assert_eq!(p.globals[1].init, ConstVal::I64(42)); // extended-const add
        assert_eq!(p.data.len(), 2);
        assert!(matches!(p.data[0].kind, DataSegKind::Active { .. }));
        assert!(matches!(p.data[1].kind, DataSegKind::Passive));
        assert_eq!(p.data[0].bytes, b"hi");
        let sig = p.sig_of_func(2).expect("sig");
        assert_eq!(sig.params, vec![ValType::I32, ValType::I32]);
        assert_eq!(sig.results, vec![ValType::I32]);
    }

    #[test]
    fn plan_rejects_imported_global() {
        let bytes = wat::parse_str(
            r#"(module (import "env" "g" (global i32)) (func))"#,
        )
        .expect("assembles");
        let err = parse_plan(&bytes).expect_err("must reject");
        assert!(err.to_string().contains("imported global"), "{err}");
    }

    #[test]
    fn stub_host_covers_import_symbols() {
        let p = tiny_plan();
        let c = render_stub_host(&p).expect("stub host");
        assert!(c.contains("extern void *weblox_memory_base;"), "{c}");
        assert!(c.contains("extern uint64_t weblox_memory_len;"), "{c}");
        assert!(
            c.contains("int32_t weblox_memory_grow(int32_t delta) { (void)delta; return -1; }"),
            "{c}"
        );
        assert!(c.contains("int32_t weblox_mem_atomic_notify(uint64_t addr, int32_t count)"), "{c}");
        assert!(c.contains("int32_t weblox_mem_atomic_wait32(uint64_t addr, int32_t expected, int64_t timeout)"), "{c}");
        assert!(c.contains("int32_t weblox_mem_atomic_wait64(uint64_t addr, int64_t expected, int64_t timeout)"), "{c}");
        assert!(c.contains("void w2c_env_log(int32_t a0)"), "{c}");
        assert!(
            c.contains("int32_t wasi_snapshot_preview1_fd_write(int32_t a0, int32_t a1, int32_t a2, int32_t a3)"),
            "{c}"
        );
    }

    #[test]
    fn stub_host_struct_return_for_multi_result() {
        let bytes = wat::parse_str(
            r#"(module (import "env" "pair" (func (result i32 i64))) (memory 1))"#,
        )
        .expect("assembles");
        let p = parse_plan(&bytes).expect("plan");
        let c = render_stub_host(&p).expect("stub host");
        assert!(c.contains("typedef struct { int32_t f0; int64_t f1; } weblox_ret_0_t;"), "{c}");
        assert!(c.contains("weblox_ret_0_t w2c_env_pair(void)"), "{c}");
    }
}
