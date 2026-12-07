"""Offline unit tests for `StarnessHyperTauGepaAdapter`."""

from __future__ import annotations

import json
import subprocess
from pathlib import Path

import pytest

from starness_gepa import (
    HyperTauTask,
    StarnessHyperTauGepaAdapter,
    make_starness_chart_reflection_lm,
)


def _proc(returncode: int = 0, stdout: str = "", stderr: str = "") -> subprocess.CompletedProcess[str]:
    return subprocess.CompletedProcess(args=[], returncode=returncode, stdout=stdout, stderr=stderr)


def test_chart_gate_failure_short_circuits_before_docker(tmp_path: Path) -> None:
    chart = tmp_path / "v1_hyper_tau_dev.star"
    chart.write_text("# valid\n", encoding="utf-8")
    calls: list[list[str]] = []

    def fake_runner(cmd, cwd, env):
        calls.append(cmd)
        if cmd[1] == "check":
            return _proc(1, stderr="static typecheck failed: unknown state S.bogus")
        raise AssertionError(f"should not run {cmd} after gate failure")

    adapter = StarnessHyperTauGepaAdapter(
        chart_file=chart,
        mode="chart",
        runner=fake_runner,
    )
    batch = [HyperTauTask("002_airline_plus_construction_core_evidence_seeded_performance_hard")]
    res = adapter.evaluate(batch, {"chart.star": "broken"}, capture_traces=True)

    assert len(calls) == 1
    assert res.scores == [0.0]
    assert res.trajectories is not None
    assert res.trajectories[0].status == "gate_failed"
    assert "unknown state S.bogus" in (res.trajectories[0].gate_error or "")

    refl = adapter.make_reflective_dataset({"chart.star": "broken"}, res, ["chart.star"])
    assert "$0 spent" in refl["chart.star"][0]["Feedback"]


def test_recording_parsing_and_reflective_dataset(tmp_path: Path) -> None:
    chart = tmp_path / "v1_hyper_tau_dev.star"
    chart.write_text("# valid\n", encoding="utf-8")
    rec_file = tmp_path / "002_recording.json"
    rec_file.write_text(
        json.dumps(
            {
                "result": {
                    "final_test_reward": 0.299,
                    "final_quality_reward": 0.299,
                    "performance_penalty": 0.0,
                    "total_outer_steps": 50,
                    "performance_details": {
                        "credit_summary": {"mean_credits": 0.0, "budget": 0.022}
                    },
                },
                "events": [
                    {
                        "type": "sandbox_step",
                        "data": {
                            "tool_calls": [{"name": "recovering:__starness_builtin_decide__"}],
                            "tool_results": [{"result": '{"code": 1, "stderr": "boom"}'}],
                        },
                    },
                    {
                        "type": "sandbox_step",
                        "data": {
                            "tool_calls": [{"name": "verify_tools:__starness_builtin_batch__"}],
                            "tool_results": [{"result": '{"is_error": false}'}],
                        },
                    },
                ],
            }
        ),
        encoding="utf-8",
    )

    def fake_runner(cmd, cwd, env):
        if cmd[0] == "starness":
            return _proc(0, stdout="OK\n")
        assert env is not None
        assert env["STARNESS_MAX_COST_USD"] == "2.0"
        return _proc(
            0,
            stdout=f"Saved Hyper-τ recording to {rec_file}\nFinal test reward: 0.299\n",
        )

    adapter = StarnessHyperTauGepaAdapter(
        chart_file=chart,
        mode="chart",
        max_cost_usd=2.0,
        runner=fake_runner,
    )
    batch = [HyperTauTask("002_airline_plus_construction_core_evidence_seeded_performance_hard")]
    res = adapter.evaluate(batch, {"chart.star": "# ok\n"}, capture_traces=True)

    assert res.scores == [0.299]
    assert res.trajectories is not None
    tr = res.trajectories[0]
    assert tr.feedback["state_visits"] == '{"recovering": 1, "verify_tools": 1}'
    assert "sandbox_tool_errors" in tr.feedback

    refl = adapter.make_reflective_dataset({"chart.star": "# ok\n"}, res, ["chart.star"])
    fb = refl["chart.star"][0]["Feedback"]
    assert "quality=0.299" in fb
    assert '"recovering": 1' in fb


def test_chart_reflection_lm_requires_explicit_or_env_model(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.delenv("STARNESS_REFLECTION_MODEL", raising=False)
    monkeypatch.delenv("STARNESS_GEPA_MODEL", raising=False)
    with pytest.raises(ValueError, match="requires `model`"):
        make_starness_chart_reflection_lm()

    monkeypatch.setenv("STARNESS_REFLECTION_MODEL", "custom-model")
    lm = make_starness_chart_reflection_lm()
    assert callable(lm)
