import { defineConfig } from "astro/config";
import starlight from "@astrojs/starlight";

function escapeHtml(str) {
  return str
    .replaceAll("&", "&amp;")
    .replaceAll("<", "&lt;")
    .replaceAll(">", "&gt;");
}

function remarkMermaid() {
  return (tree) => {
    const visit = (node) => {
      if (!node || !Array.isArray(node.children)) return;
      for (let i = 0; i < node.children.length; i++) {
        const child = node.children[i];
        if (child && child.type === "code" && child.lang === "mermaid") {
          node.children[i] = {
            type: "html",
            value: `<div class="starness-mermaid"><pre class="mermaid">${escapeHtml(child.value)}</pre></div>`,
          };
        } else {
          visit(child);
        }
      }
    };
    visit(tree);
  };
}

export default defineConfig({
  site: "https://starness.dev",
  markdown: {
    remarkPlugins: [remarkMermaid],
  },
  integrations: [
    starlight({
      title: "Starness",
      description:
        "Code-first, visual state machines for AI agents, harnesses, and workflows. Verified before they run. Visualized by default. Shared as a single file.",
      social: [
        {
          icon: "github",
          label: "GitHub",
          href: "https://github.com/starness-dev/starness",
        },
      ],
      customCss: ["./src/styles/custom.css"],
      head: [
        {
          tag: "script",
          attrs: { type: "module" },
          content: `
            import mermaid from 'https://cdn.jsdelivr.net/npm/mermaid@11/dist/mermaid.esm.min.mjs';
            const theme = document.documentElement.dataset.theme === 'light' ? 'default' : 'dark';
            mermaid.initialize({
              startOnLoad: true,
              theme,
              securityLevel: 'loose',
              fontFamily: 'ui-monospace, SFMono-Regular, Menlo, Monaco, Consolas, monospace',
            });
          `,
        },
      ],
      sidebar: [
        {
          label: "Getting Started",
          items: [
            { label: "Install & Agent Skill", slug: "getting-started/install" },
            { label: "Quickstart", slug: "getting-started/quickstart" },
            { label: "Why Statecharts?", slug: "getting-started/why-statecharts" },
          ],
        },
        {
          label: "Core Language",
          items: [
            { label: "Statechart DSL", slug: "core/statecharts" },
            { label: "Types, Context & Modules", slug: "core/types-and-modules" },
            { label: "Secrets & Hygiene", slug: "core/secrets" },
          ],
        },
        {
          label: "Built-in Modules",
          items: [
            { label: "@starness/llm", slug: "modules/llm" },
            { label: "@starness/decide", slug: "modules/decide" },
            { label: "@starness/acp", slug: "modules/acp" },
            { label: "@starness/mcp", slug: "modules/mcp" },
            { label: "@starness/http & @starness/exec", slug: "modules/http-and-exec" },
          ],
        },
        {
          label: "UI & Operations",
          items: [
            { label: "External UI View-Sheets", slug: "operations/ui-view-sheets" },
            { label: "Durable Hosting (serve)", slug: "operations/serve" },
            { label: "CLI Reference & Editor LSP", slug: "operations/cli-and-lsp" },
          ],
        },
        {
          label: "Examples",
          items: [
            { label: "Curated Examples Walkthrough", slug: "examples" },
          ],
        },
      ],
    }),
  ],
});
