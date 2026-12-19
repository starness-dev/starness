use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::{Value, json};
use starness_starlark::{compile_starlark_file, inspect_compiled_chart};

#[derive(Debug, Deserialize)]
struct CatalogManifest {
    #[serde(default)]
    workflows: Vec<Value>,
}

#[derive(Debug, Deserialize)]
struct CatalogWorkflow {
    #[serde(default)]
    id: String,
    #[serde(default)]
    category: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    pull: String,
    #[serde(default)]
    lines: u64,
    #[serde(default)]
    test_scenarios: u64,
    #[serde(default)]
    tags: Vec<String>,
}

impl CatalogWorkflow {
    fn matches_search(&self, needle_lower: &str) -> bool {
        self.id.to_lowercase().contains(needle_lower)
            || self.title.to_lowercase().contains(needle_lower)
            || self.description.to_lowercase().contains(needle_lower)
            || self
                .tags
                .iter()
                .any(|tag| tag.to_lowercase().contains(needle_lower))
    }
}

// Pairs typed metadata with raw JSON instead of #[serde(flatten)] because starlark 0.14 enables serde_json/arbitrary_precision (serde-rs/json#505).
fn filter_catalog_workflows(
    manifest: CatalogManifest,
    category_filter: Option<&str>,
    search_filter: Option<&str>,
) -> Result<Vec<(CatalogWorkflow, Value)>> {
    let cat_q = category_filter.map(str::to_lowercase);
    let search_q = search_filter.map(str::to_lowercase);

    let mut filtered = Vec::new();
    for raw in manifest.workflows {
        let meta: CatalogWorkflow = serde_json::from_value(raw.clone())
            .context("invalid workflow entry in `starness.catalog.json`")?;
        if let Some(ref c) = cat_q
            && meta.category.to_lowercase() != *c
        {
            continue;
        }
        if let Some(ref q) = search_q
            && !meta.matches_search(q)
        {
            continue;
        }
        filtered.push((meta, raw));
    }
    Ok(filtered)
}

pub const DEFAULT_CATALOG_REPO: &str = "github.com/starness-dev/starness";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedGitTarget {
    /// Clone URL passed to `git` (e.g. `https://github.com/owner/repo.git` or `file:///...`).
    pub clone_url: String,
    /// Human-readable canonical repo prefix (e.g. `github.com/owner/repo`).
    pub display_repo: String,
    /// Optional repo-relative workflow path without `.star` extension (e.g. `catalog/acp/pr-specialist-review`).
    pub subpath: Option<String>,
    /// Optional git ref (branch, tag, or commit SHA).
    pub git_ref: Option<String>,
}

/// Parses a Go-style workflow or repo target:
/// - `github.com/<owner>/<repo>/<path>[@ref]`
/// - `github.com/<owner>/<repo>[@ref]`
/// - `https://<host>/<owner>/<repo>/<path>[@ref]`
/// - `file://<abs-repo-path>[#<subpath>][@ref]` (for local Git repos & tests)
pub fn parse_git_target(raw: &str) -> Result<ParsedGitTarget> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("pull target must not be empty");
    }

    // Split optional `@<ref>` from the end (ignoring any `@` in user@host before the first `/`).
    let (without_ref, git_ref) = if let Some((head, tail)) = trimmed.rsplit_once('@') {
        if !tail.is_empty() && !tail.contains('/') && !tail.contains(':') {
            (head, Some(tail.to_owned()))
        } else {
            (trimmed, None)
        }
    } else {
        (trimmed, None)
    };

    if let Some(rest) = without_ref.strip_prefix("file://") {
        let (repo_path, sub) = match rest.split_once('#') {
            Some((r, s)) => (r, normalize_subpath(s)),
            None => (rest, None),
        };
        if repo_path.is_empty() {
            bail!("invalid file:// target `{raw}`: missing repository path");
        }
        return Ok(ParsedGitTarget {
            clone_url: format!("file://{repo_path}"),
            display_repo: format!("file://{repo_path}"),
            subpath: sub,
            git_ref,
        });
    }

    let stripped = without_ref
        .strip_prefix("https://")
        .or_else(|| without_ref.strip_prefix("http://"))
        .unwrap_or(without_ref);

    let parts: Vec<&str> = stripped.split('/').filter(|s| !s.is_empty()).collect();
    if parts.len() < 3 {
        bail!(
            "invalid target `{raw}`: expected `<host>/<owner>/<repo>[/<path>][@ref]`, e.g. `github.com/starness-dev/starness/catalog/acp/pr-specialist-review`"
        );
    }

    let host = parts[0];
    if !host.contains('.') && host != "localhost" {
        bail!(
            "invalid host `{host}` in `{raw}`: pass a full Git URL like `github.com/starness-dev/starness/catalog/acp/pr-specialist-review`"
        );
    }
    let owner = parts[1];
    let repo = parts[2].strip_suffix(".git").unwrap_or(parts[2]);

    let subpath = if parts.len() > 3 {
        normalize_subpath(&parts[3..].join("/"))
    } else {
        None
    };

    Ok(ParsedGitTarget {
        clone_url: format!("https://{host}/{owner}/{repo}.git"),
        display_repo: format!("{host}/{owner}/{repo}"),
        subpath,
        git_ref,
    })
}

fn normalize_subpath(raw: &str) -> Option<String> {
    let cleaned = raw.trim().trim_matches('/');
    if cleaned.is_empty() {
        return None;
    }
    let without_ext = cleaned.strip_suffix(".star").unwrap_or(cleaned);
    if without_ext.is_empty() {
        return None;
    }
    Some(without_ext.to_owned())
}

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(prefix: &str) -> Result<Self> {
        let uniq = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("{prefix}_{}_{}", std::process::id(), uniq));
        std::fs::create_dir_all(&path)
            .with_context(|| format!("failed to create temp dir {}", path.display()))?;
        Ok(Self(path))
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn run_git(cwd: Option<&Path>, args: &[&str]) -> Result<String> {
    let mut cmd = Command::new("git");
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    cmd.args(args);
    let out = cmd
        .output()
        .with_context(|| format!("failed to execute `git {}` (is `git` installed?)", args.join(" ")))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_owned();
        let stdout = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        let detail = if !stderr.is_empty() { stderr } else { stdout };
        bail!("`git {}` failed: {detail}", args.join(" "));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Performs a shallow sparse checkout of `paths` from `clone_url` at optional `git_ref`.
fn sparse_checkout(clone_url: &str, git_ref: Option<&str>, paths: &[String]) -> Result<TempDirGuard> {
    let tmp = TempDirGuard::new("starness_pull")?;
    let repo_dir = tmp.path();

    run_git(Some(repo_dir), &["init", "-q"])?;
    run_git(Some(repo_dir), &["remote", "add", "origin", clone_url])?;
    run_git(Some(repo_dir), &["sparse-checkout", "init", "--no-cone"])?;

    let mut sparse_args = vec!["sparse-checkout", "set", "--no-cone"];
    let path_refs: Vec<&str> = paths.iter().map(String::as_str).collect();
    sparse_args.extend(path_refs);
    run_git(Some(repo_dir), &sparse_args)?;

    let fetch_ref = git_ref.unwrap_or("HEAD");
    // Try partial blobless shallow fetch first; fall back to plain shallow fetch if server/local repo doesn't support `--filter`.
    let partial = run_git(
        Some(repo_dir),
        &["fetch", "-q", "--depth", "1", "--filter=blob:none", "origin", fetch_ref],
    );
    if partial.is_err() {
        run_git(Some(repo_dir), &["fetch", "-q", "--depth", "1", "origin", fetch_ref])?;
    }
    run_git(Some(repo_dir), &["checkout", "-q", "FETCH_HEAD"])?;

    Ok(tmp)
}

pub struct PullOptions {
    pub target: Option<String>,
    pub list: bool,
    pub category: Option<String>,
    pub search: Option<String>,
    pub dir: Option<PathBuf>,
    pub minimal: bool,
    pub force: bool,
    pub json: bool,
}

pub fn run_pull(opts: PullOptions) -> ExitCode {
    match run_pull_inner(opts) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("error: {err:#}");
            ExitCode::from(1)
        }
    }
}

fn run_pull_inner(opts: PullOptions) -> Result<()> {
    if opts.list || opts.target.is_none() {
        let repo_target = opts
            .target
            .as_deref()
            .unwrap_or(DEFAULT_CATALOG_REPO);
        return run_pull_list(repo_target, opts.category.as_deref(), opts.search.as_deref(), opts.json);
    }

    let raw_target = opts.target.as_deref().unwrap();
    let parsed = parse_git_target(raw_target)?;
    let Some(subpath) = parsed.subpath.as_deref() else {
        // User passed a bare repo URL without a workflow subpath -> list its catalog!
        return run_pull_list(raw_target, opts.category.as_deref(), opts.search.as_deref(), opts.json);
    };

    let slug = Path::new(subpath)
        .file_name()
        .and_then(|s| s.to_str())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("could not determine workflow slug from `{subpath}`"))?;

    let star_rel = format!("{subpath}.star");
    let ui_rel = format!("{subpath}.ui.json");
    let test_rel = format!("{subpath}_test.star");
    let md_rel = format!("{subpath}.md");

    let mut checkout_paths = vec![star_rel.clone()];
    if !opts.minimal {
        checkout_paths.push(ui_rel.clone());
        checkout_paths.push(test_rel.clone());
        checkout_paths.push(md_rel.clone());
    }

    let tmp = sparse_checkout(&parsed.clone_url, parsed.git_ref.as_deref(), &checkout_paths)?;
    let src_star = tmp.path().join(&star_rel);
    if !src_star.is_file() {
        bail!(
            "workflow `{star_rel}` not found in `{}`{}",
            parsed.display_repo,
            parsed.git_ref.as_deref().map(|r| format!("@{r}")).unwrap_or_default()
        );
    }

    let dest_dir = opts.dir.unwrap_or_else(|| PathBuf::from(slug));
    let mut to_copy: Vec<(PathBuf, PathBuf, &'static str)> = vec![(
        src_star,
        dest_dir.join(format!("{slug}.star")),
        "chart",
    )];

    if !opts.minimal {
        for (rel, dest_name, role) in [
            (&ui_rel, format!("{slug}.ui.json"), "ui"),
            (&test_rel, format!("{slug}_test.star"), "test"),
            (&md_rel, format!("{slug}.md"), "readme"),
        ] {
            let src = tmp.path().join(rel);
            if src.is_file() {
                to_copy.push((src, dest_dir.join(dest_name), role));
            }
        }
    }

    // Check overwrite protection before writing any file.
    if !opts.force {
        for (_, dst, _) in &to_copy {
            if dst.exists() {
                bail!(
                    "destination `{}` already exists (pass `--force` to overwrite or `--dir <path>` to choose another directory)",
                    dst.display()
                );
            }
        }
    }

    std::fs::create_dir_all(&dest_dir)
        .with_context(|| format!("failed to create directory `{}`", dest_dir.display()))?;

    let mut copied_files = Vec::new();
    let mut dest_star = PathBuf::new();
    let mut dest_ui: Option<PathBuf> = None;
    let mut dest_test: Option<PathBuf> = None;

    for (src, dst, role) in &to_copy {
        std::fs::copy(src, dst)
            .with_context(|| format!("failed to copy `{}` to `{}`", src.display(), dst.display()))?;
        if *role == "chart" {
            dest_star = dst.clone();
        } else if *role == "ui" {
            dest_ui = Some(dst.clone());
        } else if *role == "test" {
            dest_test = Some(dst.clone());
        }
        copied_files.push(json!({
            "role": role,
            "path": dst.to_string_lossy(),
        }));
    }

    // Run local static inspection (zero I/O) on the pulled `.star` file.
    let compiled = compile_starlark_file(&dest_star, None)
        .with_context(|| format!("pulled workflow `{}` failed static check", dest_star.display()))?;
    let inspection = inspect_compiled_chart(&compiled);

    if opts.json {
        let payload = json!({
            "source": raw_target,
            "dest_dir": dest_dir.to_string_lossy(),
            "files": copied_files,
            "inspection": inspection,
        });
        println!("{}", serde_json::to_string_pretty(&payload)?);
        return Ok(());
    }

    let line_count = std::fs::read_to_string(&dest_star)
        .map(|s| s.lines().count())
        .unwrap_or(0);

    println!("Pulled `{}` -> {}/", raw_target, dest_dir.display());
    for (_, dst, role) in &to_copy {
        if *role == "chart" {
            println!("  {} ({line_count} lines)", dst.display());
        } else {
            println!("  {}", dst.display());
        }
    }

    println!("\nStatic inspection (zero I/O):");
    let mods = if inspection.modules.is_empty() {
        "(none)".to_owned()
    } else {
        inspection.modules.join(", ")
    };
    println!("  Machine:  {} ({} states)", inspection.id, inspection.states.total);
    println!("  Modules:  {mods}");
    if !inspection.secrets.is_empty() {
        let sec_list: Vec<String> = inspection
            .secrets
            .iter()
            .map(|s| {
                if s.optional {
                    format!("{} (optional)", s.name)
                } else {
                    s.name.clone()
                }
            })
            .collect();
        println!("  Secrets:  {}", sec_list.join(", "));
    }
    if let Some(obj) = inspection.context_defaults.as_object()
        && !obj.is_empty()
    {
        let keys: Vec<&str> = obj.keys().map(String::as_str).take(6).collect();
        let suffix = if obj.len() > 6 {
            format!(" (+{} more)", obj.len() - 6)
        } else {
            String::new()
        };
        println!("  Context:  {}{}", keys.join(", "), suffix);
    }

    println!("\nNext steps:");
    if let Some(test_path) = dest_test {
        println!("  starness test {}", test_path.display());
    }
    if let Some(ui_path) = dest_ui {
        println!(
            "  starness run -i {} --ui {}",
            dest_star.display(),
            ui_path.display()
        );
    } else {
        println!("  starness run {}", dest_star.display());
    }

    Ok(())
}

fn run_pull_list(
    repo_target: &str,
    category_filter: Option<&str>,
    search_filter: Option<&str>,
    as_json: bool,
) -> Result<()> {
    let parsed = parse_git_target(repo_target)?;
    let tmp = sparse_checkout(
        &parsed.clone_url,
        parsed.git_ref.as_deref(),
        &["starness.catalog.json".to_owned()],
    )?;
    let manifest_path = tmp.path().join("starness.catalog.json");
    if !manifest_path.is_file() {
        bail!(
            "`starness.catalog.json` not found in `{}` (you can still pull individual `.star` files directly by path)",
            parsed.display_repo
        );
    }

    let raw = std::fs::read_to_string(&manifest_path)?;
    let manifest: CatalogManifest = serde_json::from_str(&raw)
        .with_context(|| format!("failed to parse `starness.catalog.json` from `{}`", parsed.display_repo))?;

    let filtered = filter_catalog_workflows(manifest, category_filter, search_filter)?;

    if as_json {
        let raw_entries: Vec<&Value> = filtered.iter().map(|(_, raw)| raw).collect();
        println!("{}", serde_json::to_string_pretty(&raw_entries)?);
        return Ok(());
    }

    if filtered.is_empty() {
        println!("No workflows matched in `{}`.", parsed.display_repo);
        return Ok(());
    }

    println!("Catalog `{}` ({} workflows):\n", parsed.display_repo, filtered.len());
    for (w, _) in &filtered {
        println!(
            "  {:<42} {} ({} lines, {} tests)",
            w.id, w.title, w.lines, w.test_scenarios
        );
        if !w.pull.is_empty() {
            println!("    starness pull {}", w.pull);
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_github_and_file_targets() {
        let p = parse_git_target("github.com/starness-dev/starness/catalog/acp/pr-specialist-review@v0.2.0")
            .unwrap();
        assert_eq!(p.clone_url, "https://github.com/starness-dev/starness.git");
        assert_eq!(p.display_repo, "github.com/starness-dev/starness");
        assert_eq!(p.subpath.as_deref(), Some("catalog/acp/pr-specialist-review"));
        assert_eq!(p.git_ref.as_deref(), Some("v0.2.0"));

        let with_ext = parse_git_target("https://github.com/acme/flows/ops/triage.star").unwrap();
        assert_eq!(with_ext.clone_url, "https://github.com/acme/flows.git");
        assert_eq!(with_ext.subpath.as_deref(), Some("ops/triage"));
        assert_eq!(with_ext.git_ref, None);

        let bare = parse_git_target("github.com/starness-dev/starness").unwrap();
        assert_eq!(bare.subpath, None);

        let local = parse_git_target("file:///tmp/repo#catalog/demo@main").unwrap();
        assert_eq!(local.clone_url, "file:///tmp/repo");
        assert_eq!(local.subpath.as_deref(), Some("catalog/demo"));
        assert_eq!(local.git_ref.as_deref(), Some("main"));
    }

    #[test]
    fn parses_real_catalog_manifest_and_filters_tags_without_json_punctuation() {
        let manifest_json = include_str!("../../../starness.catalog.json");
        let manifest: CatalogManifest =
            serde_json::from_str(manifest_json).expect("real starness.catalog.json should parse");
        let total = manifest.workflows.len();
        assert!(total > 0);

        let all = filter_catalog_workflows(
            serde_json::from_str(manifest_json).unwrap(),
            None,
            None,
        )
        .expect("all workflows should deserialize into CatalogWorkflow");
        assert_eq!(all.len(), total);
        assert!(all[0].1.get("inspection").is_some(), "raw JSON fields must be preserved");

        let by_cat = filter_catalog_workflows(
            serde_json::from_str(manifest_json).unwrap(),
            Some("ACP"),
            None,
        )
        .unwrap();
        assert!(!by_cat.is_empty());
        assert!(by_cat.iter().all(|(w, _)| w.category.eq_ignore_ascii_case("acp")));

        let by_tag = filter_catalog_workflows(
            serde_json::from_str(manifest_json).unwrap(),
            Some("acp"),
            Some("parallel"),
        )
        .unwrap();
        assert!(!by_tag.is_empty());

        for noise in ["[\"", "\",\"", "\"]"] {
            let hits = filter_catalog_workflows(
                serde_json::from_str(manifest_json).unwrap(),
                None,
                Some(noise),
            )
            .unwrap();
            assert!(
                hits.is_empty(),
                "search `{noise}` must not match JSON array punctuation"
            );
        }
    }
}
