from __future__ import annotations

import json
import subprocess
import tempfile
import unittest
from pathlib import Path

from unittest import mock

from starness_gepa import (
    StarnessEvalTask,
    StarnessGepaAdapter,
    make_starness_reflection_lm,
    summarize_atif_trajectory,
)


class TestStarnessGepaAdapter(unittest.TestCase):
    def test_summarize_atif_trajectory(self) -> None:
        atif = {
            "schema_version": "ATIF-v1.6",
            "steps": [
                {
                    "step_id": 1,
                    "source": "user",
                    "message": "Fix failing test",
                },
                {
                    "step_id": 2,
                    "source": "agent",
                    "message": "Running pytest",
                    "tool_calls": [{"tool_call_id": "c1", "function_name": "exec:pytest"}],
                    "extra": {"starness_state": "thinking"},
                },
            ],
        }
        summary = summarize_atif_trajectory(atif)
        self.assertIn("[step 1 | user] Fix failing test", summary)
        self.assertIn("[step 2 | agent | state=thinking]", summary)
        self.assertIn("tools=(exec:pytest)", summary)

    def test_mode_a_params_evaluates_and_builds_reflective_dataset(self) -> None:
        captured_cmds: list[list[str]] = []

        def fake_runner(cmd: list[str]) -> subprocess.CompletedProcess[str]:
            captured_cmds.append(cmd)
            out_idx = cmd.index("--out") + 1
            out_dir = Path(cmd[out_idx])
            atif_path = out_dir / "case_1" / "attempt_1" / "agent" / "trajectory.json"
            atif_path.parent.mkdir(parents=True, exist_ok=True)
            atif_path.write_text(
                json.dumps(
                    {
                        "schema_version": "ATIF-v1.6",
                        "steps": [
                            {
                                "step_id": 1,
                                "source": "agent",
                                "message": "Drafted reply.",
                                "extra": {"starness_state": "summarizing"},
                            }
                        ],
                    }
                ),
                encoding="utf-8",
            )
            stdout = json.dumps(
                {
                    "suites": [
                        {
                            "file": "demo_eval.star",
                            "report": {
                                "trials": [
                                    {
                                        "case_name": "case_1",
                                        "attempt": 1,
                                        "final_state": "completed",
                                        "status": "done",
                                        "score": 0.9,
                                        "cost_usd": 0.1,
                                        "duration_ms": 120,
                                        "rewards": {"quality": 0.9},
                                        "graders": [
                                            {"name": "quality", "score": 0.9, "feedback": "Concise."}
                                        ],
                                    }
                                ]
                            },
                        }
                    ]
                }
            )
            return subprocess.CompletedProcess(cmd, 0, stdout=stdout, stderr="")

        with tempfile.TemporaryDirectory() as tmp:
            eval_file = Path(tmp) / "demo_eval.star"
            eval_file.write_text("# eval\n", encoding="utf-8")

            adapter = StarnessGepaAdapter(
                eval_file=eval_file,
                mode="params",
                cost_penalty_weight=0.5,
                runner=fake_runner,
            )
            batch = [StarnessEvalTask(case_name="case_1")]
            candidate = {"system_prompt": "Be concise.", "min_auto_prob": "0.85"}

            res = adapter.evaluate(batch, candidate, capture_traces=True)
            self.assertEqual(len(res.scores), 1)
            # 0.9 - 0.5 * 0.1 = 0.85
            self.assertAlmostEqual(res.scores[0], 0.85, places=6)
            self.assertIn("--context", captured_cmds[0])
            ctx_val = json.loads(captured_cmds[0][captured_cmds[0].index("--context") + 1])
            self.assertEqual(ctx_val["system_prompt"], "Be concise.")
            self.assertAlmostEqual(ctx_val["min_auto_prob"], 0.85)

            refl = adapter.make_reflective_dataset(candidate, res, ["system_prompt"])
            self.assertIn("system_prompt", refl)
            self.assertEqual(len(refl["system_prompt"]), 1)
            self.assertIn("state=summarizing", refl["system_prompt"][0]["Generated Outputs"])
            self.assertIn("quality: Concise.", refl["system_prompt"][0]["Feedback"])

    def test_mode_b_chart_gate_rejects_broken_star_at_zero_eval_cost(self) -> None:
        calls: list[list[str]] = []

        def fake_runner(cmd: list[str]) -> subprocess.CompletedProcess[str]:
            calls.append(cmd)
            if cmd[1] == "check":
                return subprocess.CompletedProcess(
                    cmd, 1, stdout="", stderr="static typecheck failed: unknown StateId S.typo"
                )
            raise AssertionError("starness eval must not run when starness check fails")

        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = Path(tmp)
            chart_file = tmp_path / "app.star"
            eval_file = tmp_path / "app_eval.star"
            chart_file.write_text("# orig\n", encoding="utf-8")
            eval_file.write_text("# eval\n", encoding="utf-8")

            adapter = StarnessGepaAdapter(
                eval_file=eval_file,
                mode="chart",
                chart_file=chart_file,
                runner=fake_runner,
            )
            res = adapter.evaluate(
                [StarnessEvalTask(case_name="case_1")],
                {"chart.star": "broken starlark"},
                capture_traces=True,
            )
            self.assertEqual(res.scores, [0.0])
            self.assertEqual(len(calls), 1)
            self.assertEqual(calls[0][1], "check")

            refl = adapter.make_reflective_dataset({"chart.star": "broken"}, res, ["chart.star"])
            self.assertIn("unknown StateId S.typo", refl["chart.star"][0]["Feedback"])

    def test_starness_reflection_lm_extracts_reply_from_atif(self) -> None:
        def fake_run(cmd: list[str], **_kwargs: object) -> subprocess.CompletedProcess[str]:
            atif_path = Path(cmd[cmd.index("--atif") + 1])
            atif_path.write_text(
                json.dumps(
                    {
                        "schema_version": "ATIF-v1.6",
                        "steps": [
                            {"step_id": 1, "source": "user", "message": "Reflect"},
                            {"step_id": 2, "source": "agent", "message": "Improved system prompt."},
                        ],
                    }
                ),
                encoding="utf-8",
            )
            return subprocess.CompletedProcess(cmd, 0, stdout="", stderr="")

        lm = make_starness_reflection_lm("gpt-4o", starness_bin="starness")
        with mock.patch("starness_gepa.adapter.subprocess.run", side_effect=fake_run):
            reply = lm([{"role": "user", "content": "Propose a better prompt"}])
        self.assertEqual(reply, "Improved system prompt.")


if __name__ == "__main__":
    unittest.main()
