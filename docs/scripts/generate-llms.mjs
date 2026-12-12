import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const docsRoot = path.resolve(__dirname, "..");
const contentDir = path.join(docsRoot, "src", "content", "docs");
const publicDir = path.join(docsRoot, "public");
const SITE = "https://starness.dev";

const SECTIONS = [
  {
    title: "Getting Started",
    slugs: [
      "getting-started/install",
      "getting-started/quickstart",
      "getting-started/catalogs-and-sharing",
      "getting-started/why-statecharts",
    ],
  },
  {
    title: "Core Language",
    slugs: [
      "core/starlark",
      "core/statecharts",
      "core/types-and-modules",
      "core/secrets",
    ],
  },
  {
    title: "Built-in Modules",
    slugs: [
      "modules/llm",
      "modules/decide",
      "modules/acp",
      "modules/mcp",
      "modules/http",
      "modules/exec",
    ],
  },
  {
    title: "UI & Operations",
    slugs: [
      "operations/ui-view-sheets",
      "operations/serve",
      "operations/cli-and-lsp",
    ],
  },
  {
    title: "Examples & Community",
    slugs: ["examples", "gratitude"],
  },
];

function resolveDocFile(slug) {
  const candidates = [
    path.join(contentDir, `${slug}.mdx`),
    path.join(contentDir, `${slug}.md`),
    path.join(contentDir, slug, "index.mdx"),
    path.join(contentDir, slug, "index.md"),
  ];
  for (const file of candidates) {
    if (fs.existsSync(file)) return file;
  }
  throw new Error(`Missing doc file for slug: ${slug}`);
}

function parseFrontmatter(raw) {
  const match = raw.match(/^---\r?\n([\s\S]*?)\r?\n---\r?\n?([\s\S]*)$/);
  if (!match) return { meta: {}, body: raw };
  const [, fm, body] = match;
  const meta = {};
  for (const line of fm.split(/\r?\n/)) {
    const kv = line.match(/^([a-zA-Z0-9_-]+):\s*(.*)$/);
    if (kv) {
      let val = kv[2].trim();
      if (
        (val.startsWith('"') && val.endsWith('"')) ||
        (val.startsWith("'") && val.endsWith("'"))
      ) {
        val = val.slice(1, -1);
      }
      meta[kv[1]] = val;
    }
  }
  return { meta, body };
}

function stripMdxToMarkdown(body) {
  // Preserve fenced code blocks while stripping MDX JSX wrappers outside them.
  const lines = body.split(/\r?\n/);
  const out = [];
  let inFence = false;
  let fenceIndent = 0;

  for (const line of lines) {
    const trimmed = line.trim();
    if (/^```/.test(trimmed)) {
      if (!inFence) {
        inFence = true;
        fenceIndent = line.length - line.trimStart().length;
        out.push(trimmed);
      } else {
        inFence = false;
        fenceIndent = 0;
        out.push(trimmed);
      }
      continue;
    }

    if (inFence) {
      // Dedent code inside JSX tags like <TabItem>
      const dedented =
        fenceIndent > 0 && line.startsWith(" ".repeat(fenceIndent))
          ? line.slice(fenceIndent)
          : line;
      out.push(dedented);
      continue;
    }

    if (/^import\s+.*from\s+["'].*["'];?$/.test(trimmed)) {
      continue;
    }

    // Convert <TabItem label="Foo"> -> **Foo**
    const tabMatch = trimmed.match(/^<TabItem\s+label="([^"]+)"[^>]*>$/);
    if (tabMatch) {
      out.push(`#### ${tabMatch[1]}`);
      continue;
    }

    // Convert <Card title="Foo" ...> -> ### Foo
    const cardMatch = trimmed.match(/^<Card\s+title="([^"]+)"[^>]*>$/);
    if (cardMatch) {
      out.push(`### ${cardMatch[1]}`);
      continue;
    }

    // Drop bare wrapper tags
    if (/^<\/?(Tabs|TabItem|CardGrid|Card|Steps|Aside|Badge)[^>]*>$/.test(trimmed)) {
      continue;
    }

    // Inline <code>foo</code> -> `foo`
    const cleaned = line
      .replace(/<code>([^<]+)<\/code>/g, "`$1`")
      .replace(/^\s{2,4}(?=\S)/, (m) => (m.length <= 4 ? "" : m));
    out.push(cleaned);
  }

  return out
    .join("\n")
    .replace(/\n{3,}/g, "\n\n")
    .trim();
}

function loadPage(slug) {
  const file = resolveDocFile(slug);
  const raw = fs.readFileSync(file, "utf8");
  const { meta, body } = parseFrontmatter(raw);
  const url = slug === "" ? `${SITE}/` : `${SITE}/${slug}/`;
  return {
    slug,
    url,
    title: meta.title || slug,
    description: meta.description || "",
    markdown: stripMdxToMarkdown(body),
  };
}

fs.mkdirSync(publicDir, { recursive: true });

// 1. Build llms.txt (concise index following llmstxt.org)
const indexLines = [
  "# Starness",
  "",
  "> Code-first, visual state machines for AI agents, harnesses, and workflows. Verified before they run. Visualized by default. Shared as a single file.",
  "",
  "Starness is a Rust runtime and typed Starlark DSL for deterministic control flow around non-deterministic AI: Decision Models (`@starness/decide`), LLMs & native tool loops (`@starness/llm`), Agent Client Protocol coding harnesses (`@starness/acp`), MCP servers (`@starness/mcp`), HTTP (`@starness/http`), CLI commands (`@starness/exec`), OS Keychain secrets (`@starness/secrets`), and optional external UI view-sheets (`*.ui.json`) for Terminal TUI and Web UI.",
  "",
  "## Quick Install",
  "",
  "- Homebrew (macOS / Linux): `brew install starness-dev/tap/starness`",
  "- Shell installer: `curl -fsSL https://starness.dev/install.sh | sh`",
  "- Agent Skill (for coding agents): `npx skills add starness-dev/starness`",
  "- Cargo: `cargo install --git https://github.com/starness-dev/starness starness-cli`",
  "",
  "## Full Context",
  "",
  `- [Complete Documentation (llms-full.txt)](${SITE}/llms-full.txt): All Starness documentation pages concatenated into a single plain-Markdown file`,
  "- [Agent Skill (SKILL.md)](https://raw.githubusercontent.com/starness-dev/starness/main/skills/starness/SKILL.md): Authoring guide for AI coding agents writing `.star` workflows",
  "- [GitHub Repository](https://github.com/starness-dev/starness): Source code, examples, and releases",
  "",
];

const fullChunks = [
  "# Starness — Full Documentation",
  "",
  "> Code-first, visual state machines for AI agents, harnesses, and workflows. Verified before they run. Visualized by default. Shared as a single file.",
  "",
  `Canonical site: ${SITE}`,
  "Repository: https://github.com/starness-dev/starness",
  "Install: `brew install starness-dev/tap/starness` or `curl -fsSL https://starness.dev/install.sh | sh`",
  "Agent Skill: `npx skills add starness-dev/starness`",
  "",
];

for (const section of SECTIONS) {
  indexLines.push(`## ${section.title}`, "");
  for (const slug of section.slugs) {
    const page = loadPage(slug);
    const desc = page.description ? `: ${page.description}` : "";
    indexLines.push(`- [${page.title}](${page.url})${desc}`);

    fullChunks.push(
      "---",
      "",
      `# ${page.title}`,
      "",
      `Source: ${page.url}`,
      "",
      page.markdown,
      "",
    );
  }
  indexLines.push("");
}

// 2. Append Verified Workflow Catalog from ../starness.catalog.json (GEO + discoverability)
const catalogManifestPath = path.resolve(docsRoot, "..", "starness.catalog.json");
let catalogCount = 0;
if (fs.existsSync(catalogManifestPath)) {
  const manifest = JSON.parse(fs.readFileSync(catalogManifestPath, "utf8"));
  const workflows = manifest.workflows ?? [];
  catalogCount = workflows.length;
  if (workflows.length > 0) {
    indexLines.push("## Workflow Catalog", "");
    indexLines.push(
      `- [Browse All Workflows](${SITE}/catalog/): ${workflows.length} statically verified, single-file Starness workflows & multi-agent ACP harnesses (also machine-readable at ${SITE}/starness.catalog.json)`,
    );
    for (const w of workflows) {
      const url = `${SITE}/catalog/${w.category}/${w.slug}/`;
      const mods = (w.inspection?.modules ?? []).join(", ");
      indexLines.push(
        `- [${w.title}](${url}): ${w.description} — Pull: \`starness pull ${w.pull}\` (modules: ${mods || "pure"}; ${w.test_scenarios} tests)`,
      );

      const secrets = (w.inspection?.secrets ?? [])
        .map((s) => `${s.name}${s.optional ? " (optional)" : ""}`)
        .join(", ");
      const ctxKeys = Object.entries(w.inspection?.context_defaults ?? {})
        .slice(0, 10)
        .map(([k, v]) => `\`${k}=${JSON.stringify(v)}\``)
        .join(", ");
      fullChunks.push(
        "---",
        "",
        `# Catalog Workflow: ${w.title}`,
        "",
        `URL: ${url}`,
        `Pull: \`starness pull ${w.pull}\``,
        `Category: ${w.category} | Lines: ${w.lines} | States: ${w.inspection?.state_stats?.total ?? 0} | Verified Offline Tests: ${w.test_scenarios}`,
        `Modules: ${mods || "none"}`,
        `Secrets: ${secrets || "none declared"}`,
        `Tags: ${(w.tags ?? []).join(", ")}`,
        ctxKeys ? `Context defaults: ${ctxKeys}` : "",
        "",
        w.description,
        "",
        w.inspection?.diagram
          ? ["```mermaid", w.inspection.diagram, "```", ""].join("\n")
          : "",
      );
    }
    indexLines.push("");
  }
}

fs.writeFileSync(path.join(publicDir, "llms.txt"), indexLines.join("\n").trimEnd() + "\n");
fs.writeFileSync(path.join(publicDir, "llms-full.txt"), fullChunks.join("\n").trimEnd() + "\n");

console.log(
  `Generated public/llms.txt and public/llms-full.txt (${SECTIONS.reduce((n, s) => n + s.slugs.length, 0)} doc pages + ${catalogCount} catalog workflows)`
);
