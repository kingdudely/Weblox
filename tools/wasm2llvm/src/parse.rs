use std::collections::BTreeMap;
use std::error::Error;

use wasmparser::{
    CompositeInnerType, DataKind, ExternalKind, FuncType, MemoryType, Operator, Parser, Payload,
    TypeRef, ValType,
};

pub type Result<T> = std::result::Result<T, Box<dyn Error>>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FuncSig {
    pub params: Vec<String>,
    pub results: Vec<String>,
}

impl FuncSig {
    fn from_func_type(ty: &FuncType) -> Self {
        Self {
            params: ty.params().iter().map(ValType::to_string).collect(),
            results: ty.results().iter().map(ValType::to_string).collect(),
        }
    }

    pub fn display(&self) -> String {
        let mut out = String::from("(func");
        if !self.params.is_empty() {
            out.push_str(&format!(" (param {})", self.params.join(" ")));
        }
        if !self.results.is_empty() {
            out.push_str(&format!(" (result {})", self.results.join(" ")));
        }
        out.push(')');
        out
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImportKind {
    Func(u32),
    Memory(MemoryType),
    Table,
    Global,
    Tag(u32),
}

impl ImportKind {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Func(_) => "func",
            Self::Memory(_) => "memory",
            Self::Table => "table",
            Self::Global => "global",
            Self::Tag(_) => "tag",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportInfo {
    pub module: String,
    pub name: String,
    pub kind: ImportKind,
}

impl ImportInfo {
    /// Host symbol this import will be defined under in the final link.
    ///
    /// `env.*` keeps the existing `w2c_env_*` names the current C/Rust
    /// hosts already define; other modules (wasi) are `module_name`.
    /// The one imported memory is named `weblox_memory_base`: a
    /// variable defined by the engine object that the host assigns
    /// its mapping to (see docs/WASM2LLVM.md).
    pub fn host_symbol(&self) -> String {
        host_symbol_for(
            &self.module,
            &self.name,
            matches!(self.kind, ImportKind::Memory(_)),
        )
    }
}

/// Link-time symbol for an import (shared by the manifest, the plan
/// emitter, and the stub-host generator so all three agree).
pub fn host_symbol_for(module: &str, name: &str, is_memory: bool) -> String {
    if is_memory {
        "weblox_memory_base".to_string()
    } else if module == "env" {
        format!("w2c_env_{}", sanitize(name))
    } else {
        format!("{}_{}", sanitize(module), sanitize(name))
    }
}

pub fn sanitize(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

#[derive(Debug, Clone, Default)]
pub struct ModuleInfo {
    /// Every type-section entry in order; `None` for non-function types.
    pub types: Vec<Option<FuncSig>>,
    pub imports: Vec<ImportInfo>,
    /// Type index for every function in index space (imports first).
    pub func_type_indices: Vec<u32>,
    pub defined_funcs: usize,
    pub tables: usize,
    pub memories: Vec<MemoryType>,
    /// (content type, mutable) per defined global.
    pub globals: Vec<(String, bool)>,
    /// Func type index per tag.
    pub tags: Vec<u32>,
    /// (name, kind, index) per export.
    pub exports: Vec<(String, ExternalKind, u32)>,
    pub start: Option<u32>,
    pub elem_segments: usize,
    pub data_segments: usize,
    pub data_count: Option<u32>,
}

impl ModuleInfo {
    pub fn sig_of_func(&self, func_index: u32) -> Option<&FuncSig> {
        let type_idx = *self.func_type_indices.get(func_index as usize)?;
        self.types.get(type_idx as usize)?.as_ref()
    }

    pub fn imported_funcs(&self) -> impl Iterator<Item = &ImportInfo> {
        self.imports
            .iter()
            .filter(|i| matches!(i.kind, ImportKind::Func(_)))
    }
}

#[derive(Debug, Clone, Default)]
pub struct Census {
    pub module: ModuleInfo,
    /// Operator variant name -> occurrences, across all defined bodies.
    pub operators: BTreeMap<String, u64>,
    pub total_operators: u64,
    /// Total declared locals (expanded counts) across all bodies.
    pub total_locals: u64,
    pub code_bodies: usize,
    /// Active/passive split of the data segments (header walk only).
    pub data_active: usize,
    pub data_passive: usize,
    /// Custom section name -> occurrences.
    pub custom_sections: BTreeMap<String, u64>,
}

fn parse(bytes: &[u8], count_ops: bool) -> Result<Census> {
    let mut census = Census::default();
    let module = &mut census.module;

    for payload in Parser::new(0).parse_all(bytes) {
        match payload? {
            Payload::Version { .. } | Payload::End(_) => {}
            Payload::TypeSection(reader) => {
                for rec in reader {
                    for ty in rec?.into_types() {
                        module.types.push(match ty.composite_type.inner {
                            CompositeInnerType::Func(f) => Some(FuncSig::from_func_type(&f)),
                            _ => None,
                        });
                    }
                }
            }
            Payload::ImportSection(reader) => {
                // `into_imports` flattens compact-import groups (0.264+).
                for imp in reader.into_imports() {
                    let imp = imp?;
                    let kind = match imp.ty {
                        TypeRef::Func(i) | TypeRef::FuncExact(i) => {
                            module.func_type_indices.push(i);
                            ImportKind::Func(i)
                        }
                        TypeRef::Memory(m) => ImportKind::Memory(m),
                        TypeRef::Table(_) => ImportKind::Table,
                        TypeRef::Global(_) => ImportKind::Global,
                        TypeRef::Tag(t) => ImportKind::Tag(t.func_type_idx),
                    };
                    module.imports.push(ImportInfo {
                        module: imp.module.to_string(),
                        name: imp.name.to_string(),
                        kind,
                    });
                }
            }
            Payload::FunctionSection(reader) => {
                for idx in reader {
                    module.func_type_indices.push(idx?);
                    module.defined_funcs += 1;
                }
            }
            Payload::TableSection(reader) => {
                module.tables = reader.count() as usize;
            }
            Payload::MemorySection(reader) => {
                for mem in reader {
                    module.memories.push(mem?);
                }
            }
            Payload::TagSection(reader) => {
                for tag in reader {
                    module.tags.push(tag?.func_type_idx);
                }
            }
            Payload::GlobalSection(reader) => {
                for global in reader {
                    let global = global?;
                    module
                        .globals
                        .push((global.ty.content_type.to_string(), global.ty.mutable));
                }
            }
            Payload::ExportSection(reader) => {
                for export in reader {
                    let export = export?;
                    module
                        .exports
                        .push((export.name.to_string(), export.kind, export.index));
                }
            }
            Payload::StartSection { func, .. } => module.start = Some(func),
            Payload::ElementSection(reader) => {
                module.elem_segments = reader.count() as usize;
            }
            Payload::DataCountSection { count, .. } => module.data_count = Some(count),
            Payload::DataSection(reader) => {
                for seg in reader {
                    let seg = seg?;
                    match seg.kind {
                        DataKind::Active { .. } => census.data_active += 1,
                        DataKind::Passive => census.data_passive += 1,
                    }
                    module.data_segments += 1;
                }
            }
            Payload::CodeSectionStart { .. } => {}
            Payload::CodeSectionEntry(body) => {
                census.code_bodies += 1;
                let locals = body.get_locals_reader()?;
                for local in locals {
                    let (count, _ty) = local?;
                    census.total_locals += count as u64;
                }
                if count_ops {
                    let mut ops = body.get_operators_reader()?;
                    while !ops.eof() {
                        let op = ops.read()?;
                        *census.operators.entry(operator_name(&op)).or_default() += 1;
                        census.total_operators += 1;
                    }
                }
            }
            Payload::CustomSection(reader) => {
                *census
                    .custom_sections
                    .entry(reader.name().to_string())
                    .or_default() += 1;
            }
            _other => {
                return Err("unsupported wasm payload".into());
            }
        }
    }
    Ok(census)
}

/// Debug-name of an operator variant (`Block { .. }` -> `Block`).
/// Census-only shortcut; the translator proper will use wasmparser's
/// `VisitOperator` instead of formatting 20M operators.
fn operator_name(op: &Operator) -> String {
    let dbg = format!("{op:?}");
    dbg.chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect()
}

/// Full census including the operator histogram. Streaming: operator
/// bodies are visited one at a time, so memory stays flat on the
/// 104 MB pinned module (measured; see docs/FINDINGS.md).
pub fn census(bytes: &[u8]) -> Result<Census> {
    parse(bytes, true)
}

/// Module structure only (no operator walk) — the signature manifest.
pub fn manifest(bytes: &[u8]) -> Result<ModuleInfo> {
    Ok(parse(bytes, false)?.module)
}

/// Human-readable census report (one fact per line, stable format for
/// diffing across client updates).
pub fn render_census(census: &Census) -> String {
    let m = &census.module;
    let mut out = String::new();
    let non_func_types = m.types.iter().filter(|t| t.is_none()).count();
    out.push_str(&format!("types_total {}\n", m.types.len()));
    out.push_str(&format!("types_func {}\n", m.types.len() - non_func_types));
    out.push_str(&format!("types_non_func {}\n", non_func_types));
    out.push_str(&format!("imports_total {}\n", m.imports.len()));
    let mut by_kind: BTreeMap<&str, usize> = BTreeMap::new();
    for imp in &m.imports {
        *by_kind.entry(imp.kind.name()).or_default() += 1;
    }
    for (kind, n) in &by_kind {
        out.push_str(&format!("imports_{kind} {n}\n"));
    }
    for mem in &m.memories {
        out.push_str(&format!(
            "memory_defined memory64={} shared={} initial_pages={} maximum_pages={:?}\n",
            mem.memory64,
            mem.shared,
            mem.initial,
            mem.maximum
        ));
    }
    out.push_str(&format!("defined_funcs {}\n", m.defined_funcs));
    out.push_str(&format!("code_bodies {}\n", census.code_bodies));
    out.push_str(&format!("tables {}\n", m.tables));
    out.push_str(&format!("globals_defined {}\n", m.globals.len()));
    out.push_str(&format!("tags {}\n", m.tags.len()));
    out.push_str(&format!("exports {}\n", m.exports.len()));
    out.push_str(&format!("elem_segments {}\n", m.elem_segments));
    out.push_str(&format!("data_segments {}\n", m.data_segments));
    out.push_str(&format!("data_active {}\n", census.data_active));
    out.push_str(&format!("data_passive {}\n", census.data_passive));
    if let Some(n) = m.data_count {
        out.push_str(&format!("data_count {n}\n"));
    }
    out.push_str(&format!("start {:?}\n", m.start));
    out.push_str(&format!("total_locals {}\n", census.total_locals));
    out.push_str(&format!("total_operators {}\n", census.total_operators));
    out.push_str(&format!("distinct_operators {}\n", census.operators.len()));
    out.push_str("operators:\n");
    for (name, n) in &census.operators {
        out.push_str(&format!("  {name} {n}\n"));
    }
    if !census.custom_sections.is_empty() {
        out.push_str("custom_sections:\n");
        for (name, n) in &census.custom_sections {
            out.push_str(&format!("  {name} {n}\n"));
        }
    }
    out
}

/// Human-readable signature manifest: one line per import/export in
/// the form the eventual host binding generator will consume.
pub fn render_manifest(module: &ModuleInfo) -> String {
    let mut out = String::new();
    let mut func_index = 0u32;
    for imp in &module.imports {
        match &imp.kind {
            ImportKind::Func(type_idx) => {
                let sig = module
                    .types
                    .get(*type_idx as usize)
                    .and_then(|t| t.as_ref())
                    .map(|s| s.display())
                    .unwrap_or_else(|| "?".into());
                out.push_str(&format!(
                    "import func {}.{} symbol={} index={} {}\n",
                    imp.module,
                    imp.name,
                    imp.host_symbol(),
                    func_index,
                    sig
                ));
                func_index += 1;
            }
            ImportKind::Memory(mem) => {
                out.push_str(&format!(
                    "import memory {}.{} symbol={} memory64={} shared={} initial_pages={} maximum_pages={:?}\n",
                    imp.module,
                    imp.name,
                    imp.host_symbol(),
                    mem.memory64,
                    mem.shared,
                    mem.initial,
                    mem.maximum
                ));
            }
            other => {
                out.push_str(&format!(
                    "import {} {}.{} symbol={}\n",
                    other.name(),
                    imp.module,
                    imp.name,
                    imp.host_symbol()
                ));
            }
        }
    }
    for (name, kind, index) in &module.exports {
        let kind_name = match kind {
            ExternalKind::Func => "func",
            ExternalKind::Table => "table",
            ExternalKind::Memory => "memory",
            ExternalKind::Global => "global",
            ExternalKind::Tag => "tag",
            ExternalKind::FuncExact => "func",
        };
        let sig = if *kind == ExternalKind::Func {
            module
                .sig_of_func(*index)
                .map(|s| format!(" {}", s.display()))
                .unwrap_or_default()
        } else {
            String::new()
        };
        out.push_str(&format!("export {kind_name} {name} index={index}{sig}\n"));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const TINY: &str = r#"
        (module
          (import "env" "log" (func (param i32)))
          (memory (export "memory") 1 2)
          (func (export "add") (param i32 i32) (result i32)
            (i32.add (local.get 0) (local.get 1)))
          (global $g (mut i32) (i32.const 3))
          (data (i32.const 0) "hi"))
    "#;

    fn tiny() -> Vec<u8> {
        wat::parse_str(TINY).expect("tiny module assembles")
    }

    #[test]
    fn census_counts_tiny_module() {
        let c = census(&tiny()).expect("census");
        assert_eq!(c.module.imports.len(), 1);
        assert_eq!(c.module.defined_funcs, 1);
        assert_eq!(c.module.data_segments, 1);
        assert_eq!(c.module.globals, vec![("i32".to_string(), true)]);
        assert_eq!(c.operators.get("I32Add"), Some(&1));
        assert_eq!(c.operators.get("LocalGet"), Some(&2));
        assert_eq!(c.total_locals, 0);
    }

    #[test]
    fn manifest_names_env_import_as_w2c_symbol() {
        let m = manifest(&tiny()).expect("manifest");
        let text = render_manifest(&m);
        assert!(
            text.contains("import func env.log symbol=w2c_env_log"),
            "manifest:\n{text}"
        );
        assert!(
            text.contains("export func add index=1 (func (param i32 i32) (result i32))"),
            "manifest:\n{text}"
        );
    }

    #[test]
    fn sanitize_replaces_dots_and_dashes() {
        assert_eq!(sanitize("a.b-c_d"), "a_b_c_d");
    }
}
