# Automated Release Post Generator — Powers the release posts on starness.dev.
#
# Concurrently gathers CHANGELOG.md entries, git commits, GitHub contributors, and the live docs catalog,
# then drafts a release post with Gemini 4 Neon, renders Starlight MDX with tabbed install commands, and optionally posts to Discord.
#
# Verify & test offline (zero API spend):
#   starness check catalog/content/release-post-generator.star catalog/content/release-post-generator_test.star
#   starness test catalog/content/release-post-generator_test.star
#   starness diagram catalog/content/release-post-generator.star
#
# Run locally:
#   starness secrets set GEMINI_API_KEY
#   starness run catalog/content/release-post-generator.star --context '{
#     "tag": "v0.1.5",
#     "version": "0.1.5",
#     "release_date": "2026-12-05",
#     "previous_tag": "v0.1.4"
#   }'

load("@starness/exec", "ExecSpec", "exec_spec", "invoke_cmd")
load("@starness/llm", "invoke_llm", "llm_model", "llm_structured")
load("@starness/secrets", "secret")

# ── Typed Schemas & State Space ──────────────────────────────────────────────

ReleasePostDraft = record(
    title = str,
    description = str,
    body_markdown = str,
    discord_announcement = str,
)

ReleaseCtx = record(
    tag = field(str, ""),
    version = field(str, ""),
    release_date = field(str, ""),
    previous_tag = field(str, ""),
    repo = field(str, "starness-dev/starness"),
    exclude_contributors = field(list[str], ["floodfx"]),
    model = field(str, "gemini-4-neon"),
    output_dir = field(str, "docs/src/content/docs/releases"),
    post_to_discord = field(bool, False),
    # Gathered repository inputs
    changelog_section = field(str, ""),
    git_commits = field(str, ""),
    contributors = field(list[str], []),
    docs_catalog = field(str, ""),
    # Generated outputs
    post_title = field(str, ""),
    post_description = field(str, ""),
    post_body_markdown = field(str, ""),
    post_path = field(str, ""),
    post_url = field(str, ""),
    discord_announcement = field(str, ""),
    discord_posted = field(bool, False),
    error = field(str, ""),
)

S = state_space(
    "gathering",
    "drafting",
    "writing",
    "announcing_discord",
    "published",
    "failed",
)

# ── Statechart Definition ────────────────────────────────────────────────────

def build_chart() -> StateChart:
    return statechart(
        id = "release_post_generator",
        description = "Generates a starness.dev release post from CHANGELOG.md, git history, contributors, and docs catalog, with optional Discord announcement.",
        initial = S.gathering,
        context = ReleaseCtx(),
        budget = budget(
            max_cost_usd = 0.50,
            on_exceeded = "abort",
        ),
        states = {
            # 1. Gather release context concurrently using portable CLI commands; parse & shape in pure Starlark.
            S.gathering: parallel_state(
                branches = {
                    "changelog": invoke_cmd(
                        id = "read_changelog",
                        cmd = build_changelog_cmd,
                        on_done = outcome(assign = save_changelog),
                        on_error = outcome(assign = record_error),
                    ),
                    "commits": invoke_cmd(
                        id = "read_git_commits",
                        cmd = build_commits_cmd,
                        on_done = outcome(assign = save_commits),
                        on_error = outcome(assign = record_error),
                    ),
                    "contributors": invoke_cmd(
                        id = "fetch_contributors",
                        cmd = build_contributors_cmd,
                        on_done = outcome(assign = save_contributors),
                        on_error = outcome(assign = record_error),
                    ),
                    "docs_catalog": invoke_cmd(
                        id = "scan_docs_catalog",
                        cmd = build_docs_catalog_cmd,
                        on_done = outcome(assign = save_docs_catalog),
                        on_error = outcome(assign = record_error),
                    ),
                },
                on_done = [
                    outcome(target = S.failed, guard = has_error),
                    outcome(target = S.drafting),
                ],
            ),
            # 2. Synthesize the structured release post and concise Discord summary with Gemini 4 Neon.
            S.drafting: state(
                invoke = invoke_llm(
                    id = "draft_release_post",
                    model = build_llm_model,
                    system = SYSTEM_PROMPT,
                    prompt = build_draft_prompt,
                    schema = ReleasePostDraft,
                    on_done = outcome(
                        target = S.writing,
                        assign = save_draft,
                    ),
                    on_error = outcome(
                        target = S.failed,
                        assign = record_error,
                    ),
                ),
            ),
            # 3. Render frontmatter + top install block + MDX body + contributor thanks deterministically.
            S.writing: state(
                invoke = invoke_cmd(
                    id = "write_release_post",
                    cmd = build_write_post_cmd,
                    on_done = [
                        outcome(
                            target = S.announcing_discord,
                            guard = should_post_discord,
                            assign = record_written_post,
                        ),
                        outcome(
                            target = S.published,
                            assign = record_written_post,
                        ),
                    ],
                    on_error = outcome(
                        target = S.failed,
                        assign = record_error,
                    ),
                ),
            ),
            # 4. Optional Discord webhook announcement (runs only when `post_to_discord = True`).
            S.announcing_discord: state(
                invoke = invoke_cmd(
                    id = "post_discord_webhook",
                    cmd = build_discord_cmd,
                    on_done = outcome(
                        target = S.published,
                        assign = mark_discord_posted,
                    ),
                    on_error = outcome(
                        target = S.failed,
                        assign = record_error,
                    ),
                ),
            ),
            S.published: final_state(output = {"status": "published"}),
            S.failed: final_state(output = {"status": "failed"}),
        },
    )

# ── Prompts & Pure Starlark Helpers ──────────────────────────────────────────

SYSTEM_PROMPT = """You are the release editor for Starness (https://starness.dev), a Rust runtime and statically typechecked Starlark statechart engine for AI agents, harnesses, and workflows.

Write clear, technical, developer-focused release posts in clean Markdown (MDX-compatible), modeled on Bun's release blog posts: crisp, concrete, scannable, and code-forward.

Rules:
- Open with 1–2 punchy sentences summarizing the release.
- Highlight new features prominently with clear `##` / `###` headings, concrete explanations, and short `.star` or CLI code snippets where helpful.
- Group remaining improvements and bug fixes clearly.
- Link to relevant full documentation pages ONLY using paths from the provided Documentation Catalog (e.g. `[Statechart DSL](/core/statecharts/)`, `[@starness/llm](/modules/llm/)`). Never invent doc URLs.
- Do NOT include YAML frontmatter (`---`), an H1 (`# ...`) heading, install/upgrade commands, or a contributors section in `body_markdown` — those are rendered deterministically around your body.
- Escape any raw `<...>` placeholders outside code blocks (or wrap them in backticks) so MDX parses cleanly.
- Keep `discord_announcement` concise: just a short summary of what shipped (2–3 sentences) and a direct link to the release post URL."""

DOCS_SCAN_SH = (
    'for f in docs/src/content/docs/*.mdx docs/src/content/docs/*/*.mdx; do ' +
    '[ -f "$f" ] || continue; ' +
    'case "$f" in docs/src/content/docs/releases/*) continue ;; esac; ' +
    'printf "===FILE:%s\\n" "$f"; ' +
    'head -n 12 "$f"; ' +
    "done"
)

WRITE_POST_SH = (
    'mkdir -p "$(dirname "$POST_PATH")" && ' +
    'printf "%s" "$POST_CONTENT" > "$POST_PATH" && ' +
    'printf "%s\\n" "$POST_PATH"'
)

DISCORD_POST_SH = (
    '[ -n "$DISCORD_WEBHOOK_URL" ] || { echo "DISCORD_WEBHOOK_URL is not set" >&2; exit 1; }; ' +
    'curl -fsS -X POST ' +
    '-H "Content-Type: application/json" ' +
    '--data-raw "$DISCORD_PAYLOAD" ' +
    '"$DISCORD_WEBHOOK_URL"'
)

def normalize_version(ctx: ReleaseCtx) -> str:
    if ctx.version != "":
        return ctx.version.lstrip("v")
    return ctx.tag.lstrip("v")

def normalize_tag(ctx: ReleaseCtx) -> str:
    if ctx.tag != "":
        return ctx.tag if ctx.tag.startswith("v") else "v" + ctx.tag
    return "v" + ctx.version.lstrip("v")

def release_slug(ctx: ReleaseCtx) -> str:
    return normalize_tag(ctx).replace(".", "-")

def compute_sidebar_order(version: str) -> int:
    # Starlight sorts sidebar.order ascending; subtract semver weight so newer releases appear first.
    clean = version.split("-")[0]
    parts = clean.split(".")
    major = int(parts[0]) if len(parts) > 0 and parts[0].isdigit() else 0
    minor = int(parts[1]) if len(parts) > 1 and parts[1].isdigit() else 0
    patch = int(parts[2]) if len(parts) > 2 and parts[2].isdigit() else 0
    return 1000000 - (major * 10000 + minor * 100 + patch)

def yaml_quote(value: str) -> str:
    escaped = value.replace("\\", "\\\\").replace('"', '\\"').replace("\n", " ")
    return '"' + escaped + '"'

def strip_quotes(value: str) -> str:
    s = value.strip()
    if len(s) >= 2 and ((s.startswith('"') and s.endswith('"')) or (s.startswith("'") and s.endswith("'"))):
        return s[1:-1]
    return s

def extract_changelog_section(raw: str, version: str) -> str:
    if version == "":
        return raw[:4000].strip()
    lines = raw.splitlines()
    collecting = False
    collected = []
    bracketed = "## [" + version + "]"
    plain = "## " + version
    for line in lines:
        if line.startswith("## "):
            if collecting:
                break
            if line.startswith(bracketed) or line.startswith(plain + " ") or line == plain:
                collecting = True
        if collecting:
            collected.append(line)
    return "\n".join(collected).strip()

def parse_docs_catalog(raw: str) -> str:
    entries = []
    current_slug = ""
    title = ""
    desc = ""
    in_fm = False
    fm_seen = 0

    for line in raw.splitlines():
        if line.startswith("===FILE:"):
            if current_slug != "":
                entries.append("- [" + (title if title != "" else current_slug) + "](/" + current_slug + "/): " + desc)
            path = line[len("===FILE:"):].strip()
            slug = path
            if slug.startswith("docs/src/content/docs/"):
                slug = slug[len("docs/src/content/docs/"):]
            if slug.endswith(".mdx"):
                slug = slug[:-4]
            elif slug.endswith(".md"):
                slug = slug[:-3]
            if slug.endswith("/index"):
                slug = slug[:-6]
            current_slug = slug
            title = ""
            desc = ""
            in_fm = False
            fm_seen = 0
            continue

        if line.strip() == "---":
            fm_seen += 1
            in_fm = fm_seen == 1
            continue

        if in_fm:
            if line.startswith("title:"):
                title = strip_quotes(line[len("title:"):])
            elif line.startswith("description:"):
                desc = strip_quotes(line[len("description:"):])

    if current_slug != "":
        entries.append("- [" + (title if title != "" else current_slug) + "](/" + current_slug + "/): " + desc)
    return "\n".join(entries)

def parse_contributors_json(raw: str, exclude: list[str] = []) -> list[str]:
    text = raw.strip()
    if text == "":
        return []
    excluded = {}
    for h in exclude:
        excluded[h.strip().lstrip("@").lower()] = True
    data = json.decode(text)
    seen = {}
    if type(data) == "dict":
        for commit in data.get("commits", []):
            author = commit.get("author")
            if type(author) == "dict":
                login = str(author.get("login", "")).strip()
                if login != "" and not login.endswith("[bot]") and login.lower() not in excluded:
                    seen[login] = True
    elif type(data) == "list":
        for item in data:
            if type(item) == "dict":
                login = str(item.get("login", "")).strip()
                if login != "" and not login.endswith("[bot]") and login.lower() not in excluded:
                    seen[login] = True
    return sorted(seen.keys())

def render_contributors_section(contributors: list[str]) -> str:
    count = len(contributors)
    if count == 0:
        return ""
    noun = "contributor" if count == 1 else "contributors"
    bullets = [
        "- [@" + handle + "](https://github.com/" + handle + ")"
        for handle in contributors
    ]
    return "\n".join([
        "## Thanks to " + str(count) + " " + noun + "!",
        "",
    ] + bullets)

def render_mdx_document(ctx: ReleaseCtx) -> str:
    tag = normalize_tag(ctx)
    version = normalize_version(ctx)
    order = compute_sidebar_order(version)
    label = tag + (" — " + ctx.release_date if ctx.release_date != "" else "")

    compare_line = ""
    if ctx.previous_tag != "":
        compare_line = (
            " · [Full Diff ("
            + ctx.previous_tag
            + "..."
            + tag
            + ")](https://github.com/"
            + ctx.repo
            + "/compare/"
            + ctx.previous_tag
            + "..."
            + tag
            + ")"
        )

    meta_line = (
        "**Released:** "
        + (ctx.release_date if ctx.release_date != "" else "Latest")
        + " · **Version:** `"
        + tag
        + "` · [GitHub Release](https://github.com/"
        + ctx.repo
        + "/releases/tag/"
        + tag
        + ")"
        + compare_line
    )

    frontmatter = "\n".join([
        "---",
        "title: " + yaml_quote(ctx.post_title),
        "description: " + yaml_quote(ctx.post_description),
        "sidebar:",
        "  label: " + yaml_quote(label),
        "  order: " + str(order),
        "---",
    ])

    mdx_imports = 'import { Tabs, TabItem } from "@astrojs/starlight/components";'

    install_header = "\n".join([
        "### Install or upgrade Starness " + tag,
        "",
        "<Tabs>",
        '  <TabItem label="Homebrew">',
        "    ```bash",
        "    brew upgrade starness-dev/tap/starness",
        "    ```",
        "  </TabItem>",
        '  <TabItem label="Shell">',
        "    ```bash",
        "    curl -fsSL https://starness.dev/install.sh | sh",
        "    ```",
        "  </TabItem>",
        '  <TabItem label="Cargo">',
        "    ```bash",
        "    cargo install --git https://github.com/starness-dev/starness starness-cli",
        "    ```",
        "  </TabItem>",
        "</Tabs>",
        "",
        "See [Install & Agent Skill](/getting-started/install/) for checksum verification and coding-agent skill setup.",
    ])

    parts = [
        frontmatter,
        mdx_imports,
        meta_line,
        install_header,
        ctx.post_body_markdown.strip(),
    ]
    thanks = render_contributors_section(ctx.contributors)
    if thanks != "":
        parts.append(thanks)

    return "\n\n".join(parts) + "\n"

# ── Command & LLM Builders ───────────────────────────────────────────────────

def build_changelog_cmd(_ctx: ReleaseCtx) -> ExecSpec:
    return exec_spec(
        cmd = ["cat", "CHANGELOG.md"],
        timeout_ms = 10000,
        check = False,
    )

def build_commits_cmd(ctx: ReleaseCtx) -> ExecSpec:
    tag = normalize_tag(ctx)
    rev_range = ctx.previous_tag + ".." + tag if ctx.previous_tag != "" else tag
    return exec_spec(
        cmd = [
            "git",
            "log",
            rev_range if rev_range != "" else "HEAD~20..HEAD",
            "--no-merges",
            "--pretty=format:- %h %s%n%b",
            "--stat",
        ],
        timeout_ms = 15000,
        check = True,
    )

def build_contributors_cmd(ctx: ReleaseCtx) -> ExecSpec:
    tag = normalize_tag(ctx)
    endpoint = (
        "repos/" + ctx.repo + "/compare/" + ctx.previous_tag + "..." + tag
        if ctx.previous_tag != "" and tag != ""
        else "repos/" + ctx.repo + "/contributors?per_page=100"
    )
    return exec_spec(
        cmd = ["gh", "api", endpoint],
        timeout_ms = 15000,
        check = False,
    )

def build_docs_catalog_cmd(_ctx: ReleaseCtx) -> ExecSpec:
    return exec_spec(
        cmd = ["sh", "-c", DOCS_SCAN_SH],
        timeout_ms = 15000,
        check = True,
    )

def build_llm_model(ctx: ReleaseCtx):
    return llm_model(
        ctx.model,
        api_key = secret("GEMINI_API_KEY", optional = True),
    )

def build_draft_prompt(ctx: ReleaseCtx) -> str:
    tag = normalize_tag(ctx)
    slug = release_slug(ctx)
    post_url = "https://starness.dev/releases/" + slug + "/"
    return "\n".join([
        "Generate a release post for Starness " + tag + " (released " + ctx.release_date + ").",
        "Canonical release post URL: " + post_url,
        "GitHub release URL: https://github.com/" + ctx.repo + "/releases/tag/" + tag,
        "",
        "## CHANGELOG.md Entry",
        ctx.changelog_section if ctx.changelog_section != "" else "(No matching CHANGELOG.md section found — rely on git commits below.)",
        "",
        "## Git Commits in This Release",
        ctx.git_commits if ctx.git_commits != "" else "(No commit details available.)",
        "",
        "## Documentation Catalog (use ONLY these internal paths when linking to docs)",
        ctx.docs_catalog if ctx.docs_catalog != "" else "- [Quickstart](/getting-started/quickstart/)",
    ])

def build_write_post_cmd(ctx: ReleaseCtx) -> ExecSpec:
    slug = release_slug(ctx)
    path = ctx.output_dir.rstrip("/") + "/" + slug + ".mdx"
    return exec_spec(
        cmd = ["sh", "-c", WRITE_POST_SH],
        env = {
            "POST_PATH": path,
            "POST_CONTENT": render_mdx_document(ctx),
        },
        timeout_ms = 15000,
        check = True,
    )

def build_discord_cmd(ctx: ReleaseCtx) -> ExecSpec:
    return exec_spec(
        cmd = ["sh", "-c", DISCORD_POST_SH],
        env = {
            "DISCORD_WEBHOOK_URL": secret("DISCORD_WEBHOOK_URL", optional = True),
            "DISCORD_PAYLOAD": json.encode({"content": ctx.discord_announcement}),
        },
        timeout_ms = 20000,
        check = True,
    )

# ── Guards & Reducers ────────────────────────────────────────────────────────

def has_error(ctx: ReleaseCtx, _ev: dict) -> bool:
    return ctx.error != ""

def should_post_discord(ctx: ReleaseCtx, _ev: dict) -> bool:
    return ctx.post_to_discord and ctx.discord_announcement.strip() != ""

def save_changelog(ctx: ReleaseCtx, ev: dict) -> ReleaseCtx:
    out = ev.get("output", {})
    raw = str(out.get("stdout", ""))
    return update(ctx, changelog_section = extract_changelog_section(raw, normalize_version(ctx)))

def save_commits(ctx: ReleaseCtx, ev: dict) -> ReleaseCtx:
    out = ev.get("output", {})
    return update(ctx, git_commits = str(out.get("stdout", "")).strip()[:16000])

def save_contributors(ctx: ReleaseCtx, ev: dict) -> ReleaseCtx:
    out = ev.get("output", {})
    if out.get("code", 0) != 0:
        return ctx
    return update(ctx, contributors = parse_contributors_json(str(out.get("stdout", "")), ctx.exclude_contributors))

def save_docs_catalog(ctx: ReleaseCtx, ev: dict) -> ReleaseCtx:
    out = ev.get("output", {})
    return update(ctx, docs_catalog = parse_docs_catalog(str(out.get("stdout", ""))))

def save_draft(ctx: ReleaseCtx, ev: dict) -> ReleaseCtx:
    draft = llm_structured(ev, ReleasePostDraft)
    slug = release_slug(ctx)
    return update(
        ctx,
        post_title = draft.title.strip(),
        post_description = draft.description.strip(),
        post_body_markdown = draft.body_markdown.strip(),
        discord_announcement = draft.discord_announcement.strip(),
        post_path = ctx.output_dir.rstrip("/") + "/" + slug + ".mdx",
        post_url = "https://starness.dev/releases/" + slug + "/",
    )

def record_written_post(ctx: ReleaseCtx, ev: dict) -> ReleaseCtx:
    out = ev.get("output", {})
    written = str(out.get("stdout", "")).strip()
    return update(ctx, post_path = written if written != "" else ctx.post_path)

def mark_discord_posted(ctx: ReleaseCtx, _ev: dict) -> ReleaseCtx:
    return update(ctx, discord_posted = True)

def record_error(ctx: ReleaseCtx, ev: dict) -> ReleaseCtx:
    return update(ctx, error = str(ev.get("error", "Unknown error")))

chart: StateChart = build_chart()
