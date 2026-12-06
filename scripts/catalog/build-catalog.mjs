#!/usr/bin/env node
// Generates root `starness.json` from verified `catalog/*/*.star` workflows using
// `starness check --ui`, `starness test --json`, and `starness inspect --json`.
//
// Usage:
//   node scripts/catalog/build-catalog.mjs           # writes ./starness.json
//   node scripts/catalog/build-catalog.mjs --check   # exits non-zero if ./starness.json is stale

import { execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import { existsSync, readdirSync, readFileSync, statSync, writeFileSync } from "node:fs";
import { basename, join, relative, resolve } from "node:path";

const REPO_ROOT = resolve(import.meta.dirname, "../..");
const CATALOG_DIR = join(REPO_ROOT, "catalog");
const OUTPUT_PATH = join(REPO_ROOT, "starness.json");
const CHECK_ONLY = process.argv.includes("--check");

const STARNESS_BIN = resolveStarnessBin();

function resolveStarnessBin() {
  if (process.env.STARNESS_BIN) return process.env.STARNESS_BIN;
  const debugBin = join(REPO_ROOT, "target/debug/starness");
  if (existsSync(debugBin)) return debugBin;
  const releaseBin = join(REPO_ROOT, "target/release/starness");
  if (existsSync(releaseBin)) return releaseBin;
  return "starness";
}

function runStarness(args) {
  return execFileSync(STARNESS_BIN, args, {
    cwd: REPO_ROOT,
    encoding: "utf8",
    maxBuffer: 32 * 1024 * 1024,
  });
}

function sha256File(absPath) {
  const bytes = readFileSync(absPath);
  return createHash("sha256").update(bytes).digest("hex");
}

function loadPlanMetadata() {
  const bySlug = new Map();
  for (const planFile of ["plan.json", "acp-plan.json"]) {
    const abs = join(CATALOG_DIR, planFile);
    if (!existsSync(abs)) continue;
    const data = JSON.parse(readFileSync(abs, "utf8"));
    for (const w of data.workflows ?? []) {
      if (w.slug) bySlug.set(w.slug, w);
    }
  }
  return bySlug;
}

function extractHeaderSummary(starSrc, slug) {
  const lines = starSrc.split(/\r?\n/);
  const commentLines = [];
  for (const line of lines) {
    if (line.startsWith("#")) {
      const cleaned = line.replace(/^#\s?/, "").trim();
      if (cleaned) commentLines.push(cleaned);
    } else if (line.trim() === "" && commentLines.length > 0) {
      break;
    } else if (line.trim() !== "") {
      break;
    }
  }
  const first = commentLines[0] || slug.replace(/-/g, " ");
  const title = first.split(/\s+[—–-]\s+/)[0].replace(/\.$/, "").trim();
  const bodyLines = commentLines
    .slice(1)
    .filter((l) => !l.startsWith("starness ") && !l.startsWith("--") && !l.startsWith("Setup (") && !l.startsWith("Needs "));
  const joined = (bodyLines.length > 0 ? bodyLines : commentLines).join(" ").replace(/\s+/g, " ").trim();
  // Keep complete sentences up to ~240 chars so cards never truncate mid-sentence.
  let description = joined;
  if (description.length > 240) {
    const cut = description.slice(0, 240);
    const lastPeriod = Math.max(cut.lastIndexOf(". "), cut.lastIndexOf("."));
    description = lastPeriod > 60 ? cut.slice(0, lastPeriod + 1).trim() : cut.trim();
  }
  return { title, description };
}

function deriveTags(category, inspection, hasUi, planEntry) {
  const tags = new Set([category]);
  for (const mod of inspection.modules ?? []) {
    const short = mod.replace(/^@starness\//, "");
    if (short && short !== "secrets") tags.add(short);
  }
  if (hasUi || inspection.has_human_in_the_loop) tags.add("human-in-the-loop");
  if (category === "acp") tags.add("multi-agent");
  if ((inspection.states?.parallel ?? 0) > 0) tags.add("parallel");
  for (const integ of planEntry?.real_integrations ?? []) {
    const token = String(integ)
      .split("(")[0]
      .trim()
      .toLowerCase()
      .replace(/[^a-z0-9]+/g, "-")
      .replace(/^-|-$/g, "");
    if (token && token.length <= 24) tags.add(token);
  }
  return Array.from(tags).sort();
}

function discoverWorkflows() {
  const categories = readdirSync(CATALOG_DIR)
    .filter((entry) => statSync(join(CATALOG_DIR, entry)).isDirectory())
    .sort();
  const found = [];
  for (const category of categories) {
    const dir = join(CATALOG_DIR, category);
    const files = readdirSync(dir)
      .filter((f) => f.endsWith(".star") && !f.endsWith("_test.star"))
      .sort();
    for (const file of files) {
      found.push({ category, slug: file.replace(/\.star$/, ""), absPath: join(dir, file) });
    }
  }
  return found;
}

function main() {
  const planMeta = loadPlanMetadata();
  const entries = discoverWorkflows();
  const workflows = [];

  for (const { category, slug, absPath } of entries) {
    const relStar = relative(REPO_ROOT, absPath).replaceAll("\\", "/");
    const uiAbs = absPath.replace(/\.star$/, ".ui.json");
    const testAbs = absPath.replace(/\.star$/, "_test.star");
    const mdAbs = absPath.replace(/\.star$/, ".md");

    const hasUi = existsSync(uiAbs);
    const hasTest = existsSync(testAbs);
    const hasReadme = existsSync(mdAbs);

    // 1. Static check (+ UI validation when present)
    const checkArgs = ["check", relStar];
    if (hasUi) checkArgs.push("--ui", relative(REPO_ROOT, uiAbs).replaceAll("\\", "/"));
    runStarness(checkArgs);

    // 2. Offline test suite verification
    let testScenarios = 0;
    if (hasTest) {
      const relTest = relative(REPO_ROOT, testAbs).replaceAll("\\", "/");
      const testOut = runStarness(["test", relTest, "--json"]);
      const parsed = JSON.parse(testOut);
      if ((parsed.failed ?? 0) > 0) {
        throw new Error(`Test suite failed for ${relTest}: ${parsed.failed} failed`);
      }
      testScenarios = parsed.passed ?? 0;
    }

    // 3. Static AST + IR inspection
    const inspectOut = runStarness(["inspect", relStar, "--json"]);
    const inspection = JSON.parse(inspectOut);

    // 4. Assemble manifest entry
    const starSrc = readFileSync(absPath, "utf8");
    const lines = starSrc.split(/\r?\n/).length - (starSrc.endsWith("\n") ? 1 : 0);
    const planEntry = planMeta.get(slug);
    const fallback = extractHeaderSummary(starSrc, slug);

    const files = [{ path: relStar, role: "chart", sha256: sha256File(absPath) }];
    if (hasUi) {
      files.push({
        path: relative(REPO_ROOT, uiAbs).replaceAll("\\", "/"),
        role: "ui",
        sha256: sha256File(uiAbs),
      });
    }
    if (hasTest) {
      files.push({
        path: relative(REPO_ROOT, testAbs).replaceAll("\\", "/"),
        role: "test",
        sha256: sha256File(testAbs),
      });
    }
    if (hasReadme) {
      files.push({
        path: relative(REPO_ROOT, mdAbs).replaceAll("\\", "/"),
        role: "readme",
        sha256: sha256File(mdAbs),
      });
    }

    const pullRef = `github.com/starness-dev/starness/catalog/${category}/${slug}`;

    workflows.push({
      id: `${category}/${slug}`,
      slug,
      category,
      title: planEntry?.title ?? fallback.title,
      description: planEntry?.problem ?? fallback.description,
      pull: pullRef,
      lines,
      tags: deriveTags(category, inspection, hasUi, planEntry),
      test_scenarios: testScenarios,
      files,
      inspection: {
        machine_id: inspection.id ?? slug.replace(/-/g, "_"),
        initial: inspection.initial ?? "",
        modules: inspection.modules ?? [],
        capabilities: inspection.capabilities ?? [],
        secrets: inspection.secrets ?? [],
        context_schema: inspection.context_schema ?? {},
        context_defaults: inspection.context_defaults ?? {},
        external_events: inspection.events ?? [],
        has_human_in_the_loop: Boolean(inspection.has_human_in_the_loop),
        state_stats: inspection.states ?? {},
        diagram: inspection.mermaid ?? "",
      },
    });
  }

  const catalog = {
    schema_version: 1,
    repo: "github.com/starness-dev/starness",
    ref: "main",
    workflows,
  };

  const rendered = JSON.stringify(catalog, null, 2) + "\n";

  if (CHECK_ONLY) {
    if (!existsSync(OUTPUT_PATH)) {
      console.error("ERROR: starness.json does not exist. Run: node scripts/catalog/build-catalog.mjs");
      process.exit(1);
    }
    const current = readFileSync(OUTPUT_PATH, "utf8");
    if (current !== rendered) {
      console.error("ERROR: starness.json is out of date. Run: node scripts/catalog/build-catalog.mjs");
      process.exit(1);
    }
    console.log(`OK starness.json is up to date (${workflows.length} workflows)`);
    return;
  }

  writeFileSync(OUTPUT_PATH, rendered, "utf8");
  const totalTests = workflows.reduce((acc, w) => acc + w.test_scenarios, 0);
  console.log(`Wrote ${basename(OUTPUT_PATH)}: ${workflows.length} workflows, ${totalTests} verified offline tests.`);
}

main();
