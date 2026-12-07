import fs from "node:fs";
import path from "node:path";

export interface CatalogFileEntry {
  path: string;
  role: "chart" | "ui" | "test" | "readme";
  sha256: string;
}

export interface SecretRequirement {
  name: string;
  source?: string;
  optional?: boolean;
}

export interface CapabilityInfo {
  module?: string;
  kind?: string;
  detail?: string;
}

export interface StateStats {
  total?: number;
  atomic?: number;
  compound?: number;
  parallel?: number;
  final_states?: number;
  history?: number;
}

export interface CatalogInspection {
  machine_id: string;
  initial?: string;
  modules: string[];
  capabilities: CapabilityInfo[];
  secrets: SecretRequirement[];
  context_schema: Record<string, any>;
  context_defaults: Record<string, any>;
  external_events: string[];
  has_human_in_the_loop: boolean;
  state_stats: StateStats;
  diagram: string;
}

export interface CatalogWorkflow {
  id: string;
  slug: string;
  category: string;
  title: string;
  description: string;
  pull: string;
  lines: number;
  tags: string[];
  test_scenarios: number;
  files: CatalogFileEntry[];
  inspection: CatalogInspection;
}

export interface CatalogManifest {
  schema_version: number;
  repo: string;
  ref: string;
  workflows: CatalogWorkflow[];
}

export interface LoadedWorkflowFile extends CatalogFileEntry {
  filename: string;
  content: string;
  lang: "python" | "json" | "markdown";
}

const REPO_ROOT = path.resolve(process.cwd(), "..");
const MANIFEST_PATH = path.join(REPO_ROOT, "starness.json");

export function loadCatalog(): CatalogManifest {
  const raw = fs.readFileSync(MANIFEST_PATH, "utf8");
  return JSON.parse(raw) as CatalogManifest;
}

export function loadWorkflowFiles(workflow: CatalogWorkflow): LoadedWorkflowFile[] {
  return workflow.files
    .map((f) => {
      const abs = path.join(REPO_ROOT, f.path);
      if (!fs.existsSync(abs)) return null;
      const content = fs.readFileSync(abs, "utf8");
      const filename = path.basename(f.path);
      const lang: "python" | "json" | "markdown" =
        f.role === "ui" ? "json" : f.role === "readme" ? "markdown" : "python";
      return { ...f, filename, content, lang };
    })
    .filter((x): x is LoadedWorkflowFile => x !== null);
}

export const CATEGORY_LABELS: Record<string, string> = {
  acp: "ACP Meta-Harnesses",
  analytics: "Analytics",
  content: "Content",
  data: "Data & SQL",
  finance: "Finance",
  knowledge: "Knowledge & RAG",
  marketing: "Marketing",
  media: "Media",
  ops: "Ops & Inbox",
  people_ops: "People Ops",
  personal: "Personal Assistant",
  research: "Research",
  sales: "Sales",
  scheduling: "Scheduling",
  support: "Support",
};

export function categoryLabel(cat: string): string {
  return CATEGORY_LABELS[cat] ?? cat.charAt(0).toUpperCase() + cat.slice(1);
}

function escapeHtml(s: string): string {
  return s.replaceAll("&", "&amp;").replaceAll("<", "&lt;").replaceAll(">", "&gt;");
}

function renderInlineNoLinks(raw: string): string {
  const parts = raw.split(/(`[^`]+`)/g);
  return parts
    .map((part) => {
      if (part.startsWith("`") && part.endsWith("`")) {
        return `<code>${escapeHtml(part.slice(1, -1))}</code>`;
      }
      let out = escapeHtml(part);
      out = out.replace(/\*\*([^*]+)\*\*/g, "<strong>$1</strong>");
      out = out.replace(/\*([^*]+)\*/g, "<em>$1</em>");
      return out;
    })
    .join("");
}

function renderInline(raw: string): string {
  // Handle markdown links first so inline code inside link labels (e.g. [`uv`](https://...)) renders cleanly.
  const linkRe = /\[([^\]]+)\]\(([^)\s]+)\)/g;
  let result = "";
  let last = 0;
  for (const m of raw.matchAll(linkRe)) {
    const idx = m.index ?? 0;
    result += renderInlineNoLinks(raw.slice(last, idx));
    const url = m[2];
    if (/^https?:\/\//.test(url)) {
      result += `<a href="${url}" target="_blank" rel="noopener noreferrer">${renderInlineNoLinks(m[1])}</a>`;
    } else {
      result += `<a href="#source-files">${renderInlineNoLinks(m[1])}</a>`;
    }
    last = idx + m[0].length;
  }
  result += renderInlineNoLinks(raw.slice(last));
  return result;
}

/** Lightweight static Markdown -> HTML renderer for trusted repo `<slug>.md` setup guides. */
export function renderSetupMarkdown(md: string): string {
  const lines = md.replace(/\r\n/g, "\n").split("\n");
  const out: string[] = [];
  let inCode = false;
  let codeBuf: string[] = [];
  let listTag: "ul" | "ol" | null = null;

  const closeList = () => {
    if (listTag) {
      out.push(`</${listTag}>`);
      listTag = null;
    }
  };

  for (const line of lines) {
    if (line.trim().startsWith("```")) {
      closeList();
      if (!inCode) {
        inCode = true;
        codeBuf = [];
      } else {
        out.push(`<pre><code>${escapeHtml(codeBuf.join("\n"))}</code></pre>`);
        inCode = false;
      }
      continue;
    }
    if (inCode) {
      codeBuf.push(line);
      continue;
    }
    const trimmed = line.trim();
    if (!trimmed) {
      closeList();
      continue;
    }
    if (trimmed.startsWith("# ")) {
      // Skip top-level H1; the panel header already titles the section.
      closeList();
      continue;
    }
    if (trimmed.startsWith("### ")) {
      closeList();
      out.push(`<h4>${renderInline(trimmed.slice(4))}</h4>`);
      continue;
    }
    if (trimmed.startsWith("## ")) {
      closeList();
      out.push(`<h3>${renderInline(trimmed.slice(3))}</h3>`);
      continue;
    }
    const olMatch = trimmed.match(/^\d+\.\s+(.*)$/);
    if (olMatch) {
      if (listTag !== "ol") {
        closeList();
        listTag = "ol";
        out.push("<ol>");
      }
      out.push(`<li>${renderInline(olMatch[1])}</li>`);
      continue;
    }
    const ulMatch = trimmed.match(/^[-*]\s+(.*)$/);
    if (ulMatch) {
      if (listTag !== "ul") {
        closeList();
        listTag = "ul";
        out.push("<ul>");
      }
      out.push(`<li>${renderInline(ulMatch[1])}</li>`);
      continue;
    }
    closeList();
    out.push(`<p>${renderInline(trimmed)}</p>`);
  }
  closeList();
  return out.join("\n");
}
