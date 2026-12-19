use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use indexmap::IndexMap;
use starness_ir::{
    AssignRef, DelayRef, DiagnosticRenderOptions, GuardRef, IrDiagnostic, IrValidationError,
    MachineDef, SourceSpan, StateId, StateKind, StateNodeDef, format_ir_diagnostics,
};
use dupe::{Dupe, OptionDupedExt};
use starlark::environment::{FrozenModule, Module};
use starlark::eval::{Evaluator, FileLoader};
use starlark::syntax::AstModule;
use starlark::typing::{AstModuleTypecheck, Interface, Ty};
use starlark::values::typing::TypeCompiled;
use starlark::values::{FrozenValue, OwnedFrozenValue, ValueLike};
use thiserror::Error;

use crate::dsl::{chart_dialect, chart_globals};
use crate::eval::{CompiledEvalSuite, FrozenStarlarkEvalSuite};
use crate::inspect::{AstScan, scan_ast_module};
use crate::schema::{TypeRegistry, TypeShape, parse_type_expr, with_active_type_registry};
use crate::stdlib::{BUILTIN_STATECHART_SERVICE, resolve_builtin_module};
use crate::testing::{CompiledTestSuite, FrozenStarlarkTestSuite, validate_json_against_shape};
use crate::types::{
    AgentToolDataGen, ArtifactMode, FrozenStarlarkMachine, INVOKE_INPUT_SLOT_KEY,
    INVOKE_STATECHART_REF_KEY, INVOKE_STATECHART_SLOT_KEY, IrValidationReport,
    starlark_input_slot_name, starlark_output_slot_name, starlark_statechart_slot_name,
    starlark_tool_slot_name,
};

/// Frozen, pre-validated MCP tool definition extracted from a `.star` statechart.
#[derive(Debug, Clone)]
pub enum CompiledAgentTool {
    Artifact {
        name: String,
        description: String,
        input_schema: serde_json::Value,
        shape: TypeShape,
        schema_ctor: OwnedFrozenValue,
        mode: ArtifactMode,
        required: bool,
        validate: Option<OwnedFrozenValue>,
    },
    Read {
        name: String,
        description: String,
        input_schema: serde_json::Value,
        shape: Option<TypeShape>,
        schema_ctor: Option<OwnedFrozenValue>,
        handler: OwnedFrozenValue,
    },
}

impl CompiledAgentTool {
    pub fn name(&self) -> &str {
        match self {
            Self::Artifact { name, .. } | Self::Read { name, .. } => name,
        }
    }

    pub fn description(&self) -> &str {
        match self {
            Self::Artifact { description, .. } | Self::Read { description, .. } => description,
        }
    }

    pub fn input_schema(&self) -> &serde_json::Value {
        match self {
            Self::Artifact { input_schema, .. } | Self::Read { input_schema, .. } => input_schema,
        }
    }
}

/// Resolved static type schema for a `final_state(output = ...)` terminal output.
#[derive(Debug, Clone)]
pub struct CompiledFinalOutput {
    pub type_name: String,
    pub shape: TypeShape,
    pub json_schema: serde_json::Value,
}

/// Compiled, validated statechart paired with thread-safe frozen Starlark callables.
#[derive(Debug, Clone)]
pub struct CompiledChart {
    pub ir: MachineDef,
    pub guards: HashMap<String, OwnedFrozenValue>,
    pub reducers: HashMap<String, OwnedFrozenValue>,
    pub delays: HashMap<String, OwnedFrozenValue>,
    pub inputs: HashMap<String, OwnedFrozenValue>,
    pub emit_payloads: HashMap<String, OwnedFrozenValue>,
    pub outputs: HashMap<String, OwnedFrozenValue>,
    pub tools: HashMap<String, CompiledAgentTool>,
    /// Compiled child statecharts indexed by both slot name (`__starlark_statechart_N`) and child `ir.id`.
    pub child_charts: HashMap<String, Arc<CompiledChart>>,
    /// Declared typed output schemas keyed by terminal `StateId`.
    pub final_output_schemas: BTreeMap<StateId, CompiledFinalOutput>,
    pub type_registry: TypeRegistry,
    /// Optional frozen `RecordType` constructor if `machine(context = ...)` used a Starlark `record(...)`.
    pub context_record_type: Option<OwnedFrozenValue>,
    /// Static AST metadata (imported `@starness/*` modules, `secret(...)` sites, capability hints).
    pub ast_scan: AstScan,
    /// Loaded user `.star` source text keyed by module identifier for diagnostic snippets.
    pub loaded_sources: HashMap<String, String>,
}

/// Errors produced when parsing, typechecking, or evaluating a `.star` statechart.
#[derive(Debug, Error)]
pub enum ChartCompileError {
    #[error("failed to read `{path}`: {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },

    #[error("cyclic `load()` dependency detected involving `{0}`")]
    LoadCycle(String),

    #[error("syntax error:\n{0}")]
    Parse(String),

    #[error("static typecheck failed:\n{0}")]
    Typecheck(String),

    #[error("evaluation error:\n{0}")]
    Eval(String),

    #[error("{}", format_ir_diagnostics(.diagnostics, .sources, DiagnosticRenderOptions { color: false }))]
    IrValidation {
        diagnostics: Vec<IrDiagnostic>,
        sources: HashMap<String, String>,
    },

    #[error("freeze error:\n{0}")]
    Freeze(String),

    #[error("module `{module}` does not export `{symbol}`")]
    MissingExport { module: String, symbol: String },

    #[error("module `{module}` does not export any `StateChart`")]
    NoStateChartExport { module: String },

    #[error("module `{module}` exports multiple `StateChart` values ({}); pass `--export <name>` to choose one", .candidates.join(", "))]
    AmbiguousExport {
        module: String,
        candidates: Vec<String>,
    },

    #[error("export `{symbol}` in `{module}` has type `{actual}`, expected `StateChart`")]
    InvalidExportType {
        module: String,
        symbol: String,
        actual: String,
    },

    #[error("module `{module}` does not export any `TestSuite`")]
    NoTestSuiteExport { module: String },

    #[error("module `{module}` exports multiple `TestSuite` values ({}); pass `--export <name>` to choose one", .candidates.join(", "))]
    AmbiguousTestSuiteExport {
        module: String,
        candidates: Vec<String>,
    },

    #[error("module `{module}` does not export any `EvalSuite`")]
    NoEvalSuiteExport { module: String },

    #[error("module `{module}` exports multiple `EvalSuite` values ({}); pass `--export <name>` to choose one", .candidates.join(", "))]
    AmbiguousEvalSuiteExport {
        module: String,
        candidates: Vec<String>,
    },
}

/// Unified compiled artifact returned by [`compile_starlark_artifact_file`] for `starness check`.
#[derive(Debug, Clone)]
pub enum CompiledArtifact {
    Chart(Box<CompiledChart>),
    TestSuite(Box<CompiledTestSuite>),
    EvalSuite(Box<CompiledEvalSuite>),
}

/// Resolves Starlark module paths for `load(...)` statements.
pub trait SourceResolver: Send + Sync {
    /// Resolves `load_path` requested from `from_module` into `(canonical_id, source_code)`.
    fn resolve(
        &self,
        from_module: &str,
        load_path: &str,
    ) -> Result<(String, String), ChartCompileError>;
}

/// Filesystem-backed resolver supporting relative `load("events.star", ...)` imports.
#[derive(Debug, Default, Clone)]
pub struct FsResolver;

impl SourceResolver for FsResolver {
    fn resolve(
        &self,
        from_module: &str,
        load_path: &str,
    ) -> Result<(String, String), ChartCompileError> {
        let base_dir = Path::new(from_module)
            .parent()
            .unwrap_or_else(|| Path::new("."));
        let joined = base_dir.join(load_path);
        let canonical = std::fs::canonicalize(&joined).unwrap_or(joined);
        let path_str = canonical.to_string_lossy().into_owned();
        let source = std::fs::read_to_string(&canonical).map_err(|source| ChartCompileError::Io {
            path: path_str.clone(),
            source,
        })?;
        Ok((path_str, source))
    }
}

/// Thread-safe in-memory resolver for testing multi-file `load()` without touching disk.
#[derive(Debug, Default, Clone)]
pub struct InMemoryResolver {
    files: Arc<HashMap<String, String>>,
}

impl InMemoryResolver {
    pub fn new(files: HashMap<String, String>) -> Self {
        Self {
            files: Arc::new(files),
        }
    }
}

impl SourceResolver for InMemoryResolver {
    fn resolve(
        &self,
        from_module: &str,
        load_path: &str,
    ) -> Result<(String, String), ChartCompileError> {
        if let Some(src) = self.files.get(load_path) {
            return Ok((load_path.to_owned(), src.clone()));
        }
        let relative = Path::new(from_module)
            .parent()
            .map(|p| p.join(load_path).to_string_lossy().into_owned())
            .unwrap_or_else(|| load_path.to_owned());
        if let Some(src) = self.files.get(&relative) {
            return Ok((relative, src.clone()));
        }
        Err(ChartCompileError::Io {
            path: load_path.to_owned(),
            source: std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("module `{load_path}` not found in memory resolver"),
            ),
        })
    }
}

#[derive(Clone)]
struct MapFileLoader {
    modules: Arc<HashMap<String, FrozenModule>>,
}

impl FileLoader for MapFileLoader {
    fn load(&self, path: &str) -> starlark::Result<FrozenModule> {
        self.modules
            .get(path)
            .duped()
            .ok_or_else(|| starlark::Error::new_other(anyhow::anyhow!("unknown load `{path}`")))
    }
}

#[derive(Clone)]
struct CachedModule {
    interface: Interface,
    frozen: FrozenModule,
    ast_scan: AstScan,
}

/// Compiles a `.star` file from disk, resolving any `load(...)` statements relative to the file.
pub fn compile_starlark_file(
    path: impl AsRef<Path>,
    export_symbol: Option<&str>,
) -> Result<CompiledChart, ChartCompileError> {
    let raw_path = path.as_ref();
    let canonical: PathBuf =
        std::fs::canonicalize(raw_path).unwrap_or_else(|_| raw_path.to_path_buf());
    let module_id = canonical.to_string_lossy().into_owned();
    let source = std::fs::read_to_string(&canonical).map_err(|source| ChartCompileError::Io {
        path: module_id.clone(),
        source,
    })?;
    compile_with_resolver_opt(&module_id, &source, export_symbol, &FsResolver)
}

/// Compiles an inline Starlark string with no external `load(...)` dependencies.
pub fn compile_starlark_str(
    filename: &str,
    source: &str,
    export_symbol: Option<&str>,
) -> Result<CompiledChart, ChartCompileError> {
    compile_with_resolver_opt(
        filename,
        source,
        export_symbol,
        &InMemoryResolver::default(),
    )
}

/// Compiles a Starlark module with a custom [`SourceResolver`] for multi-file `load(...)` support.
pub fn compile_with_resolver(
    module_id: &str,
    source: &str,
    export_symbol: &str,
    resolver: &dyn SourceResolver,
) -> Result<CompiledChart, ChartCompileError> {
    compile_with_resolver_opt(module_id, source, Some(export_symbol), resolver)
}

/// Compiles a `@starness/test` `.star` file from disk, resolving relative `load(...)` imports.
pub fn compile_test_suite_file(
    path: impl AsRef<Path>,
    export_symbol: Option<&str>,
) -> Result<CompiledTestSuite, ChartCompileError> {
    let raw_path = path.as_ref();
    let canonical: PathBuf =
        std::fs::canonicalize(raw_path).unwrap_or_else(|_| raw_path.to_path_buf());
    let module_id = canonical.to_string_lossy().into_owned();
    let source = std::fs::read_to_string(&canonical).map_err(|source| ChartCompileError::Io {
        path: module_id.clone(),
        source,
    })?;
    compile_test_suite_with_resolver(&module_id, &source, export_symbol, &FsResolver)
}

/// Compiles an inline `@starness/test` Starlark string.
pub fn compile_test_suite_str(
    filename: &str,
    source: &str,
    export_symbol: Option<&str>,
) -> Result<CompiledTestSuite, ChartCompileError> {
    compile_test_suite_with_resolver(
        filename,
        source,
        export_symbol,
        &InMemoryResolver::default(),
    )
}

/// Compiles a `@starness/test` module with a custom [`SourceResolver`].
pub fn compile_test_suite_with_resolver(
    module_id: &str,
    source: &str,
    export_symbol: Option<&str>,
    resolver: &dyn SourceResolver,
) -> Result<CompiledTestSuite, ChartCompileError> {
    let cache: Mutex<HashMap<String, CachedModule>> = Mutex::new(HashMap::new());
    let mut visiting: HashSet<String> = HashSet::new();
    let all_loaded_modules: Mutex<Vec<FrozenModule>> = Mutex::new(Vec::new());
    let loaded_sources: Mutex<HashMap<String, String>> = Mutex::new(HashMap::new());

    let root = compile_module_recursive(
        module_id,
        source,
        resolver,
        &cache,
        &mut visiting,
        &all_loaded_modules,
        &loaded_sources,
    )?;

    let sources = loaded_sources.into_inner().unwrap();
    extract_compiled_test_suite(
        module_id,
        export_symbol,
        &root.frozen,
        &all_loaded_modules.into_inner().unwrap(),
        root.ast_scan,
        &sources,
    )
}

/// Compiles a `@starness/eval` `.star` file from disk, resolving relative `load(...)` imports.
pub fn compile_eval_suite_file(
    path: impl AsRef<Path>,
    export_symbol: Option<&str>,
) -> Result<CompiledEvalSuite, ChartCompileError> {
    let raw_path = path.as_ref();
    let canonical: PathBuf =
        std::fs::canonicalize(raw_path).unwrap_or_else(|_| raw_path.to_path_buf());
    let base_dir = canonical.parent().map(Path::to_path_buf);
    let module_id = canonical.to_string_lossy().into_owned();
    let source = std::fs::read_to_string(&canonical).map_err(|source| ChartCompileError::Io {
        path: module_id.clone(),
        source,
    })?;
    let mut compiled =
        compile_eval_suite_with_resolver(&module_id, &source, export_symbol, &FsResolver)?;
    compiled.base_dir = base_dir;
    Ok(compiled)
}

/// Compiles an inline `@starness/eval` Starlark string.
pub fn compile_eval_suite_str(
    filename: &str,
    source: &str,
    export_symbol: Option<&str>,
) -> Result<CompiledEvalSuite, ChartCompileError> {
    compile_eval_suite_with_resolver(
        filename,
        source,
        export_symbol,
        &InMemoryResolver::default(),
    )
}

/// Compiles a `@starness/eval` module with a custom [`SourceResolver`].
pub fn compile_eval_suite_with_resolver(
    module_id: &str,
    source: &str,
    export_symbol: Option<&str>,
    resolver: &dyn SourceResolver,
) -> Result<CompiledEvalSuite, ChartCompileError> {
    let cache: Mutex<HashMap<String, CachedModule>> = Mutex::new(HashMap::new());
    let mut visiting: HashSet<String> = HashSet::new();
    let all_loaded_modules: Mutex<Vec<FrozenModule>> = Mutex::new(Vec::new());
    let loaded_sources: Mutex<HashMap<String, String>> = Mutex::new(HashMap::new());

    let root = compile_module_recursive(
        module_id,
        source,
        resolver,
        &cache,
        &mut visiting,
        &all_loaded_modules,
        &loaded_sources,
    )?;

    let sources = loaded_sources.into_inner().unwrap();
    extract_compiled_eval_suite(
        module_id,
        export_symbol,
        &root.frozen,
        &all_loaded_modules.into_inner().unwrap(),
        root.ast_scan,
        None,
        &sources,
    )
}

/// Compiles a `StateChart`, `TestSuite`, or `EvalSuite` from disk (used by `starness check`).
pub fn compile_starlark_artifact_file(
    path: impl AsRef<Path>,
    export_symbol: Option<&str>,
) -> Result<CompiledArtifact, ChartCompileError> {
    compile_starlark_artifact_file_with_source(path, None, export_symbol)
}

/// Compiles a `StateChart`, `TestSuite`, or `EvalSuite` with an optional unsaved in-memory
/// source override for the root file (used by `starness lsp`), resolving relative `load(...)`
/// dependencies from disk.
pub fn compile_starlark_artifact_file_with_source(
    path: impl AsRef<Path>,
    source_override: Option<&str>,
    export_symbol: Option<&str>,
) -> Result<CompiledArtifact, ChartCompileError> {
    let raw_path = path.as_ref();
    let canonical: PathBuf =
        std::fs::canonicalize(raw_path).unwrap_or_else(|_| raw_path.to_path_buf());
    let base_dir = canonical.parent().map(Path::to_path_buf);
    let module_id = canonical.to_string_lossy().into_owned();
    let source = match source_override {
        Some(text) => text.to_owned(),
        None => std::fs::read_to_string(&canonical).map_err(|source| ChartCompileError::Io {
            path: module_id.clone(),
            source,
        })?,
    };

    let cache: Mutex<HashMap<String, CachedModule>> = Mutex::new(HashMap::new());
    let mut visiting: HashSet<String> = HashSet::new();
    let all_loaded_modules: Mutex<Vec<FrozenModule>> = Mutex::new(Vec::new());
    let loaded_sources: Mutex<HashMap<String, String>> = Mutex::new(HashMap::new());

    let root = compile_module_recursive(
        &module_id,
        &source,
        &FsResolver,
        &cache,
        &mut visiting,
        &all_loaded_modules,
        &loaded_sources,
    )?;
    let loaded = all_loaded_modules.into_inner().unwrap();
    let sources = loaded_sources.into_inner().unwrap();

    // If an explicit export symbol is requested, dispatch by its runtime type.
    if let Some(symbol) = export_symbol {
        let val = root
            .frozen
            .get_option(symbol)
            .map_err(|e| ChartCompileError::Eval(format!("{e:#}")))?
            .ok_or_else(|| ChartCompileError::MissingExport {
                module: module_id.clone(),
                symbol: symbol.to_owned(),
            })?;
        if val.value().downcast_ref::<FrozenStarlarkEvalSuite>().is_some() {
            return extract_compiled_eval_suite(
                &module_id,
                Some(symbol),
                &root.frozen,
                &loaded,
                root.ast_scan,
                base_dir,
                &sources,
            )
            .map(|s| CompiledArtifact::EvalSuite(Box::new(s)));
        }
        if val.value().downcast_ref::<FrozenStarlarkTestSuite>().is_some() {
            return extract_compiled_test_suite(
                &module_id,
                Some(symbol),
                &root.frozen,
                &loaded,
                root.ast_scan,
                &sources,
            )
            .map(|s| CompiledArtifact::TestSuite(Box::new(s)));
        }
        return extract_compiled_chart(
            &module_id,
            Some(symbol),
            &root.frozen,
            &loaded,
            root.ast_scan,
            &sources,
        )
        .map(|c| CompiledArtifact::Chart(Box::new(c)));
    }

    // Prefer EvalSuite / TestSuite when present (eval & test files often re-export `chart`).
    let has_eval_suite = root.frozen.names().any(|name| {
        root.frozen
            .get_option(name.as_str())
            .ok()
            .flatten()
            .is_some_and(|v| v.value().downcast_ref::<FrozenStarlarkEvalSuite>().is_some())
    });
    if has_eval_suite {
        return extract_compiled_eval_suite(
            &module_id,
            None,
            &root.frozen,
            &loaded,
            root.ast_scan,
            base_dir,
            &sources,
        )
        .map(|s| CompiledArtifact::EvalSuite(Box::new(s)));
    }

    let has_test_suite = root.frozen.names().any(|name| {
        root.frozen
            .get_option(name.as_str())
            .ok()
            .flatten()
            .is_some_and(|v| v.value().downcast_ref::<FrozenStarlarkTestSuite>().is_some())
    });
    if has_test_suite {
        return extract_compiled_test_suite(
            &module_id,
            None,
            &root.frozen,
            &loaded,
            root.ast_scan,
            &sources,
        )
        .map(|s| CompiledArtifact::TestSuite(Box::new(s)));
    }

    extract_compiled_chart(
        &module_id,
        None,
        &root.frozen,
        &loaded,
        root.ast_scan,
        &sources,
    )
    .map(|c| CompiledArtifact::Chart(Box::new(c)))
}

fn compile_with_resolver_opt(
    module_id: &str,
    source: &str,
    export_symbol: Option<&str>,
    resolver: &dyn SourceResolver,
) -> Result<CompiledChart, ChartCompileError> {
    let cache: Mutex<HashMap<String, CachedModule>> = Mutex::new(HashMap::new());
    let mut visiting: HashSet<String> = HashSet::new();
    let all_loaded_modules: Mutex<Vec<FrozenModule>> = Mutex::new(Vec::new());
    let loaded_sources: Mutex<HashMap<String, String>> = Mutex::new(HashMap::new());

    let root = compile_module_recursive(
        module_id,
        source,
        resolver,
        &cache,
        &mut visiting,
        &all_loaded_modules,
        &loaded_sources,
    )?;

    let sources = loaded_sources.into_inner().unwrap();
    extract_compiled_chart(
        module_id,
        export_symbol,
        &root.frozen,
        &all_loaded_modules.into_inner().unwrap(),
        root.ast_scan,
        &sources,
    )
}

fn compile_module_recursive(
    module_id: &str,
    source: &str,
    resolver: &dyn SourceResolver,
    cache: &Mutex<HashMap<String, CachedModule>>,
    visiting: &mut HashSet<String>,
    all_loaded_modules: &Mutex<Vec<FrozenModule>>,
    loaded_sources: &Mutex<HashMap<String, String>>,
) -> Result<CachedModule, ChartCompileError> {
    if let Some(existing) = cache.lock().unwrap().get(module_id).cloned() {
        return Ok(existing);
    }
    if !visiting.insert(module_id.to_owned()) {
        return Err(ChartCompileError::LoadCycle(module_id.to_owned()));
    }

    let is_builtin_mod = module_id.starts_with("@starness/");
    if !is_builtin_mod {
        loaded_sources
            .lock()
            .unwrap()
            .insert(module_id.to_owned(), source.to_owned());
    }

    let globals = chart_globals();
    let dialect = chart_dialect();

    let ast = AstModule::parse(module_id, source.to_owned(), &dialect)
        .map_err(|e| ChartCompileError::Parse(format!("{e:#}")))?;

    let mut ast_scan = if is_builtin_mod {
        AstScan::default()
    } else {
        scan_ast_module(&ast)
    };

    let mut load_interfaces: HashMap<String, Interface> = HashMap::new();
    let mut load_modules: HashMap<String, FrozenModule> = HashMap::new();

    for load in ast.loads() {
        let load_str = load.module_id;
        let (dep_id, dep_source) = match resolve_builtin_module(load_str) {
            Some((builtin_id, builtin_src)) => (builtin_id.to_owned(), builtin_src.to_owned()),
            None => resolver.resolve(module_id, load_str)?,
        };
        let dep_compiled = compile_module_recursive(
            &dep_id,
            &dep_source,
            resolver,
            cache,
            visiting,
            all_loaded_modules,
            loaded_sources,
        )?;
        if !is_builtin_mod && !dep_id.starts_with("@starness/") {
            ast_scan.merge(&dep_compiled.ast_scan);
        }
        load_interfaces.insert(load_str.to_owned(), dep_compiled.interface);
        load_modules.insert(load_str.to_owned(), dep_compiled.frozen);
    }

    // Pass 1a: Ahead-of-time static typechecking of module scopes and `def` bodies.
    let (mut type_errors, _typemap, static_interface, _approx) =
        ast.clone().typecheck(&globals, &load_interfaces);

    // Pass 1b: Starlark's `AstModule::typecheck` only solves constraints inside `def` blocks.
    // Synthesize a top-level checker function over top-level statements so calls like
    // `transition(...)` and `machine(...)` at module scope are statically typechecked too
    // before any evaluation occurs.
    if type_errors.is_empty()
        && let Some(top_check_src) = build_top_level_typecheck_source(source)
        && let Ok(top_ast) = AstModule::parse(module_id, top_check_src, &dialect)
    {
        let (top_errors, _, _, _) = top_ast.typecheck(&globals, &load_interfaces);
        type_errors.extend(top_errors);
    }

    if !type_errors.is_empty() {
        let rendered = type_errors
            .into_iter()
            .map(|e| format!("{e:#}"))
            .collect::<Vec<_>>()
            .join("\n\n");
        visiting.remove(module_id);
        return Err(ChartCompileError::Typecheck(rendered));
    }

    // Pass 2: Evaluate in a temporary heap and freeze into an immutable FrozenModule.
    let dep_frozen: Vec<FrozenModule> = load_modules.values().cloned().collect();
    let dep_registry = TypeRegistry::from_frozen_modules(&dep_frozen);
    let file_loader = MapFileLoader {
        modules: Arc::new(load_modules),
    };

    let frozen = Module::with_temp_heap(|module| {
        with_active_type_registry(&dep_registry, || {
            let mut eval = Evaluator::new(&module);
            eval.set_loader(&file_loader);
            eval.eval_module(ast, &globals).map_err(|err| {
                let sources_snapshot = loaded_sources.lock().unwrap().clone();
                ChartCompileError::from_starlark_eval_with_sources(err, sources_snapshot)
            })
        })?;
        module
            .freeze()
            .map_err(|e| ChartCompileError::Freeze(format!("{e:?}")))
    })?;

    let mut precise_bindings: HashMap<String, Ty> = HashMap::new();
    for name in frozen.names() {
        let name_str = name.as_str();
        if let Ok(Some(owned)) = frozen.get_option(name_str) {
            let precise_ty = Ty::of_value(owned.value());
            let final_ty = match static_interface.get(name_str) {
                Some(st) if precise_ty == Ty::any() => st.dupe(),
                _ => precise_ty,
            };
            precise_bindings.insert(name_str.to_owned(), final_ty);
        }
    }
    let interface = Interface::new(precise_bindings);

    visiting.remove(module_id);

    let compiled = CachedModule {
        interface,
        frozen: frozen.dupe(),
        ast_scan,
    };
    all_loaded_modules.lock().unwrap().push(frozen);
    cache
        .lock()
        .unwrap()
        .insert(module_id.to_owned(), compiled.clone());
    Ok(compiled)
}

impl ChartCompileError {
    fn from_starlark_eval_with_sources(
        err: starlark::Error,
        sources: HashMap<String, String>,
    ) -> Self {
        match err.kind() {
            starlark::ErrorKind::Native(inner) | starlark::ErrorKind::Other(inner) => {
                if let Some(report) = inner.downcast_ref::<IrValidationReport>() {
                    return Self::IrValidation {
                        diagnostics: report.diagnostics.clone(),
                        sources,
                    };
                }
            }
            _ => {}
        }
        Self::Eval(format!("{err:#}"))
    }

    /// Returns structured IR diagnostics when this failure is an IR/statechart validation error.
    pub fn ir_diagnostics(&self) -> Option<(&[IrDiagnostic], &HashMap<String, String>)> {
        match self {
            Self::IrValidation {
                diagnostics,
                sources,
            } => Some((diagnostics.as_slice(), sources)),
            _ => None,
        }
    }
}

fn extract_compiled_chart(
    module_id: &str,
    export_symbol: Option<&str>,
    frozen_module: &FrozenModule,
    loaded_modules: &[FrozenModule],
    ast_scan: AstScan,
    loaded_sources: &HashMap<String, String>,
) -> Result<CompiledChart, ChartCompileError> {
    let exported: OwnedFrozenValue = match export_symbol {
        Some(symbol) => {
            let val = frozen_module
                .get_option(symbol)
                .map_err(|e| ChartCompileError::Eval(format!("{e:#}")))?
                .ok_or_else(|| ChartCompileError::MissingExport {
                    module: module_id.to_owned(),
                    symbol: symbol.to_owned(),
                })?;
            if val.value().downcast_ref::<FrozenStarlarkMachine>().is_none() {
                return Err(ChartCompileError::InvalidExportType {
                    module: module_id.to_owned(),
                    symbol: symbol.to_owned(),
                    actual: val.value().get_type().to_owned(),
                });
            }
            val
        }
        None => {
            let mut candidates: Vec<(String, OwnedFrozenValue)> = Vec::new();
            for name in frozen_module.names() {
                if let Ok(Some(val)) = frozen_module.get_option(name.as_str())
                    && val.value().downcast_ref::<FrozenStarlarkMachine>().is_some()
                {
                    candidates.push((name.as_str().to_owned(), val));
                }
            }
            match candidates.len() {
                0 => {
                    return Err(ChartCompileError::NoStateChartExport {
                        module: module_id.to_owned(),
                    });
                }
                1 => candidates.into_iter().next().unwrap().1,
                _ => {
                    if let Some((_, chart_val)) =
                        candidates.iter().find(|(name, _)| name == "chart")
                    {
                        chart_val.clone()
                    } else {
                        let mut names: Vec<String> =
                            candidates.into_iter().map(|(n, _)| n).collect();
                        names.sort();
                        return Err(ChartCompileError::AmbiguousExport {
                            module: module_id.to_owned(),
                            candidates: names,
                        });
                    }
                }
            }
        }
    };

    let machine = exported
        .value()
        .downcast_ref::<FrozenStarlarkMachine>()
        .expect("verified FrozenStarlarkMachine above");

    compile_frozen_machine(
        machine,
        frozen_module.frozen_heap(),
        loaded_modules,
        ast_scan,
        loaded_sources,
    )
}

fn extract_compiled_test_suite(
    module_id: &str,
    export_symbol: Option<&str>,
    frozen_module: &FrozenModule,
    loaded_modules: &[FrozenModule],
    ast_scan: AstScan,
    loaded_sources: &HashMap<String, String>,
) -> Result<CompiledTestSuite, ChartCompileError> {
    let exported: OwnedFrozenValue = match export_symbol {
        Some(symbol) => {
            let val = frozen_module
                .get_option(symbol)
                .map_err(|e| ChartCompileError::Eval(format!("{e:#}")))?
                .ok_or_else(|| ChartCompileError::MissingExport {
                    module: module_id.to_owned(),
                    symbol: symbol.to_owned(),
                })?;
            if val.value().downcast_ref::<FrozenStarlarkTestSuite>().is_none() {
                return Err(ChartCompileError::InvalidExportType {
                    module: module_id.to_owned(),
                    symbol: symbol.to_owned(),
                    actual: val.value().get_type().to_owned(),
                });
            }
            val
        }
        None => {
            let mut candidates: Vec<(String, OwnedFrozenValue)> = Vec::new();
            for name in frozen_module.names() {
                if let Ok(Some(val)) = frozen_module.get_option(name.as_str())
                    && val.value().downcast_ref::<FrozenStarlarkTestSuite>().is_some()
                {
                    candidates.push((name.as_str().to_owned(), val));
                }
            }
            match candidates.len() {
                0 => {
                    return Err(ChartCompileError::NoTestSuiteExport {
                        module: module_id.to_owned(),
                    });
                }
                1 => candidates.into_iter().next().unwrap().1,
                _ => {
                    if let Some((_, suite_val)) = candidates
                        .iter()
                        .find(|(name, _)| name == "tests" || name == "test_suite" || name == "suite")
                    {
                        suite_val.clone()
                    } else {
                        let mut names: Vec<String> =
                            candidates.into_iter().map(|(n, _)| n).collect();
                        names.sort();
                        return Err(ChartCompileError::AmbiguousTestSuiteExport {
                            module: module_id.to_owned(),
                            candidates: names,
                        });
                    }
                }
            }
        }
    };

    let suite = exported
        .value()
        .downcast_ref::<FrozenStarlarkTestSuite>()
        .expect("verified FrozenStarlarkTestSuite above");

    let machine = suite
        .machine
        .to_value()
        .downcast_ref::<FrozenStarlarkMachine>()
        .ok_or_else(|| ChartCompileError::Eval("TestSuite machine is not a FrozenStarlarkMachine".to_owned()))?;

    let heap = frozen_module.frozen_heap();
    let chart = compile_frozen_machine(machine, heap, loaded_modules, ast_scan, loaded_sources)?;

    let mut callbacks = Vec::with_capacity(suite.callbacks.len());
    for cb in &suite.callbacks {
        // SAFETY: `cb` was frozen into `frozen_module`'s heap during `module.freeze()`.
        let owned = unsafe { OwnedFrozenValue::new(heap.dupe(), *cb) };
        callbacks.push(owned);
    }

    Ok(CompiledTestSuite {
        chart,
        base_stubs: suite.spec.0.base_stubs.clone(),
        scenarios: suite.spec.0.scenarios.clone(),
        callbacks,
    })
}

fn extract_compiled_eval_suite(
    module_id: &str,
    export_symbol: Option<&str>,
    frozen_module: &FrozenModule,
    loaded_modules: &[FrozenModule],
    ast_scan: AstScan,
    base_dir: Option<PathBuf>,
    loaded_sources: &HashMap<String, String>,
) -> Result<CompiledEvalSuite, ChartCompileError> {
    let exported: OwnedFrozenValue = match export_symbol {
        Some(symbol) => {
            let val = frozen_module
                .get_option(symbol)
                .map_err(|e| ChartCompileError::Eval(format!("{e:#}")))?
                .ok_or_else(|| ChartCompileError::MissingExport {
                    module: module_id.to_owned(),
                    symbol: symbol.to_owned(),
                })?;
            if val.value().downcast_ref::<FrozenStarlarkEvalSuite>().is_none() {
                return Err(ChartCompileError::InvalidExportType {
                    module: module_id.to_owned(),
                    symbol: symbol.to_owned(),
                    actual: val.value().get_type().to_owned(),
                });
            }
            val
        }
        None => {
            let mut candidates: Vec<(String, OwnedFrozenValue)> = Vec::new();
            for name in frozen_module.names() {
                if let Ok(Some(val)) = frozen_module.get_option(name.as_str())
                    && val.value().downcast_ref::<FrozenStarlarkEvalSuite>().is_some()
                {
                    candidates.push((name.as_str().to_owned(), val));
                }
            }
            match candidates.len() {
                0 => {
                    return Err(ChartCompileError::NoEvalSuiteExport {
                        module: module_id.to_owned(),
                    });
                }
                1 => candidates.into_iter().next().unwrap().1,
                _ => {
                    if let Some((_, suite_val)) = candidates
                        .iter()
                        .find(|(name, _)| name == "evals" || name == "eval_suite" || name == "suite")
                    {
                        suite_val.clone()
                    } else {
                        let mut names: Vec<String> =
                            candidates.into_iter().map(|(n, _)| n).collect();
                        names.sort();
                        return Err(ChartCompileError::AmbiguousEvalSuiteExport {
                            module: module_id.to_owned(),
                            candidates: names,
                        });
                    }
                }
            }
        }
    };

    let suite = exported
        .value()
        .downcast_ref::<FrozenStarlarkEvalSuite>()
        .expect("verified FrozenStarlarkEvalSuite above");

    let machine = suite
        .machine
        .to_value()
        .downcast_ref::<FrozenStarlarkMachine>()
        .ok_or_else(|| {
            ChartCompileError::Eval("EvalSuite machine is not a FrozenStarlarkMachine".to_owned())
        })?;

    let heap = frozen_module.frozen_heap();
    let chart = compile_frozen_machine(machine, heap, loaded_modules, ast_scan, loaded_sources)?;

    let mut callbacks = Vec::with_capacity(suite.callbacks.len());
    for cb in &suite.callbacks {
        // SAFETY: `cb` was frozen into `frozen_module`'s heap during `module.freeze()`.
        let owned = unsafe { OwnedFrozenValue::new(heap.dupe(), *cb) };
        callbacks.push(owned);
    }

    Ok(CompiledEvalSuite {
        chart,
        spec: suite.spec.0.clone(),
        callbacks,
        base_dir,
    })
}

fn compile_frozen_machine(
    machine: &FrozenStarlarkMachine,
    heap: &starlark::values::FrozenHeapRef,
    loaded_modules: &[FrozenModule],
    ast_scan: AstScan,
    loaded_sources: &HashMap<String, String>,
) -> Result<CompiledChart, ChartCompileError> {
    let mut visiting = Vec::new();
    compile_frozen_machine_inner(
        machine,
        heap,
        loaded_modules,
        ast_scan,
        loaded_sources,
        &mut visiting,
        true,
    )
}

fn compile_frozen_machine_inner(
    machine: &FrozenStarlarkMachine,
    heap: &starlark::values::FrozenHeapRef,
    loaded_modules: &[FrozenModule],
    ast_scan: AstScan,
    loaded_sources: &HashMap<String, String>,
    visiting: &mut Vec<String>,
    include_loaded_module_charts: bool,
) -> Result<CompiledChart, ChartCompileError> {
    let this_id = machine.ir.0.id.clone();
    visiting.push(this_id.clone());

    let mut guards = HashMap::with_capacity(machine.guard_slots.len());
    for (slot, frozen_fn) in machine.guard_slots.iter().copied().enumerate() {
        let name = GuardRef::starlark_slot_name(slot);
        // SAFETY: `frozen_fn` was frozen into `heap` (or a transitive dependency kept alive by `heap`).
        let owned = unsafe { OwnedFrozenValue::new(heap.dupe(), frozen_fn) };
        guards.insert(name, owned);
    }

    let mut reducers = HashMap::with_capacity(machine.reducer_slots.len());
    for (slot, frozen_fn) in machine.reducer_slots.iter().copied().enumerate() {
        let name = AssignRef::starlark_slot_name(slot);
        let owned = unsafe { OwnedFrozenValue::new(heap.dupe(), frozen_fn) };
        reducers.insert(name, owned);
    }

    let mut delays = HashMap::with_capacity(machine.delay_slots.len());
    for (slot, frozen_fn) in machine.delay_slots.iter().copied().enumerate() {
        let name = DelayRef::starlark_slot_name(slot);
        let owned = unsafe { OwnedFrozenValue::new(heap.dupe(), frozen_fn) };
        delays.insert(name, owned);
    }

    let mut inputs = HashMap::with_capacity(machine.input_slots.len());
    for (slot, frozen_fn) in machine.input_slots.iter().copied().enumerate() {
        let name = starlark_input_slot_name(slot);
        let owned = unsafe { OwnedFrozenValue::new(heap.dupe(), frozen_fn) };
        inputs.insert(name, owned);
    }

    let mut emit_payloads = HashMap::with_capacity(machine.emit_slots.len());
    for (slot, frozen_fn) in machine.emit_slots.iter().copied().enumerate() {
        let name = starness_ir::ActionDef::emit_slot_name(slot);
        let owned = unsafe { OwnedFrozenValue::new(heap.dupe(), frozen_fn) };
        emit_payloads.insert(name, owned);
    }

    let mut outputs = HashMap::with_capacity(machine.output_slots.len());
    for (slot, frozen_fn) in machine.output_slots.iter().copied().enumerate() {
        let name = starlark_output_slot_name(slot);
        let owned = unsafe { OwnedFrozenValue::new(heap.dupe(), frozen_fn) };
        outputs.insert(name, owned);
    }

    let type_registry = TypeRegistry::from_frozen_modules(loaded_modules);

    let mut tools = HashMap::with_capacity(machine.tool_slots.len());
    for (slot, frozen_tool) in machine.tool_slots.iter().enumerate() {
        let slot_key = starlark_tool_slot_name(slot);
        let compiled_tool = match frozen_tool {
            AgentToolDataGen::Artifact {
                name,
                description,
                shape,
                schema_ctor,
                mode,
                required,
                validate,
            } => {
                let input_schema = shape.0.to_json_schema(&type_registry.shapes);
                let ctor_owned = unsafe { OwnedFrozenValue::new(heap.dupe(), *schema_ctor) };
                let validate_owned = validate
                    .map(|v| unsafe { OwnedFrozenValue::new(heap.dupe(), v) });
                CompiledAgentTool::Artifact {
                    name: name.clone(),
                    description: description.clone(),
                    input_schema,
                    shape: shape.0.clone(),
                    schema_ctor: ctor_owned,
                    mode: *mode,
                    required: *required,
                    validate: validate_owned,
                }
            }
            AgentToolDataGen::Read {
                name,
                description,
                shape,
                schema_ctor,
                handler,
            } => {
                let input_schema = match shape {
                    Some(s) => s.0.to_json_schema(&type_registry.shapes),
                    None => serde_json::json!({
                        "type": "object",
                        "properties": {},
                        "additionalProperties": false,
                    }),
                };
                let ctor_owned = schema_ctor
                    .map(|v| unsafe { OwnedFrozenValue::new(heap.dupe(), v) });
                let handler_owned = unsafe { OwnedFrozenValue::new(heap.dupe(), *handler) };
                CompiledAgentTool::Read {
                    name: name.clone(),
                    description: description.clone(),
                    input_schema,
                    shape: shape.as_ref().map(|s| s.0.clone()),
                    schema_ctor: ctor_owned,
                    handler: handler_owned,
                }
            }
        };
        tools.insert(slot_key, compiled_tool);
    }

    let context_record_type = machine
        .initial_record_context
        .and_then(|initial_rec| find_matching_record_type(initial_rec, loaded_modules));

    // Resolve declared terminal `final_state(output = ...)` schemas.
    let final_output_schemas =
        resolve_final_output_schemas(machine, loaded_modules, &type_registry, &ast_scan);

    // Collect which child chart slots have an explicit `max_depth` bound on their invoke site.
    let bounded_slots = collect_max_depth_bounded_slots(&machine.ir.0.states);

    // Recursively compile statically referenced child statecharts with cycle detection.
    let mut child_charts: HashMap<String, Arc<CompiledChart>> = HashMap::new();
    for (slot, frozen_child_val) in machine.child_chart_slots.iter().copied().enumerate() {
        let slot_key = starlark_statechart_slot_name(slot);
        let child_machine = frozen_child_val
            .to_value()
            .downcast_ref::<FrozenStarlarkMachine>()
            .ok_or_else(|| {
                ChartCompileError::Eval(format!(
                    "child statechart slot `{slot_key}` is not a FrozenStarlarkMachine"
                ))
            })?;
        let child_id = child_machine.ir.0.id.clone();
        if let Some(pos) = visiting.iter().position(|id| id == &child_id) {
            if !bounded_slots.contains(&slot_key) {
                let mut cycle = visiting[pos..].to_vec();
                cycle.push(child_id);
                visiting.pop();
                let span = find_statechart_slot_span(&machine.ir.0.states, &slot_key)
                    .or_else(|| machine.ir.0.span.clone());
                let diag = IrDiagnostic::new(IrValidationError::StateChartInvokeCycle { cycle }, span)
                    .with_help(
                        "break the cycle or pass `max_depth = <n>` on `invoke_statechart(...)` if bounded recursion is intended",
                    );
                return Err(ChartCompileError::IrValidation {
                    diagnostics: vec![diag],
                    sources: loaded_sources.clone(),
                });
            }
            // Bounded recursive reference: skip re-compiling to avoid infinite compile recursion.
            continue;
        }
        let compiled_child = Arc::new(compile_frozen_machine_inner(
            child_machine,
            heap,
            loaded_modules,
            ast_scan.clone(),
            loaded_sources,
            visiting,
            false,
        )?);
        child_charts.insert(slot_key, Arc::clone(&compiled_child));
        child_charts.entry(child_id).or_insert(compiled_child);
    }

    // Also index any `StateChart` exported by loaded modules so dynamic `invoke_all` +
    // `statechart_spec(chart = ...)` can resolve child charts by ID at runtime.
    if include_loaded_module_charts {
        for module in loaded_modules {
            for name in module.names() {
                if let Ok(Some(owned)) = module.get_option(name.as_str())
                    && let Some(loaded_machine) = owned.value().downcast_ref::<FrozenStarlarkMachine>()
                {
                    let loaded_id = loaded_machine.ir.0.id.clone();
                    if loaded_id != this_id
                        && !child_charts.contains_key(&loaded_id)
                        && !visiting.contains(&loaded_id)
                    {
                        let compiled_child = Arc::new(compile_frozen_machine_inner(
                            loaded_machine,
                            heap,
                            loaded_modules,
                            ast_scan.clone(),
                            loaded_sources,
                            visiting,
                            false,
                        )?);
                        child_charts.insert(loaded_id, compiled_child);
                    }
                }
            }
        }
    }

    visiting.pop();

    let compiled = CompiledChart {
        ir: machine.ir.0.clone(),
        guards,
        reducers,
        delays,
        inputs,
        emit_payloads,
        outputs,
        tools,
        child_charts,
        final_output_schemas,
        type_registry,
        context_record_type,
        ast_scan,
        loaded_sources: loaded_sources.clone(),
    };

    // Statically validate all `invoke_statechart(...)` call sites against their child schemas.
    validate_statechart_invokes(&compiled)?;

    Ok(compiled)
}

fn collect_max_depth_bounded_slots(states: &IndexMap<StateId, StateNodeDef>) -> HashSet<String> {
    let mut bounded = HashSet::new();
    fn walk(states: &IndexMap<StateId, StateNodeDef>, bounded: &mut HashSet<String>) {
        for node in states.values() {
            for inv in &node.invoke {
                if inv.src == BUILTIN_STATECHART_SERVICE
                    && inv.input.get("max_depth").is_some_and(|v| v.is_u64())
                    && let Some(slot) = inv
                        .input
                        .get("chart")
                        .and_then(|c| c.get(INVOKE_STATECHART_SLOT_KEY))
                        .and_then(serde_json::Value::as_str)
                {
                    bounded.insert(slot.to_owned());
                }
            }
            match &node.kind {
                StateKind::Compound { states: c, .. } | StateKind::Parallel { states: c } => {
                    walk(c, bounded);
                }
                StateKind::Atomic | StateKind::Final | StateKind::History { .. } => {}
            }
        }
    }
    walk(states, &mut bounded);
    bounded
}

fn resolve_record_type_by_name(
    name: &str,
    type_registry: &TypeRegistry,
) -> Option<CompiledFinalOutput> {
    let shape = type_registry.shapes.get(name)?.clone();
    let json_schema = shape.to_json_schema(&type_registry.shapes);
    Some(CompiledFinalOutput {
        type_name: name.to_owned(),
        shape,
        json_schema,
    })
}

fn resolve_record_type_from_ctor_value(
    ctor_val: starlark::values::Value<'_>,
    type_registry: &TypeRegistry,
) -> Option<CompiledFinalOutput> {
    let rendered = ctor_val.to_string();
    let short_name = rendered
        .split('[')
        .next()
        .unwrap_or(&rendered)
        .trim()
        .to_owned();
    if let Some(found) = resolve_record_type_by_name(&short_name, type_registry) {
        return Some(found);
    }
    let shape = parse_type_expr(&rendered).ok()?;
    let type_name = type_registry
        .shapes
        .iter()
        .find_map(|(k, v)| (v == &shape).then(|| k.clone()))
        .unwrap_or(short_name);
    let json_schema = shape.to_json_schema(&type_registry.shapes);
    Some(CompiledFinalOutput {
        type_name,
        shape,
        json_schema,
    })
}

fn resolve_final_output_schemas(
    machine: &FrozenStarlarkMachine,
    loaded_modules: &[FrozenModule],
    type_registry: &TypeRegistry,
    ast_scan: &AstScan,
) -> BTreeMap<StateId, CompiledFinalOutput> {
    let mut out = BTreeMap::new();
    let final_ids: HashSet<String> = machine
        .ir
        .0
        .final_state_ids()
        .into_iter()
        .map(|s| s.as_str().to_owned())
        .collect();

    for meta in &machine.final_output_meta {
        if !final_ids.contains(&meta.state_id) {
            continue;
        }
        // 1. Explicit `output_type = MyRecord`
        if let Some(explicit) = meta.explicit_type
            && let Some(resolved) =
                resolve_record_type_from_ctor_value(explicit.to_value(), type_registry)
        {
            out.insert(StateId(meta.state_id.clone()), resolved);
            continue;
        }
        // 2. Static `Record` value (`final_state(output = MyRecord(...))`)
        if let Some(static_rec) = meta.static_record
            && let Some(ctor) = find_matching_record_type(static_rec, loaded_modules)
            && let Some(resolved) =
                resolve_record_type_from_ctor_value(ctor.value(), type_registry)
        {
            out.insert(StateId(meta.state_id.clone()), resolved);
            continue;
        }
        // 3. Callable `output = lambda ctx: MyRecord(...)` or `def fn(ctx) -> MyRecord:`
        if meta.output_callable.is_some() {
            for hint in &ast_scan.final_state_output_ctors {
                if hint.state_id == meta.state_id {
                    let resolved_name = ast_scan
                        .fn_return_ctors
                        .get(&hint.record_or_fn_ident)
                        .map(String::as_str)
                        .unwrap_or(hint.record_or_fn_ident.as_str());
                    if let Some(resolved) = resolve_record_type_by_name(resolved_name, type_registry)
                    {
                        out.insert(StateId(meta.state_id.clone()), resolved);
                        break;
                    }
                }
            }
        }
    }
    out
}

fn extract_context_record_shape(chart: &CompiledChart) -> Option<(String, TypeShape)> {
    let ctor = chart.context_record_type.as_ref()?;
    let rendered = ctor.value().to_string();
    let short_name = rendered
        .split('[')
        .next()
        .unwrap_or(&rendered)
        .trim()
        .to_owned();
    if let Some(shape) = chart.type_registry.shapes.get(&short_name) {
        return Some((short_name, shape.clone()));
    }
    let shape = parse_type_expr(&rendered).ok()?;
    let name = chart
        .type_registry
        .shapes
        .iter()
        .find_map(|(k, v)| (v == &shape).then(|| k.clone()))
        .unwrap_or(short_name);
    Some((name, shape))
}

fn find_statechart_slot_span(
    states: &IndexMap<StateId, StateNodeDef>,
    slot_key: &str,
) -> Option<SourceSpan> {
    for node in states.values() {
        for inv in &node.invoke {
            if inv.src == BUILTIN_STATECHART_SERVICE
                && inv
                    .input
                    .get("chart")
                    .and_then(|c| c.get(INVOKE_STATECHART_SLOT_KEY))
                    .and_then(serde_json::Value::as_str)
                    == Some(slot_key)
            {
                return inv.span.clone().or_else(|| node.span.clone());
            }
        }
        match &node.kind {
            StateKind::Compound { states: c, .. } | StateKind::Parallel { states: c } => {
                if let Some(found) = find_statechart_slot_span(c, slot_key) {
                    return Some(found);
                }
            }
            StateKind::Atomic | StateKind::Final | StateKind::History { .. } => {}
        }
    }
    None
}

fn validate_statechart_invokes(compiled: &CompiledChart) -> Result<(), ChartCompileError> {
    fn push_invoke_diag(
        diagnostics: &mut Vec<IrDiagnostic>,
        state_id: &StateId,
        reason: String,
        span: Option<SourceSpan>,
        help: Option<String>,
    ) {
        let mut diag = IrDiagnostic::new(
            IrValidationError::InvalidStateChartInvoke {
                state: state_id.clone(),
                reason,
            },
            span,
        );
        if let Some(h) = help {
            diag = diag.with_help(h);
        }
        diagnostics.push(diag);
    }

    fn walk_states(
        states: &IndexMap<StateId, StateNodeDef>,
        compiled: &CompiledChart,
        diagnostics: &mut Vec<IrDiagnostic>,
    ) {
        for (state_id, node) in states {
            for inv in &node.invoke {
                if inv.src != BUILTIN_STATECHART_SERVICE {
                    continue;
                }
                let inv_span = inv.span.clone().or_else(|| node.span.clone());
                let slot_key = inv
                    .input
                    .get("chart")
                    .and_then(|c| c.get(INVOKE_STATECHART_SLOT_KEY))
                    .and_then(serde_json::Value::as_str);
                let ref_id = inv
                    .input
                    .get(INVOKE_STATECHART_REF_KEY)
                    .and_then(serde_json::Value::as_str);
                let Some(child) = slot_key
                    .and_then(|k| compiled.child_charts.get(k))
                    .or_else(|| ref_id.and_then(|k| compiled.child_charts.get(k)))
                else {
                    continue;
                };

                // 1. Validate static `input` against child's context Record schema (partial dict or full Record).
                if let Some((ctx_rec_name, TypeShape::Record(fields))) =
                    extract_context_record_shape(child)
                    && let Some(raw_input) = inv.input.get("input")
                {
                    let is_dynamic_slot = raw_input
                        .as_object()
                        .is_some_and(|o| o.contains_key(INVOKE_INPUT_SLOT_KEY));
                    if !raw_input.is_null() && !is_dynamic_slot {
                        if let Some(obj) = raw_input.as_object() {
                            for (k, v) in obj {
                                let Some(field_shape) = fields.iter().find(|f| f.name == *k) else {
                                    let valid_fields: Vec<&str> =
                                        fields.iter().map(|f| f.name.as_str()).collect();
                                    let help = starness_ir::did_you_mean(k, valid_fields.iter().copied())
                                        .map(|s| format!("did you mean `{s}`?"));
                                    push_invoke_diag(
                                        diagnostics,
                                        state_id,
                                        format!(
                                            "unknown input field `{k}` for child statechart `{}` (`{ctx_rec_name}`); valid fields: {}",
                                            child.ir.id,
                                            valid_fields.join(", ")
                                        ),
                                        inv_span.clone(),
                                        help,
                                    );
                                    continue;
                                };
                                if let Err(err) = validate_json_against_shape(v, &field_shape.shape) {
                                    push_invoke_diag(
                                        diagnostics,
                                        state_id,
                                        format!(
                                            "invalid input field `{k}` for child statechart `{}` (`{ctx_rec_name}`): {err}",
                                            child.ir.id
                                        ),
                                        inv_span.clone(),
                                        Some(format!("ensure `{k}` matches `{ctx_rec_name}` field type")),
                                    );
                                }
                            }
                        } else {
                            push_invoke_diag(
                                diagnostics,
                                state_id,
                                format!(
                                    "input for child statechart `{}` must be `{ctx_rec_name}` or a dict matching its fields",
                                    child.ir.id
                                ),
                                inv_span.clone(),
                                Some(format!("pass `{ctx_rec_name}(...)` or a dict with matching fields")),
                            );
                        }
                    }
                }

                // 2. AST-based validation for dynamic `input`, `statechart_output(ev, OutputRecord)`,
                //    and `statechart_final_state(ev) == "..."`.
                let matching_hints: Vec<_> = compiled
                    .ast_scan
                    .statechart_invoke_sites
                    .iter()
                    .filter(|h| {
                        h.state_id.as_deref() == Some(state_id.as_str())
                            && (inv.id.is_none()
                                || h.invoke_id.is_none()
                                || h.invoke_id == inv.id)
                    })
                    .collect();

                let child_final_ids: BTreeSet<String> = child
                    .ir
                    .final_state_ids()
                    .into_iter()
                    .map(|s| s.as_str().to_owned())
                    .collect();
                let child_output_type_names: BTreeSet<String> = child
                    .final_output_schemas
                    .values()
                    .map(|o| o.type_name.clone())
                    .collect();

                for hint in matching_hints {
                    // Check dynamic input constructor / dict keys if child has a typed context Record.
                    if let Some((ctx_rec_name, TypeShape::Record(fields))) =
                        extract_context_record_shape(child)
                    {
                        if let Some(ctor_or_fn) = &hint.input_ctor {
                            let resolved_ctor = compiled
                                .ast_scan
                                .fn_return_ctors
                                .get(ctor_or_fn)
                                .unwrap_or(ctor_or_fn);
                            if compiled.type_registry.shapes.contains_key(resolved_ctor)
                                && resolved_ctor != &ctx_rec_name
                            {
                                push_invoke_diag(
                                    diagnostics,
                                    state_id,
                                    format!(
                                        "`input` produces `{resolved_ctor}`, but child statechart `{}` expects context record `{ctx_rec_name}`",
                                        child.ir.id
                                    ),
                                    inv_span.clone(),
                                    Some(format!("construct and return `{ctx_rec_name}(...)` from the input mapping")),
                                );
                            }
                        }
                        for key in &hint.input_dict_keys {
                            if !fields.iter().any(|f| f.name == *key) {
                                let valid_fields: Vec<&str> =
                                    fields.iter().map(|f| f.name.as_str()).collect();
                                let help = starness_ir::did_you_mean(key, valid_fields.iter().copied())
                                    .map(|s| format!("did you mean `{s}`?"));
                                push_invoke_diag(
                                    diagnostics,
                                    state_id,
                                    format!(
                                        "unknown input dict key `{key}` for child statechart `{}` (`{ctx_rec_name}`); valid fields: {}",
                                        child.ir.id,
                                        valid_fields.join(", ")
                                    ),
                                    inv_span.clone(),
                                    help,
                                );
                            }
                        }
                    }

                    // Collect output type checks & final_state checks from inline on_done + referenced defs.
                    let mut out_checks = hint.output_type_checks.clone();
                    let mut final_checks = hint.final_state_checks.clone();
                    for fn_ref in &hint.on_done_fn_refs {
                        if let Some(t) = compiled.ast_scan.fn_statechart_output_types.get(fn_ref) {
                            out_checks.extend(t.iter().cloned());
                        }
                        if let Some(f) = compiled.ast_scan.fn_statechart_final_states.get(fn_ref) {
                            final_checks.extend(f.iter().cloned());
                        }
                    }

                    if !child_output_type_names.is_empty() {
                        for checked_type in &out_checks {
                            if !child_output_type_names.contains(checked_type) {
                                let expected: Vec<&str> =
                                    child_output_type_names.iter().map(String::as_str).collect();
                                let help = starness_ir::did_you_mean(checked_type, expected.iter().copied())
                                    .map(|s| format!("did you mean `{s}`?"));
                                push_invoke_diag(
                                    diagnostics,
                                    state_id,
                                    format!(
                                        "`statechart_output(ev, {checked_type})` does not match child statechart `{}` declared terminal output type(s): {}",
                                        child.ir.id,
                                        expected.join(", ")
                                    ),
                                    inv_span.clone(),
                                    help,
                                );
                            }
                        }
                    }

                    for checked_state in &final_checks {
                        if !child_final_ids.contains(checked_state) {
                            let valid: Vec<&str> =
                                child_final_ids.iter().map(String::as_str).collect();
                            let help = starness_ir::did_you_mean(checked_state, valid.iter().copied())
                                .map(|s| format!("did you mean final state `{s}`?"));
                            push_invoke_diag(
                                diagnostics,
                                state_id,
                                format!(
                                    "`statechart_final_state(ev)` checks `{checked_state}`, which is not a `final_state` of child statechart `{}` (valid final states: {})",
                                    child.ir.id,
                                    valid.join(", ")
                                ),
                                inv_span.clone(),
                                help,
                            );
                        }
                    }
                }
            }

            match &node.kind {
                StateKind::Compound { states: c, .. } | StateKind::Parallel { states: c } => {
                    walk_states(c, compiled, diagnostics);
                }
                StateKind::Atomic | StateKind::Final | StateKind::History { .. } => {}
            }
        }
    }
    let mut diagnostics = Vec::new();
    walk_states(&compiled.ir.states, compiled, &mut diagnostics);
    if diagnostics.is_empty() {
        Ok(())
    } else {
        Err(ChartCompileError::IrValidation {
            diagnostics,
            sources: compiled.loaded_sources.clone(),
        })
    }
}

fn find_matching_record_type(
    record_instance: FrozenValue,
    modules: &[FrozenModule],
) -> Option<OwnedFrozenValue> {
    let mut candidates: Vec<OwnedFrozenValue> = Vec::new();
    for m in modules {
        for name in m.names() {
            if let Ok(Some(candidate)) = m.get_option(name.as_str())
                && candidate.value().get_type() == "function"
            {
                candidates.push(candidate);
            }
        }
    }

    Module::with_temp_heap(|temp_module| {
        let rec_val = record_instance.to_value();
        for candidate in candidates {
            // SAFETY: `temp_module.frozen_heap()` holds a reference to `candidate`'s owner heap for `'v`.
            let fn_val =
                unsafe { candidate.owned_frozen_value(temp_module.frozen_heap()) }.to_value();
            if let Ok(compiled_ty) = TypeCompiled::new(fn_val, temp_module.heap())
                && compiled_ty.matches(rec_val)
            {
                return Ok::<Option<OwnedFrozenValue>, starlark::Error>(Some(candidate));
            }
        }
        Ok(None)
    })
    .ok()
    .flatten()
}

/// Builds a synthetic Starlark module that keeps `load(...)` and top-level bindings intact
/// while also placing top-level non-`load`, non-`def` statements inside a synthetic `def`
/// so `AstModule::typecheck` statically validates top-level DSL calls before evaluation.
fn build_top_level_typecheck_source(source: &str) -> Option<String> {
    let mut body_lines: Vec<String> = Vec::new();
    let lines: Vec<&str> = source.lines().collect();
    let mut i = 0;

    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim_start();

        if trimmed.is_empty() || trimmed.starts_with('#') {
            i += 1;
            continue;
        }

        let is_top_level = line.len() == trimmed.len();

        // Skip top-level `load(...)`, `X = record(...)`, and `def ...:` blocks.
        // Starlark's typechecker rejects `ImportedRecord | dict` as a binary op inside `def` bodies.
        if is_top_level && (trimmed.starts_with("load(") || is_top_level_record_def(trimmed)) {
            let mut paren_depth: i32 = 0;
            while i < lines.len() {
                for ch in lines[i].chars() {
                    match ch {
                        '(' => paren_depth += 1,
                        ')' => paren_depth -= 1,
                        _ => {}
                    }
                }
                i += 1;
                if paren_depth <= 0 {
                    break;
                }
            }
            continue;
        }

        if is_top_level && trimmed.starts_with("def ") {
            let mut paren_depth: i32 = 0;
            let mut header_done = false;
            while i < lines.len() {
                let l = lines[i];
                if !header_done {
                    for ch in l.chars() {
                        match ch {
                            '(' => paren_depth += 1,
                            ')' => paren_depth -= 1,
                            _ => {}
                        }
                    }
                    if paren_depth <= 0 && l.trim_end().ends_with(':') {
                        header_done = true;
                    }
                    i += 1;
                } else {
                    let lt = l.trim_start();
                    if lt.is_empty() || lt.starts_with('#') || l.len() > lt.len() {
                        i += 1;
                    } else {
                        break;
                    }
                }
            }
            continue;
        }

        body_lines.push(format!("    {line}"));
        i += 1;
    }

    if body_lines.is_empty() {
        return None;
    }

    let mut out = String::with_capacity(source.len() + body_lines.len() * 8 + 64);
    out.push_str(source);
    out.push_str("\n\ndef __starness_top_level_typecheck__():\n");
    for bl in body_lines {
        out.push_str(&bl);
        out.push('\n');
    }
    Some(out)
}

fn is_top_level_record_def(trimmed: &str) -> bool {
    let Some((lhs, rhs)) = trimmed.split_once('=') else {
        return false;
    };
    let lhs = lhs.trim();
    !lhs.is_empty()
        && lhs.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
        && rhs.trim_start().starts_with("record(")
}
