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
        "Statecharts for AI agents, harnesses, and workflows. Verified before they run. Built-in diagrams. Shared as a single file.",
      favicon: "/favicon.svg",
      logo: {
        src: "./src/assets/starness-mark-dark.svg",
        alt: "Starness",
      },
      social: [
        {
          icon: "discord",
          label: "Join Discord",
          href: "https://discord.gg/2u5eqBRjKA",
        },
        {
          icon: "github",
          label: "GitHub",
          href: "https://github.com/starness-dev/starness",
        },
      ],
      customCss: ["./src/styles/custom.css"],
      components: {
        Head: "./src/components/StarlightHead.astro",
        SkipLink: "./src/components/StarlightSkipLink.astro",
        ThemeSelect: "./src/components/StarlightThemeSelect.astro",
        ThemeProvider: "./src/components/StarlightThemeProvider.astro",
        Pagination: "./src/components/StarlightPagination.astro",
      },
      head: [
        {
          tag: "meta",
          attrs: { property: "og:image", content: "https://starness.dev/og-image.png" },
        },
        {
          tag: "meta",
          attrs: { property: "og:image:width", content: "1200" },
        },
        {
          tag: "meta",
          attrs: { property: "og:image:height", content: "630" },
        },
        {
          tag: "meta",
          attrs: { name: "twitter:card", content: "summary_large_image" },
        },
        {
          tag: "meta",
          attrs: { name: "twitter:image", content: "https://starness.dev/og-image.png" },
        },
        {
          tag: "link",
          attrs: { rel: "preconnect", href: "https://fonts.googleapis.com" },
        },
        {
          tag: "link",
          attrs: {
            rel: "preconnect",
            href: "https://fonts.gstatic.com",
            crossorigin: "",
          },
        },
        {
          tag: "link",
          attrs: {
            rel: "stylesheet",
            href: "https://fonts.googleapis.com/css2?family=JetBrains+Mono:wght@400;500;600&family=Plus+Jakarta+Sans:wght@400;500;600;700&family=Space+Grotesk:wght@500;600;700&display=swap",
          },
        },
        {
          tag: "script",
          attrs: { type: "module" },
          content: `
            import mermaid from 'https://cdn.jsdelivr.net/npm/mermaid@11/dist/mermaid.esm.min.mjs';
            mermaid.initialize({
              startOnLoad: true,
              theme: 'base',
              securityLevel: 'loose',
              fontFamily: '"Plus Jakarta Sans", -apple-system, BlinkMacSystemFont, sans-serif',
              state: {
                padding: 12,
              },
              themeVariables: {
                background: 'transparent',
                primaryColor: '#132238',
                primaryTextColor: '#f8fafc',
                primaryBorderColor: '#38bdf8',
                lineColor: '#7dd3fc',
                secondaryColor: '#1e293b',
                tertiaryColor: '#0d1424',
                edgeLabelBackground: '#0d1424',
                clusterBkg: '#0f1b2e',
                clusterBorder: '#38bdf8',
                transitionColor: '#7dd3fc',
                transitionLabelColor: '#f1f5f9',
                stateLabelColor: '#f8fafc',
                specialStateColor: '#fbbf24',
                fontSize: '15px',
              },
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
            { label: "Catalogs & Sharing Workflows", slug: "getting-started/catalogs-and-sharing" },
            { label: "Why Statecharts?", slug: "getting-started/why-statecharts" },
          ],
        },
        {
          label: "Core Language",
          items: [
            { label: "Starlark Language", slug: "core/starlark" },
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
            { label: "@starness/http", slug: "modules/http" },
            { label: "@starness/exec", slug: "modules/exec" },
            { label: "@starness/statechart", slug: "modules/statechart" },
            { label: "@starness/test", slug: "modules/test" },
            { label: "@starness/eval", slug: "modules/eval" },
          ],
        },
        {
          label: "UI & Operations",
          items: [
            { label: "External UI View-Sheets", slug: "operations/ui-view-sheets" },
            { label: "Costs, Usage & Budgeting", slug: "operations/costs-and-budgeting" },
            { label: "Harbor Sandboxed Evals", slug: "operations/harbor" },
            { label: "Reflective Optimization (GEPA)", slug: "operations/gepa-optimization" },
            { label: "Durable Hosting (serve)", slug: "operations/serve" },
            { label: "CLI Reference & Agent LSP", slug: "operations/cli-and-lsp" },
          ],
        },
        {
          label: "Channels",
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
            { label: "Gratitude", slug: "gratitude" },
          ],
        },
        {
          label: "Releases",
          autogenerate: { directory: "releases" },
        },
      ],
    }),
  ],
});
