use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use indexmap::IndexMap;
use starness_ir::{
    CallableId, ChildChartId, DiagnosticRenderOptions, EffectSpec, IrDiagnostic,
    IrValidationError, MachineDef, NamedTypeSchema, SourceSpan, StateId, StateNodeDef, ToolId,
    TypeShape, format_ir_diagnostics,
};
use dupe::{Dupe, OptionDupedExt};
use starlark::environment::{FrozenModule, Module};
use starlark::eval::{Evaluator, FileLoader};
use starlark::syntax::AstModule;
use starlark::typing::{AstModuleTypecheck, Interface, Ty};
use starlark::values::typing::TypeCompiled;
use starlark::values::{FrozenValue, OwnedFrozenValue, ValueLike};
use thiserror::Error;

use crate::dsl::{builtin_module_globals, chart_dialect, chart_globals};
use crate::eval::{CompiledEvalSuite, FrozenStarlarkEvalSuite};
use crate::inspect::{AstScan, scan_ast_module};
use crate::schema::{TypeRegistry, parse_type_expr, with_active_type_registry};
use crate::stdlib::resolve_builtin_module;
use crate::testing::{CompiledTestSuite, FrozenStarlarkTestSuite, validate_json_against_shape};
use crate::types::{
    AgentToolDataGen, ArtifactMode, FrozenStarlarkMachine, IrValidationReport,
};

/// Compile-time parameter arity for a Starlark callable slot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallableArity {
    One,
    Two,
    OneOrTwo,
}

impl CallableArity {
    pub fn detect(val: starlark::values::Value<'_>) -> Self {
        let Some(spec) = val.parameters_spec() else {
            return Self::OneOrTwo;
        };
        let one = spec.can_fill_with_args(1, &[]);
        let two = spec.can_fill_with_args(2, &[]);
        match (one, two) {
            (true, false) => Self::One,
            (false, true) => Self::Two,
            _ => Self::OneOrTwo,
        }
    }
}

/// Extracts a readable function name from a Starlark callable once at compile time.
pub fn extract_callable_name(val: starlark::values::Value<'_>, fallback: &str) -> String {
    let raw = val.to_str();
    let trimmed = raw
        .trim_start_matches("<function ")
        .trim_start_matches('<')
        .trim_end_matches('>');
    let candidate = trimmed.rsplit('.').next().unwrap_or(trimmed).trim();
    if candidate.is_empty() {
        fallback.to_owned()
    } else {
        candidate.to_owned()
    }
}

/// Frozen Starlark callable bundled with compile-time name and arity metadata.
#[derive(Debug, Clone)]
pub struct CompiledCallable {
    pub func: OwnedFrozenValue,
    pub name: String,
    pub arity: CallableArity,
}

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

/// Compiled, validated statechart paired with thread-safe frozen Starlark callables.
#[derive(Debug, Clone)]
pub struct CompiledChart {
    pub ir: MachineDef,
    /// Unified frozen callable table indexed by [`CallableId`].
    pub callables: Vec<CompiledCallable>,
    /// Pre-validated MCP agent tools indexed by [`ToolId`].
    pub tools: Vec<CompiledAgentTool>,
    /// Statically referenced child statecharts indexed by [`ChildChartId`].
    /// Entries are `None` only for bounded self-recursive slots that defer to `child_charts_by_id`.
    pub child_charts: Vec<Option<Arc<CompiledChart>>>,
    /// Compiled child statecharts indexed by child `ir.id` (for dynamic `invoke_all` + `statechart_spec`).
    pub child_charts_by_id: HashMap<String, Arc<CompiledChart>>,
    pub type_registry: TypeRegistry,
    /// Optional frozen `RecordType` constructor if `machine(context = ...)` used a Starlark `record(...)`.
    pub context_record_type: Option<OwnedFrozenValue>,
    /// Optional frozen `RecordType` constructor if `statechart(input = ...)` declared a typed launch input.
    pub input_record_type: Option<OwnedFrozenValue>,
    /// Optional callable slot (`lambda inp: Ctx(...)`) mapping typed launch input to initial mutable context.
    pub context_init_callable: Option<CallableId>,
    /// Static AST metadata (imported `@starness/*` modules, `secret(...)` sites, capability hints).
    pub ast_scan: AstScan,
    /// Loaded user `.star` source text keyed by module identifier for diagnostic snippets.
    pub loaded_sources: HashMap<String, String>,
}

impl CompiledChart {
    pub fn callable(&self, id: CallableId) -> Option<&CompiledCallable> {
        self.callables.get(id.0)
    }

    pub fn tool(&self, id: ToolId) -> Option<&CompiledAgentTool> {
        self.tools.get(id.0)
    }

    pub fn child_chart(&self, id: ChildChartId, chart_id: &str) -> Option<&Arc<CompiledChart>> {
        self.child_charts
            .get(id.0)
            .and_then(Option::as_ref)
            .or_else(|| self.child_charts_by_id.get(chart_id))
    }
}

/// Structured compiler diagnostic captured directly from `starlark::Error` AST/evaluator
/// spans or [`IrDiagnostic`] values without scraping rendered error text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StarlarkDiagnostic {
    /// Stable diagnostic code (for example `"parse-error"`, `"typecheck-error"`, `"unknown-target"`).
    pub code: &'static str,
    /// Concise error message without ASCII source snippets.
    pub message: String,
    /// Source file path when known from the AST/IR span or fallback.
    pub file: Option<String>,
    /// 1-based line number when a span is attached.
    pub line: Option<usize>,
    /// 1-based column number when a span is attached.
    pub column: Option<usize>,
    /// Optional remediation hint.
    pub help: Option<String>,
}

impl StarlarkDiagnostic {
    fn from_starlark_error(code: &'static str, err: &starlark::Error, help: Option<&str>) -> Self {
        let (file, line, column) = match err.span() {
            Some(span) => {
                let resolved = span.resolve_span();
                (
                    Some(span.filename().to_owned()),
                    Some(resolved.begin.line + 1),
                    Some(resolved.begin.column + 1),
                )
            }
            None => (None, None, None),
        };
        let raw_msg = err.without_diagnostic().to_string();
        let message = raw_msg
            .lines()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or(raw_msg.as_str())
            .to_owned();
        Self {
            code,
            message,
            file,
            line,
            column,
            help: help.map(ToOwned::to_owned),
        }
    }

    fn without_span(
        code: &'static str,
        message: impl Into<String>,
        file: Option<String>,
        help: Option<&str>,
    ) -> Self {
        Self {
            code,
            message: message.into(),
            file,
            line: None,
            column: None,
            help: help.map(ToOwned::to_owned),
        }
    }
}

/// Rendered Starlark error message paired with structured [`StarlarkDiagnostic`] entries.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StarlarkErrorDetail {
    pub rendered: String,
    pub diagnostics: Vec<StarlarkDiagnostic>,
}

impl StarlarkErrorDetail {
    fn from_single_error(code: &'static str, err: starlark::Error) -> Self {
        let diag = StarlarkDiagnostic::from_starlark_error(code, &err, None);
        Self {
            rendered: format!("{err:#}"),
            diagnostics: vec![diag],
        }
    }

    fn from_errors(code: &'static str, errors: Vec<starlark::Error>) -> Self {
        let diagnostics = errors
            .iter()
            .map(|e| StarlarkDiagnostic::from_starlark_error(code, e, None))
            .collect();
        let rendered = errors
            .into_iter()
            .map(|e| format!("{e:#}"))
            .collect::<Vec<_>>()
            .join("\n\n");
        Self {
            rendered,
            diagnostics,
        }
    }

    fn from_message(code: &'static str, message: impl Into<String>) -> Self {
        let msg = message.into();
        let diag = StarlarkDiagnostic::without_span(code, msg.clone(), None, None);
        Self {
            rendered: msg,
            diagnostics: vec![diag],
        }
    }
}

impl fmt::Display for StarlarkErrorDetail {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.rendered)
    }
}

impl Deref for StarlarkErrorDetail {
    type Target = str;

    fn deref(&self) -> &Self::Target {
        &self.rendered
    }
}

impl AsRef<str> for StarlarkErrorDetail {
    fn as_ref(&self) -> &str {
        &self.rendered
    }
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
    Parse(StarlarkErrorDetail),

    #[error("static typecheck failed:\n{0}")]
    Typecheck(StarlarkErrorDetail),

    #[error("evaluation error:\n{0}")]
    Eval(StarlarkErrorDetail),

    #[error("{}", format_ir_diagnostics(.diagnostics, .sources, DiagnosticRenderOptions { color: false }))]
    IrValidation {
        diagnostics: Vec<IrDiagnostic>,
        sources: HashMap<String, String>,
    },

    #[error("freeze error:\n{0}")]
    Freeze(StarlarkErrorDetail),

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
            .map_err(|e| ChartCompileError::Eval(StarlarkErrorDetail::from_message("eval-error", format!("{e:#}"))))?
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

    let globals = if is_builtin_mod {
        builtin_module_globals()
    } else {
        chart_globals()
    };
    let dialect = chart_dialect();

    let ast = AstModule::parse(module_id, source.to_owned(), &dialect)
        .map_err(|e| ChartCompileError::Parse(StarlarkErrorDetail::from_single_error("parse-error", e)))?;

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
        visiting.remove(module_id);
        return Err(ChartCompileError::Typecheck(StarlarkErrorDetail::from_errors(
            "typecheck-error",
            type_errors,
        )));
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
            .map_err(|e| ChartCompileError::Freeze(StarlarkErrorDetail::from_message("freeze-error", format!("{e:?}"))))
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
        Self::Eval(StarlarkErrorDetail::from_single_error("eval-error", err))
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

    /// Returns structured compiler diagnostics with exact AST/evaluator/IR spans when present.
    pub fn structured_diagnostics(&self, fallback_file: &str) -> Vec<StarlarkDiagnostic> {
        let attach_fallback = |mut d: StarlarkDiagnostic| {
            if d.file.is_none() {
                d.file = Some(fallback_file.to_owned());
            }
            d
        };
        match self {
            Self::IrValidation { diagnostics, .. } => diagnostics
                .iter()
                .map(|diag| {
                    let (file, line, column) = match &diag.span {
                        Some(span) => (
                            Some(span.file.clone()),
                            Some(span.line as usize),
                            Some(span.col as usize),
                        ),
                        None => (Some(fallback_file.to_owned()), None, None),
                    };
                    StarlarkDiagnostic {
                        code: diag.code(),
                        message: diag.error.to_string(),
                        file,
                        line,
                        column,
                        help: diag.help.clone(),
                    }
                })
                .collect(),
            Self::Parse(detail) | Self::Typecheck(detail) | Self::Eval(detail) | Self::Freeze(detail) => {
                detail
                    .diagnostics
                    .iter()
                    .cloned()
                    .map(attach_fallback)
                    .collect()
            }
            Self::Io { path, source } => vec![StarlarkDiagnostic::without_span(
                "io-error",
                format!("failed to read `{path}`: {source}"),
                Some(fallback_file.to_owned()),
                None,
            )],
            Self::LoadCycle(module) => vec![StarlarkDiagnostic::without_span(
                "load-cycle",
                format!("cyclic `load()` dependency detected involving `{module}`"),
                Some(fallback_file.to_owned()),
                Some("break the circular `load(...)` dependency between modules"),
            )],
            Self::MissingExport { module, symbol } => vec![StarlarkDiagnostic::without_span(
                "missing-export",
                format!("module `{module}` does not export `{symbol}`"),
                Some(fallback_file.to_owned()),
                Some("check the `--export` symbol name or define the variable at top level"),
            )],
            Self::NoStateChartExport { module } => vec![StarlarkDiagnostic::without_span(
                "no-statechart-export",
                format!("module `{module}` does not export any `StateChart`"),
                Some(fallback_file.to_owned()),
                Some("export a `statechart(...)` or `machine(...)` value at module scope"),
            )],
            Self::AmbiguousExport { module, candidates } => vec![StarlarkDiagnostic::without_span(
                "ambiguous-export",
                format!(
                    "module `{module}` exports multiple `StateChart` values ({})",
                    candidates.join(", ")
                ),
                Some(fallback_file.to_owned()),
                Some("pass `--export <name>` to select one export"),
            )],
            Self::InvalidExportType {
                module,
                symbol,
                actual,
            } => vec![StarlarkDiagnostic::without_span(
                "invalid-export-type",
                format!("export `{symbol}` in `{module}` has type `{actual}`, expected `StateChart`"),
                Some(fallback_file.to_owned()),
                None,
            )],
            Self::NoTestSuiteExport { module } => vec![StarlarkDiagnostic::without_span(
                "no-test-suite-export",
                format!("module `{module}` does not export any `TestSuite`"),
                Some(fallback_file.to_owned()),
                None,
            )],
            Self::AmbiguousTestSuiteExport { module, candidates } => {
                vec![StarlarkDiagnostic::without_span(
                    "ambiguous-test-suite-export",
                    format!(
                        "module `{module}` exports multiple `TestSuite` values ({})",
                        candidates.join(", ")
                    ),
                    Some(fallback_file.to_owned()),
                    Some("pass `--export <name>` to select one test suite"),
                )]
            }
            Self::NoEvalSuiteExport { module } => vec![StarlarkDiagnostic::without_span(
                "no-eval-suite-export",
                format!("module `{module}` does not export any `EvalSuite`"),
                Some(fallback_file.to_owned()),
                None,
            )],
            Self::AmbiguousEvalSuiteExport { module, candidates } => {
                vec![StarlarkDiagnostic::without_span(
                    "ambiguous-eval-suite-export",
                    format!(
                        "module `{module}` exports multiple `EvalSuite` values ({})",
                        candidates.join(", ")
                    ),
                    Some(fallback_file.to_owned()),
                    Some("pass `--export <name>` to select one eval suite"),
                )]
            }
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
                .map_err(|e| ChartCompileError::Eval(StarlarkErrorDetail::from_message("eval-error", format!("{e:#}"))))?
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
                .map_err(|e| ChartCompileError::Eval(StarlarkErrorDetail::from_message("eval-error", format!("{e:#}"))))?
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
        .ok_or_else(|| {
            ChartCompileError::Eval(StarlarkErrorDetail::from_message(
                "eval-error",
                "TestSuite machine is not a FrozenStarlarkMachine",
            ))
        })?;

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
                .map_err(|e| ChartCompileError::Eval(StarlarkErrorDetail::from_message("eval-error", format!("{e:#}"))))?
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
            ChartCompileError::Eval(StarlarkErrorDetail::from_message(
                "eval-error",
                "EvalSuite machine is not a FrozenStarlarkMachine",
            ))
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

    let mut callables = Vec::with_capacity(machine.callable_slots.len());
    for (slot, frozen_fn) in machine.callable_slots.iter().copied().enumerate() {
        let fallback = format!("__starlark_callable_{slot}");
        let val = frozen_fn.to_value();
        let name = extract_callable_name(val, &fallback);
        let arity = CallableArity::detect(val);
        // SAFETY: `frozen_fn` was frozen into `heap` (or a transitive dependency kept alive by `heap`).
        let func = unsafe { OwnedFrozenValue::new(heap.dupe(), frozen_fn) };
        callables.push(CompiledCallable { func, name, arity });
    }

    let type_registry = TypeRegistry::from_frozen_modules(loaded_modules);

    let mut tools = Vec::with_capacity(machine.tool_slots.len());
    for frozen_tool in &machine.tool_slots {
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
        tools.push(compiled_tool);
    }

    let input_record_type = machine
        .input_record_type
        .map(|fv| unsafe { OwnedFrozenValue::new(heap.dupe(), fv) });
    let context_init_callable = machine.context_init_slot;

    let context_record_type = machine
        .initial_record_context
        .and_then(|initial_rec| find_matching_record_type(initial_rec, loaded_modules))
        .or_else(|| {
            context_init_callable?;
            let ctor_name = ast_scan.statechart_context_ctors.get(&machine.ir.0.id)?;
            let resolved_name = ast_scan.fn_return_ctors.get(ctor_name).unwrap_or(ctor_name);
            find_record_type_by_name(resolved_name, loaded_modules)
        });

    let mut ir = machine.ir.0.clone();
    ir.schema.types = type_registry.shapes.clone();
    ir.schema.input = input_record_type
        .as_ref()
        .and_then(|ctor| resolve_record_type_from_ctor_value(ctor.value(), &type_registry));
    ir.schema.context = context_record_type
        .as_ref()
        .and_then(|ctor| resolve_record_type_from_ctor_value(ctor.value(), &type_registry));
    ir.schema.events = ir.collect_event_defs();
    for (ev_name, frozen_ctor_opt) in &machine.event_payload_types {
        if !ir.schema.events.contains_key(ev_name) {
            let valid: Vec<&str> = ir.schema.events.keys().map(String::as_str).collect();
            return Err(ChartCompileError::Eval(StarlarkErrorDetail::from_message(
                "eval-error",
                format!(
                    "event `{ev_name}` declared in `statechart(events = ...)` is never handled by any `on` transition in `{}` (handled events: {})",
                    ir.id,
                    if valid.is_empty() {
                        "none".to_owned()
                    } else {
                        valid.join(", ")
                    }
                ),
            )));
        }
        if let Some(frozen_ctor) = frozen_ctor_opt
            && let Some(schema) =
                resolve_record_type_from_ctor_value(frozen_ctor.to_value(), &type_registry)
            && let Some(ev_def) = ir.schema.events.get_mut(ev_name)
        {
            ev_def.payload_schema = Some(schema);
        }
    }
    ir.schema.final_outputs =
        resolve_final_output_schemas(machine, loaded_modules, &type_registry, &ast_scan);

    // Collect which child chart slots have an explicit `max_depth` bound on their invoke site.
    let bounded_slots = collect_max_depth_bounded_slots(&ir.states);

    // Recursively compile statically referenced child statecharts with cycle detection.
    let mut child_charts: Vec<Option<Arc<CompiledChart>>> =
        Vec::with_capacity(machine.child_chart_slots.len());
    let mut child_charts_by_id: HashMap<String, Arc<CompiledChart>> = HashMap::new();
    for (slot, frozen_child_val) in machine.child_chart_slots.iter().copied().enumerate() {
        let chart_slot_id = ChildChartId(slot);
        let child_machine = frozen_child_val
            .to_value()
            .downcast_ref::<FrozenStarlarkMachine>()
            .ok_or_else(|| {
                ChartCompileError::Eval(StarlarkErrorDetail::from_message(
                    "eval-error",
                    format!(
                        "child statechart slot `{chart_slot_id}` is not a FrozenStarlarkMachine"
                    ),
                ))
            })?;
        let child_id = child_machine.ir.0.id.clone();
        if let Some(pos) = visiting.iter().position(|id| id == &child_id) {
            if !bounded_slots.contains(&chart_slot_id) {
                let mut cycle = visiting[pos..].to_vec();
                cycle.push(child_id);
                visiting.pop();
                let span = find_statechart_slot_span(&machine.ir.0.states, chart_slot_id)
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
            // Bounded recursive reference: preserve index alignment with `None`.
            child_charts.push(None);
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
        child_charts.push(Some(Arc::clone(&compiled_child)));
        child_charts_by_id.entry(child_id).or_insert(compiled_child);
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
                        && !child_charts_by_id.contains_key(&loaded_id)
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
                        child_charts_by_id.insert(loaded_id, compiled_child);
                    }
                }
            }
        }
    }

    visiting.pop();

    let compiled = CompiledChart {
        ir,
        callables,
        tools,
        child_charts,
        child_charts_by_id,
        type_registry,
        context_record_type,
        input_record_type,
        context_init_callable,
        ast_scan,
        loaded_sources: loaded_sources.clone(),
    };

    // Statically validate all `invoke_statechart(...)` call sites against their child schemas.
    validate_statechart_invokes(&compiled)?;

    Ok(compiled)
}

fn collect_max_depth_bounded_slots(
    states: &IndexMap<StateId, StateNodeDef>,
) -> HashSet<ChildChartId> {
    let mut bounded = HashSet::new();
    fn walk(states: &IndexMap<StateId, StateNodeDef>, bounded: &mut HashSet<ChildChartId>) {
        for node in states.values() {
            for inv in node.invoke() {
                if let EffectSpec::Statechart {
                    chart,
                    max_depth: Some(_),
                    ..
                } = &inv.effect
                {
                    bounded.insert(*chart);
                }
            }
            if let Some(c) = node.children() {
                walk(c, bounded);
            }
        }
    }
    walk(states, &mut bounded);
    bounded
}

fn resolve_record_type_by_name(
    name: &str,
    type_registry: &TypeRegistry,
) -> Option<NamedTypeSchema> {
    let shape = type_registry.shapes.get(name)?.clone();
    let json_schema = shape.to_json_schema(&type_registry.shapes);
    Some(NamedTypeSchema {
        name: name.to_owned(),
        shape,
        json_schema,
    })
}

fn resolve_record_type_from_ctor_value(
    ctor_val: starlark::values::Value<'_>,
    type_registry: &TypeRegistry,
) -> Option<NamedTypeSchema> {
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
    let name = type_registry
        .shapes
        .iter()
        .find_map(|(k, v)| (v == &shape).then(|| k.clone()))
        .unwrap_or(short_name);
    let json_schema = shape.to_json_schema(&type_registry.shapes);
    Some(NamedTypeSchema {
        name,
        shape,
        json_schema,
    })
}

fn resolve_final_output_schemas(
    machine: &FrozenStarlarkMachine,
    loaded_modules: &[FrozenModule],
    type_registry: &TypeRegistry,
    ast_scan: &AstScan,
) -> BTreeMap<StateId, NamedTypeSchema> {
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

fn find_statechart_slot_span(
    states: &IndexMap<StateId, StateNodeDef>,
    target: ChildChartId,
) -> Option<SourceSpan> {
    for node in states.values() {
        for inv in node.invoke() {
            if let EffectSpec::Statechart { chart, .. } = &inv.effect
                && *chart == target
            {
                return inv.span.clone().or_else(|| node.span.clone());
            }
        }
        if let Some(c) = node.children()
            && let Some(found) = find_statechart_slot_span(c, target)
        {
            return Some(found);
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
            for inv in node.invoke() {
                let EffectSpec::Statechart {
                    chart,
                    chart_id,
                    input,
                    ..
                } = &inv.effect
                else {
                    continue;
                };
                let inv_span = inv.span.clone().or_else(|| node.span.clone());
                let Some(child) = compiled.child_chart(*chart, chart_id) else {
                    continue;
                };

                // 1. Validate static `input` against child's typed `input` schema (or legacy `context` Record schema).
                let expected_input_schema = child
                    .ir
                    .schema
                    .input
                    .as_ref()
                    .or(child.ir.schema.context.as_ref());
                let input_kind_label = if child.ir.schema.input.is_some() {
                    "input"
                } else {
                    "context"
                };
                if let Some(NamedTypeSchema {
                    name: ctx_rec_name,
                    shape: TypeShape::Record(fields),
                    ..
                }) = expected_input_schema
                    && let Some(raw_input) = input.as_literal()
                    && !raw_input.is_null()
                {
                    {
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
                    .ir
                    .schema
                    .final_outputs
                    .values()
                    .map(|o| o.name.clone())
                    .collect();

                for hint in matching_hints {
                    // Check dynamic input constructor / dict keys if child has a typed input or context Record.
                    if let Some(NamedTypeSchema {
                        name: ctx_rec_name,
                        shape: TypeShape::Record(fields),
                        ..
                    }) = expected_input_schema
                    {
                        if let Some(ctor_or_fn) = &hint.input_ctor {
                            let resolved_ctor = compiled
                                .ast_scan
                                .fn_return_ctors
                                .get(ctor_or_fn)
                                .unwrap_or(ctor_or_fn);
                            if compiled.type_registry.shapes.contains_key(resolved_ctor)
                                && resolved_ctor != ctx_rec_name
                            {
                                push_invoke_diag(
                                    diagnostics,
                                    state_id,
                                    format!(
                                        "`input` produces `{resolved_ctor}`, but child statechart `{}` expects {input_kind_label} record `{ctx_rec_name}`",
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

            if let Some(c) = node.children() {
                walk_states(c, compiled, diagnostics);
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

fn find_record_type_by_name(name: &str, modules: &[FrozenModule]) -> Option<OwnedFrozenValue> {
    for m in modules {
        if let Ok(Some(owned)) = m.get_option(name)
            && owned.value().to_string().starts_with("record(")
        {
            return Some(owned);
        }
    }
    None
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
