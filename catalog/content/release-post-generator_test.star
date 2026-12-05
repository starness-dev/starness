# Offline deterministic tests for `catalog/content/release-post-generator.star` using `@starness/test`.
#
# Run with:
#   starness check catalog/content/release-post-generator_test.star
#   starness test catalog/content/release-post-generator_test.star

load("release-post-generator.star", "S", "chart", "render_mdx_document")
load(
    "@starness/test",
    "assert_context",
    "assert_context_where",
    "assert_invoked",
    "assert_not_visited",
    "assert_output",
    "assert_terminal",
    "assert_visited",
    "scenario",
    "stub_cmd",
    "stub_llm",
    "suite",
)

SAMPLE_CHANGELOG = """# Changelog

## [0.1.5](https://github.com/starness-dev/starness/compare/v0.1.4...v0.1.5) (2026-12-05)

### Features

* **starlark:** add release post workflow automation

## [0.1.4](https://github.com/starness-dev/starness/compare/v0.1.3...v0.1.4) (2026-12-04)

### Features

* **starlark:** add @starness/test
"""

SAMPLE_COMMITS = "- abc1234 feat(starlark): add release post workflow automation"

SAMPLE_COMPARE_JSON = json.encode({
    "commits": [
        {"author": {"login": "floodfx"}},
        {"author": {"login": "octocat"}},
        {"author": {"login": "alice"}},
        {"author": {"login": "github-actions[bot]"}},
        {"author": {"login": "floodfx"}},
    ],
})

SAMPLE_SOLO_COMPARE_JSON = json.encode({
    "commits": [
        {"author": {"login": "floodfx"}},
        {"author": {"login": "github-actions[bot]"}},
    ],
})

SAMPLE_DOCS_RAW = """===FILE:docs/src/content/docs/core/statecharts.mdx
---
title: Statechart DSL
description: Hierarchical states, parallel regions, and history.
---
===FILE:docs/src/content/docs/modules/llm.mdx
---
title: "@starness/llm"
description: Structured outputs, tool loops, and prompt caching.
---
"""

SAMPLE_DRAFT = {
    "title": "Starness v0.1.5 — Automated Release Posts",
    "description": "Starness v0.1.5 introduces automated release post generation and new DSL ergonomics.",
    "body_markdown": "Starness v0.1.5 ships automated release posts.\n\n## Highlights\n\n### Automated Release Posts\n\nRead the [Statechart DSL](/core/statecharts/) guide.",
    "discord_announcement": "Starness v0.1.5 is out with automated release posts and DSL improvements. Read the release notes: https://starness.dev/releases/v0-1-5/",
}

BASE_CONTEXT = {
    "tag": "v0.1.5",
    "version": "0.1.5",
    "release_date": "2026-12-05",
    "previous_tag": "v0.1.4",
}

tests = suite(
    machine = chart,
    scenarios = [
        scenario(
            name = "generates_release_post_with_top_install_and_contributors",
            context = BASE_CONTEXT,
            stubs = [
                stub_cmd("changelog", stdout = SAMPLE_CHANGELOG),
                stub_cmd("commits", stdout = SAMPLE_COMMITS),
                stub_cmd("contributors", stdout = SAMPLE_COMPARE_JSON),
                stub_cmd("docs_catalog", stdout = SAMPLE_DOCS_RAW),
                stub_llm(S.drafting, output = SAMPLE_DRAFT),
                stub_cmd(S.writing, stdout = "docs/src/content/docs/releases/v0-1-5.mdx"),
            ],
            expect = [
                assert_terminal(S.published),
                assert_output({"status": "published"}),
                assert_visited([S.gathering, S.drafting, S.writing, S.published]),
                assert_not_visited([S.announcing_discord, S.failed]),
                assert_context(
                    post_path = "docs/src/content/docs/releases/v0-1-5.mdx",
                    post_url = "https://starness.dev/releases/v0-1-5/",
                    contributors = ["alice", "octocat"],
                    discord_posted = False,
                ),
                assert_invoked(
                    S.drafting,
                    times = 1,
                    check = lambda call: call.kind == "llm"
                        and call.model == "gemini-4-neon"
                        and "Starness v0.1.5" in call.prompt
                        and "/core/statecharts/" in call.prompt
                        and "add @starness/test" not in call.prompt,
                    label = "invoked gemini-4-neon with isolated changelog section and parsed docs catalog",
                ),
                assert_invoked(
                    S.writing,
                    times = 1,
                    check = lambda call: call.kind == "exec"
                        and call.cmd[0] == "sh"
                        and "POST_PATH" in call.env_keys
                        and "POST_CONTENT" in call.env_keys,
                    label = "wrote MDX file via portable POSIX sh",
                ),
                assert_context_where(
                    lambda ctx: render_mdx_document(ctx).find("<Tabs>")
                        < render_mdx_document(ctx).find("## Highlights")
                        and "## Thanks to 2 contributors!" in render_mdx_document(ctx)
                        and "- [@alice](https://github.com/alice)" in render_mdx_document(ctx)
                        and "- [@octocat](https://github.com/octocat)" in render_mdx_document(ctx)
                        and "floodfx" not in render_mdx_document(ctx)
                        and "github-actions[bot]" not in render_mdx_document(ctx),
                    label = "rendered tabbed install commands at top and bulleted external contributors at bottom",
                ),
            ],
        ),
        scenario(
            name = "omits_contributors_section_when_only_excluded_maintainer_committed",
            context = BASE_CONTEXT,
            stubs = [
                stub_cmd("changelog", stdout = SAMPLE_CHANGELOG),
                stub_cmd("commits", stdout = SAMPLE_COMMITS),
                stub_cmd("contributors", stdout = SAMPLE_SOLO_COMPARE_JSON),
                stub_cmd("docs_catalog", stdout = SAMPLE_DOCS_RAW),
                stub_llm(S.drafting, output = SAMPLE_DRAFT),
                stub_cmd(S.writing, stdout = "docs/src/content/docs/releases/v0-1-5.mdx"),
            ],
            expect = [
                assert_terminal(S.published),
                assert_context(contributors = []),
                assert_context_where(
                    lambda ctx: "Thanks to" not in render_mdx_document(ctx)
                        and "floodfx" not in render_mdx_document(ctx),
                    label = "omitted contributors section when no external contributors were present",
                ),
            ],
        ),
        scenario(
            name = "posts_concise_discord_summary_when_enabled",
            context = {
                "tag": "v0.1.5",
                "version": "0.1.5",
                "release_date": "2026-12-05",
                "previous_tag": "v0.1.4",
                "post_to_discord": True,
            },
            stubs = [
                stub_cmd("changelog", stdout = SAMPLE_CHANGELOG),
                stub_cmd("commits", stdout = SAMPLE_COMMITS),
                stub_cmd("contributors", stdout = SAMPLE_COMPARE_JSON),
                stub_cmd("docs_catalog", stdout = SAMPLE_DOCS_RAW),
                stub_llm(S.drafting, output = SAMPLE_DRAFT),
                stub_cmd(S.writing, stdout = "docs/src/content/docs/releases/v0-1-5.mdx"),
                stub_cmd(S.announcing_discord, stdout = ""),
            ],
            expect = [
                assert_terminal(S.published),
                assert_visited([S.gathering, S.drafting, S.writing, S.announcing_discord, S.published]),
                assert_context(discord_posted = True),
                assert_invoked(
                    S.announcing_discord,
                    times = 1,
                    check = lambda call: call.kind == "exec"
                        and call.cmd[0] == "sh"
                        and "DISCORD_WEBHOOK_URL" in call.env_keys
                        and "DISCORD_PAYLOAD" in call.env_keys,
                    label = "posted JSON-encoded Discord summary via curl with secret webhook env key",
                ),
                assert_context_where(
                    lambda ctx: "https://starness.dev/releases/v0-1-5/" in ctx.discord_announcement,
                    label = "Discord announcement links to release post",
                ),
            ],
        ),
        scenario(
            name = "routes_to_failed_when_commits_branch_errors",
            context = BASE_CONTEXT,
            stubs = [
                stub_cmd("changelog", stdout = SAMPLE_CHANGELOG),
                stub_cmd("commits", error = "git log failed"),
                stub_cmd("contributors", stdout = SAMPLE_COMPARE_JSON),
                stub_cmd("docs_catalog", stdout = SAMPLE_DOCS_RAW),
            ],
            expect = [
                assert_terminal(S.failed),
                assert_output({"status": "failed"}),
                assert_not_visited([S.drafting, S.writing]),
                assert_context_where(
                    lambda ctx: "git log failed" in ctx.error,
                    label = "captured gather branch error in ctx.error",
                ),
            ],
        ),
        scenario(
            name = "routes_to_failed_when_llm_draft_errors",
            context = BASE_CONTEXT,
            stubs = [
                stub_cmd("changelog", stdout = SAMPLE_CHANGELOG),
                stub_cmd("commits", stdout = SAMPLE_COMMITS),
                stub_cmd("contributors", stdout = SAMPLE_COMPARE_JSON),
                stub_cmd("docs_catalog", stdout = SAMPLE_DOCS_RAW),
                stub_llm(S.drafting, error = "Gemini quota exceeded"),
            ],
            expect = [
                assert_terminal(S.failed),
                assert_not_visited([S.writing, S.announcing_discord]),
                assert_context_where(
                    lambda ctx: "Gemini quota exceeded" in ctx.error,
                    label = "captured LLM drafting error in ctx.error",
                ),
            ],
        ),
    ],
)
