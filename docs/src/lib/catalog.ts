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
