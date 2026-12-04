from __future__ import annotations

import json
import tempfile
import unittest
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

from starness_harbor import (
    StarnessInstalledAgent,
    build_starness_run_command,
    normalize_model_name,
    parse_atif_final_metrics,
)


@dataclass
class FakeEnvironment:
    commands: list[str] = field(default_factory=list)
    uploads: list[tuple[str, str]] = field(default_factory=list)
    atif_payload: str | None = None

    async def exec(self, command: str, env: dict[str, str] | None = None) -> dict[str, Any]:
        self.commands.append(command)
        return {"exit_code": 0, "stdout": "", "stderr": ""}

    async def upload_file(self, src: str, dst: str) -> None:
        self.uploads.append((src, dst))

    async def download_file(self, src: str, dst: str) -> None:
        if self.atif_payload is not None:
            Path(dst).write_text(self.atif_payload, encoding="utf-8")


@dataclass
class FakeAgentContext:
    n_input_tokens: int = 0
    n_output_tokens: int = 0
    n_cache_tokens: int = 0
    cost_usd: float = 0.0


class TestStarnessHarborAdapter(unittest.IsolatedAsyncioTestCase):
    def test_normalize_model_name_strips_known_provider_prefixes(self) -> None:
        self.assertEqual(normalize_model_name("anthropic/claude-sonnet-4-6"), "claude-sonnet-4-6")
        self.assertEqual(normalize_model_name("openai/gpt-5"), "gpt-5")
        self.assertEqual(normalize_model_name("custom-org/my-model"), "custom-org/my-model")
        self.assertEqual(
            normalize_model_name("anthropic/claude-sonnet-4-6", strip_provider_prefix=False),
            "anthropic/claude-sonnet-4-6",
        )
        self.assertIsNone(normalize_model_name(None))

    def test_build_starness_run_command_context_and_budget(self) -> None:
        cmd = build_starness_run_command(
            chart_path="/opt/starness/harness.star",
            instruction="Fix the failing test in app.py",
            model_name="claude-sonnet-4-6",
            max_cost_usd=1.5,
        )
        self.assertIn("starness run --async /opt/starness/harness.star", cmd)
        self.assertIn("--atif /logs/agent/trajectory.json", cmd)
        self.assertIn("--max-cost-usd 1.5", cmd)
        self.assertIn("Fix the failing test in app.py", cmd)
        self.assertIn("claude-sonnet-4-6", cmd)

    def test_parse_atif_final_metrics(self) -> None:
        payload = json.dumps(
            {
                "schema_version": "ATIF-v1.6",
                "final_metrics": {
                    "total_prompt_tokens": 1200,
                    "total_completion_tokens": 350,
                    "total_cached_tokens": 400,
                    "total_cost_usd": 0.042,
                    "total_steps": 6,
                },
            }
        )
        metrics = parse_atif_final_metrics(payload)
        self.assertEqual(
            metrics,
            {
                "n_input_tokens": 1200,
                "n_output_tokens": 350,
                "n_cache_tokens": 400,
                "cost_usd": 0.042,
                "total_steps": 6,
            },
        )

    async def test_installed_agent_uploads_chart_runs_and_populates_context(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            chart_file = tmp_path / "harness.star"
            chart_file.write_text("# dummy chart\n", encoding="utf-8")
            fake_bin = tmp_path / "starness"
            fake_bin.write_text("#!/bin/sh\n", encoding="utf-8")

            env = FakeEnvironment(
                atif_payload=json.dumps(
                    {
                        "schema_version": "ATIF-v1.6",
                        "final_metrics": {
                            "total_prompt_tokens": 500,
                            "total_completion_tokens": 100,
                            "total_cached_tokens": 50,
                            "total_cost_usd": 0.015,
                            "total_steps": 3,
                        },
                    }
                )
            )
            ctx = FakeAgentContext()

            agent = StarnessInstalledAgent(
                logs_dir=tmp_path / "logs",
                model_name="anthropic/claude-sonnet-4-6",
                chart=str(chart_file),
                max_cost_usd=2.0,
                starness_bin_path=str(fake_bin),
            )
            await agent.install(env)
            await agent.run("Solve the task", env, ctx)

            self.assertTrue(any(dst == "/usr/local/bin/starness" for _, dst in env.uploads))
            self.assertTrue(any(dst == "/opt/starness/harness.star" for _, dst in env.uploads))
            self.assertTrue(any("--atif /logs/agent/trajectory.json" in c for c in env.commands))
            self.assertEqual(ctx.n_input_tokens, 500)
            self.assertEqual(ctx.n_output_tokens, 100)
            self.assertEqual(ctx.n_cache_tokens, 50)
            self.assertAlmostEqual(ctx.cost_usd, 0.015, places=9)


if __name__ == "__main__":
    unittest.main()
