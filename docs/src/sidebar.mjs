// Single source of truth for Starlight sidebar navigation and llms.txt generation.
// Keep `slug` values matching files under `docs/src/content/docs/`.

export const sidebar = [
  {
    label: "Getting Started",
    items: [
      { label: "Install & Agent Skill", slug: "getting-started/install" },
      { label: "Quickstart", slug: "getting-started/quickstart" },
      { label: "Why Statecharts?", slug: "getting-started/why-statecharts" },
      { label: "Workflow Catalog", link: "/catalog/" },
    ],
  },
  {
    label: "Core Language",
    items: [
      { label: "Starlark Language", slug: "core/starlark" },
      { label: "Types, Context & Modules", slug: "core/types-and-modules" },
      { label: "Statechart DSL", slug: "core/statecharts" },
      { label: "Secrets & Hygiene", slug: "core/secrets" },
    ],
  },
  {
    label: "Built-in Modules",
    items: [
      { label: "Modules Overview", slug: "modules" },
      { label: "@starness/llm", slug: "modules/llm" },
      { label: "@starness/decide", slug: "modules/decide" },
      { label: "@starness/acp", slug: "modules/acp" },
      { label: "@starness/mcp", slug: "modules/mcp" },
      { label: "@starness/http", slug: "modules/http" },
      { label: "@starness/exec", slug: "modules/exec" },
      { label: "@starness/clock", slug: "modules/clock" },
      { label: "@starness/statechart", slug: "modules/statechart" },
      { label: "@starness/test", slug: "modules/test" },
      { label: "@starness/eval", slug: "modules/eval" },
    ],
  },
  {
    label: "UI & Operations",
    items: [
      { label: "Durable Hosting (serve)", slug: "operations/serve" },
      { label: "External UI View-Sheets", slug: "operations/ui-view-sheets" },
      { label: "Costs, Usage & Budgeting", slug: "operations/costs-and-budgeting" },
      { label: "Catalogs & Sharing", slug: "getting-started/catalogs-and-sharing" },
      { label: "Harbor Sandboxed Evals", slug: "operations/harbor" },
      { label: "Reflective Optimization (GEPA)", slug: "operations/gepa-optimization" },
      { label: "CLI Reference & Agent LSP", slug: "operations/cli-and-lsp" },
    ],
  },
  {
    label: "Channels",
    collapsed: true,
    items: [
      { label: "Overview & Architecture", slug: "channels/overview" },
      { label: "Semantic Events & Capabilities", slug: "channels/semantic-events" },
      { label: "Telegram", slug: "channels/telegram" },
      { label: "Slack", slug: "channels/slack" },
      { label: "Discord", slug: "channels/discord" },
      { label: "WhatsApp Cloud", slug: "channels/whatsapp" },
      { label: "iMessage (macOS)", slug: "channels/imessage" },
      { label: "Matrix", slug: "channels/matrix" },
      { label: "Email (IMAP / SMTP)", slug: "channels/email" },
      { label: "Generic Webhooks", slug: "channels/webhook" },
    ],
  },
  {
    label: "Examples & Community",
    items: [
      { label: "Curated Examples Walkthrough", slug: "examples" },
      { label: "Spreadsheet Enrichment Benchmark", slug: "examples/spreadsheet-enrichment-benchmark" },
      { label: "Gratitude", slug: "gratitude" },
    ],
  },
  {
    label: "Releases",
    collapsed: true,
    autogenerate: { directory: "releases" },
  },
];

export function collectSidebarDocSections() {
  const sections = [];
  for (const group of sidebar) {
    if (!Array.isArray(group.items)) continue;
    const slugs = [];
    const walk = (items) => {
      for (const item of items) {
        if (typeof item === "string") {
          slugs.push(item);
        } else if (item && typeof item.slug === "string") {
          slugs.push(item.slug);
        } else if (item && Array.isArray(item.items)) {
          walk(item.items);
        }
      }
    };
    walk(group.items);
    if (slugs.length > 0) {
      sections.push({ title: group.label, slugs });
    }
  }
  return sections;
}
