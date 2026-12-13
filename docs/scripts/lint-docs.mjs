import fs from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { collectSidebarDocSections } from "../src/sidebar.mjs";

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const docsRoot = path.resolve(__dirname, "..");
const contentDir = path.join(docsRoot, "src", "content", "docs");
const publicDir = path.join(docsRoot, "public");

const errors = [];

function walkFiles(dir, out = []) {
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    const full = path.join(dir, entry.name);
    if (entry.isDirectory()) {
      walkFiles(full, out);
    } else if (/\.(md|mdx)$/.test(entry.name)) {
      out.push(full);
    }
  }
  return out;
}

function fileToSlug(file) {
  const rel = path.relative(contentDir, file).replace(/\\/g, "/");
  return rel.replace(/\/index\.(md|mdx)$/, "").replace(/\.(md|mdx)$/, "");
}

const allDocFiles = walkFiles(contentDir);
const validRoutes = new Set([
  "/",
  "/catalog/",
  "/llms.txt",
  "/llms-full.txt",
  "/install.sh",
  "/starness.catalog.json",
]);

for (const file of allDocFiles) {
  const slug = fileToSlug(file);
  validRoutes.add(`/${slug}/`);
}

// Also allow catalog workflow detail routes from ../starness.catalog.json
const catalogPath = path.resolve(docsRoot, "..", "starness.catalog.json");
if (fs.existsSync(catalogPath)) {
  const manifest = JSON.parse(fs.readFileSync(catalogPath, "utf8"));
  for (const w of manifest.workflows ?? []) {
    validRoutes.add(`/catalog/${w.category}/${w.slug}/`);
  }
}

// 1. Check every sidebar slug resolves to a real file
const sidebarSections = collectSidebarDocSections();
const sidebarSlugs = new Set();
for (const section of sidebarSections) {
  for (const slug of section.slugs) {
    sidebarSlugs.add(slug);
    if (!validRoutes.has(`/${slug}/`)) {
      errors.push(`Sidebar slug "${slug}" in "${section.title}" does not match any doc file`);
    }
  }
}

// 2. Scan every markdown/MDX doc for backtick-wrapped links and broken internal links
for (const file of allDocFiles) {
  const rel = path.relative(docsRoot, file);
  const lines = fs.readFileSync(file, "utf8").split(/\r?\n/);
  let inFence = false;

  for (let i = 0; i < lines.length; i++) {
    const line = lines[i];
    if (/^\s*```/.test(line)) {
      inFence = !inFence;
      continue;
    }
    if (inFence) continue;

    // Catch backtick-wrapped markdown links like `[label](/path/)`
    const backtickLinkRe = /`\[[^\]]+\]\(\/[^)]+\)`/g;
    let m;
    while ((m = backtickLinkRe.exec(line)) !== null) {
      errors.push(`${rel}:${i + 1}: backtick-wrapped Markdown link renders as literal code: ${m[0]}`);
    }

    // Check internal markdown links outside inline code spans
    const withoutCode = line.replace(/`[^`]*`/g, "");
    const linkRe = /(?<!!)\[[^\]]+\]\((\/[^)#?\s]*)(?:[#?][^)]*)?\)/g;
    while ((m = linkRe.exec(withoutCode)) !== null) {
      const target = m[1];
      const normalized = target.endsWith("/") || /\.[a-z0-9]+$/i.test(target) ? target : `${target}/`;
      if (!validRoutes.has(normalized)) {
        errors.push(`${rel}:${i + 1}: broken internal link "${target}"`);
      }
    }
  }
}

// 3. Verify generated llms.txt includes every sidebar doc slug (when public/llms.txt exists)
const llmsPath = path.join(publicDir, "llms.txt");
if (fs.existsSync(llmsPath)) {
  const llms = fs.readFileSync(llmsPath, "utf8");
  for (const slug of sidebarSlugs) {
    const expectedUrl = `https://starness.dev/${slug}/`;
    if (!llms.includes(expectedUrl)) {
      errors.push(`public/llms.txt is missing sidebar page ${expectedUrl}`);
    }
  }
}

if (errors.length > 0) {
  console.error(`docs lint failed with ${errors.length} error(s):`);
  for (const err of errors) {
    console.error(`  - ${err}`);
  }
  process.exit(1);
}

console.log(
  `docs lint passed (${allDocFiles.length} doc files, ${sidebarSlugs.size} sidebar slugs checked)`,
);
