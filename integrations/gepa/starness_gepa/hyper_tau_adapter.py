"""GEPA ``GEPAAdapter`` backed by ``sierra-research/hyper-tau-bench`` (``tau2 hyper-tau``).

Supports both:
- **Mode A (``mode="params"``):** Evolves ``HyperTauCtx`` fields (e.g., prompts, turn caps,
  recovery limits) passed via ``STARNESS_EXTRA_CONTEXT=<json>``.
- **Mode B (``mode="chart"``):** Evolves the full ``.star`` Developer harness file itself,
  gated by ``starness check`` + ``starness test`` at $0 cost before launching Docker trials.
"""

from __future__ import annotations

import json
import os
import re
import shutil
import subprocess
import tempfile
from collections import Counter
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Callable, Sequence

from .adapter import (
    EvaluationBatch,
    GEPAAdapter,
    StarnessTrialTrace,
    _coerce_param_value,
)

_RECORDING_RE = re.compile(r"Saved Hyper-τ recording to\s+(\S+\.json)")


@dataclass(frozen=True)
class HyperTauTask:
    """One Hyper-τ task ID (e.g. ``002_airline_plus_...``) for GEPA train/val splits."""

    task_id: str
    domain: str = ""
    tier: str = ""


class StarnessHyperTauGepaAdapter(GEPAAdapter):
    """GEPA adapter that evaluates Starness Developer harnesses on Hyper-τ."""

    def __init__(
        self,
        *,
        chart_file: str | Path,
        test_file: str | Path | None = None,
        bench_dir: str | Path = "benchmarks/hyper-tau-bench",
        routing_file: str | Path | None = None,
        developer_llm: str | None = None,
        agent_llm: str | None = None,
        user_llm: str | None = None,
        client_llm: str | None = None,
        inner_max_workers: int | None = 10,
        sandbox_timeout_sec: int = 600,
        max_cost_usd: float = 2.0,
        mode: str = "chart",
        chart_component_key: str = "chart.star",
        starness_bin: str = "starness",
        uv_bin: str = "uv",
        base_context: dict[str, Any] | None = None,
        runner: Callable[
            [list[str], Path | None, dict[str, str] | None],
            subprocess.CompletedProcess[str],
        ]
        | None = None,
    ) -> None:
        if mode not in {"params", "chart"}:
            raise ValueError(f"mode must be 'params' or 'chart', got {mode!r}")

        self.chart_file = Path(chart_file).expanduser().resolve()
        self.test_file = Path(test_file).expanduser().resolve() if test_file else None
        self.bench_dir = Path(bench_dir).expanduser().resolve()
        self.repo_dir = self.bench_dir / ".repo"
        self.run_starness_py = self.bench_dir / "run_starness.py"
        self.routing_file = (
            Path(routing_file).expanduser().resolve()
            if routing_file
            else (self.bench_dir / "model_routing.local.toml")
        )
        self.developer_llm = developer_llm
        self.agent_llm = agent_llm
        self.user_llm = user_llm
        self.client_llm = client_llm
        self.inner_max_workers = inner_max_workers
        self.sandbox_timeout_sec = sandbox_timeout_sec
        self.max_cost_usd = max_cost_usd
        self.mode = mode
        self.chart_component_key = chart_component_key
        self.starness_bin = starness_bin
        self.uv_bin = uv_bin
        self.base_context = dict(base_context or {})
        self._run_cmd = runner or self._default_runner
        self._eval_counter = 0

    @staticmethod
    def _default_runner(
        cmd: list[str],
        cwd: Path | None,
        env: dict[str, str] | None,
    ) -> subprocess.CompletedProcess[str]:
        return subprocess.run(
            cmd,
            cwd=str(cwd) if cwd else None,
            env=env,
            capture_output=True,
            text=True,
            check=False,
        )

    def evaluate(
        self,
        batch: Sequence[HyperTauTask],
        candidate: dict[str, str],
        capture_traces: bool = False,
    ) -> EvaluationBatch:
        self._eval_counter += 1
        with tempfile.TemporaryDirectory(prefix="starness_hyper_tau_gepa_") as tmp:
            tmp_dir = Path(tmp)
            chart_path = self.chart_file
            extra_context = dict(self.base_context)

            if self.mode == "params":
                for k, v in candidate.items():
                    extra_context[k] = _coerce_param_value(v)
            else:
                gate_err, staged_chart = self._stage_and_gate_chart(tmp_dir, candidate)
                if gate_err is not None:
                    traces = (
                        [
                            StarnessTrialTrace(
                                case_name=t.task_id,
                                score=0.0,
                                raw_reward=0.0,
                                cost_usd=0.0,
                                duration_ms=0,
                                final_state="",
                                status="gate_failed",
                                gate_error=gate_err,
                            )
                            for t in batch
                        ]
                        if capture_traces
                        else None
                    )
                    return EvaluationBatch(
                        outputs=[{"gate_error": gate_err} for _ in batch],
                        scores=[0.0 for _ in batch],
                        trajectories=traces,
                    )
                assert staged_chart is not None
                chart_path = staged_chart

            outputs: list[Any] = []
            scores: list[float] = []
            traces: list[StarnessTrialTrace] | None = [] if capture_traces else None

            for task in batch:
                env = dict(os.environ)
                if self.inner_max_workers is not None:
                    env.setdefault("TAU2_HYPER_INNER_MAX_WORKERS", str(self.inner_max_workers))
                env["TAU2_MODEL_ROUTING"] = str(self.routing_file)
                env["STARNESS_CHART_PATH"] = str(chart_path)
                env["STARNESS_MAX_COST_USD"] = str(self.max_cost_usd)
                if extra_context:
                    env["STARNESS_EXTRA_CONTEXT"] = json.dumps(
                        extra_context, ensure_ascii=False
                    )

                cmd = [
                    self.uv_bin,
                    "run",
                    "python",
                    str(self.run_starness_py),
                    task.task_id,
                    "--developer-harness",
                    "starness",
                    "--sandbox-timeout",
                    str(self.sandbox_timeout_sec),
                    "--no-display",
                ]
                if self.developer_llm:
                    cmd.extend(["--developer-llm", self.developer_llm])
                if self.agent_llm:
                    cmd.extend(["--agent-llm", self.agent_llm])
                if self.user_llm:
                    cmd.extend(["--user-llm", self.user_llm])
                if self.client_llm:
                    cmd.extend(["--client-llm", self.client_llm])
                proc = self._run_cmd(cmd, self.repo_dir, env)
                tr = self._load_recording_trace(task.task_id, proc)
                outputs.append(
                    {
                        "task_id": task.task_id,
                        "reward": tr.raw_reward,
                        "score": tr.score,
                        "status": tr.status,
                        "error": tr.error,
                    }
                )
                scores.append(tr.score)
                if traces is not None:
                    traces.append(tr)

            return EvaluationBatch(outputs=outputs, scores=scores, trajectories=traces)

    def make_reflective_dataset(
        self,
        candidate: dict[str, str],
        eval_batch: EvaluationBatch,
        components_to_update: Sequence[str],
    ) -> dict[str, list[dict[str, Any]]]:
        traces: Sequence[StarnessTrialTrace] = eval_batch.trajectories or []
        dataset: dict[str, list[dict[str, Any]]] = {}

        for comp in components_to_update:
            records: list[dict[str, Any]] = []
            for tr in traces:
                if tr.gate_error:
                    fb = (
                        "Static/offline safety gate failed before Docker ran ($0 spent):\n"
                        + tr.gate_error
                    )
                else:
                    fb_parts = [
                        f"task={tr.case_name}, final_reward={tr.raw_reward:.3f}, status={tr.status}"
                    ]
                    for k, v in tr.feedback.items():
                        if v:
                            fb_parts.append(f"[{k}]\n{v}")
                    if tr.error:
                        fb_parts.append(f"[error]\n{tr.error}")
                    fb = "\n".join(fb_parts)

                records.append(
                    {
                        "Inputs": {"task_id": tr.case_name},
                        "Generated Outputs": tr.trajectory_summary or f"status={tr.status}",
                        "Feedback": fb,
                        "Score": tr.score,
                    }
                )
            dataset[comp] = records

        return dataset

    def _stage_and_gate_chart(
        self,
        tmp_dir: Path,
        candidate: dict[str, str],
    ) -> tuple[str | None, Path | None]:
        new_src = candidate.get(self.chart_component_key)
        if not new_src:
            return f"candidate missing `{self.chart_component_key}` source", None

        work_dir = tmp_dir / "staged"
        work_dir.mkdir(parents=True, exist_ok=True)
        staged_chart = work_dir / self.chart_file.name
        staged_chart.write_text(new_src, encoding="utf-8")

        check_files = [str(staged_chart)]
        staged_test: Path | None = None
        if self.test_file is not None and self.test_file.is_file():
            staged_test = work_dir / self.test_file.name
            shutil.copy2(self.test_file, staged_test)
            check_files.append(str(staged_test))

        check_proc = self._run_cmd([self.starness_bin, "check", *check_files], None, None)
        if check_proc.returncode != 0:
            msg = (check_proc.stderr or check_proc.stdout).strip()
            return f"starness check failed:\n{msg}", None

        if staged_test is not None:
            test_proc = self._run_cmd([self.starness_bin, "test", str(staged_test)], None, None)
            if test_proc.returncode != 0:
                msg = (test_proc.stdout + "\n" + test_proc.stderr).strip()
                return f"starness test failed:\n{msg}", None

        return None, staged_chart

    def _load_recording_trace(
        self,
        task_id: str,
        proc: subprocess.CompletedProcess[str],
    ) -> StarnessTrialTrace:
        combined = (proc.stdout or "") + "\n" + (proc.stderr or "")
        match = _RECORDING_RE.search(combined)
        if not match:
            return StarnessTrialTrace(
                case_name=task_id,
                score=0.0,
                raw_reward=0.0,
                cost_usd=0.0,
                duration_ms=0,
                final_state="",
                status="missing_recording",
                error=f"Hyper-τ recording path not found (exit={proc.returncode}): {combined[-1000:]}",
            )

        rec_path = Path(match.group(1))
        if not rec_path.is_file():
            return StarnessTrialTrace(
                case_name=task_id,
                score=0.0,
                raw_reward=0.0,
                cost_usd=0.0,
                duration_ms=0,
                final_state="",
                status="missing_recording",
                error=f"Recording file does not exist: {rec_path}",
            )

        data = json.loads(rec_path.read_text(encoding="utf-8"))
        res = data.get("result") or {}
        final_reward = float(res.get("final_test_reward") or 0.0)
        quality_reward = float(res.get("final_quality_reward") or 0.0)
        perf_penalty = float(res.get("performance_penalty") or 0.0)
        outer_steps = int(res.get("total_outer_steps") or 0)
        perf = res.get("performance_details") or {}
        credits = perf.get("credit_summary") or {}

        events = data.get("events") or []
        state_counts: Counter[str] = Counter()
        tool_errors: list[str] = []
        for ev in events:
            if ev.get("type") != "sandbox_step":
                continue
            payload = ev.get("data", ev)
            for tc in payload.get("tool_calls") or []:
                state_name = str(tc.get("name") or "").split(":")[0]
                if state_name:
                    state_counts[state_name] += 1
            for tr in payload.get("tool_results") or []:
                txt = str(tr.get("result") or "")
                if (
                    '"is_error": true' in txt
                    or '"code": 1' in txt
                    or '"code": 2' in txt
                    or "[ERROR]" in txt
                ):
                    tool_errors.append(txt[:240])

        eval_errors: list[str] = []
        for line in combined.splitlines():
            if "Error evaluating test task" in line:
                eval_errors.append(line.strip()[-220:])
                if len(eval_errors) >= 5:
                    break

        feedback: dict[str, str] = {
            "score_breakdown": (
                f"quality={quality_reward:.3f}, perf_penalty={perf_penalty:.3f}, "
                f"mean_credits={credits.get('mean_credits', 0.0):.4f}/"
                f"{credits.get('budget', 0.0):.4f}, outer_steps={outer_steps}"
            ),
            "state_visits": json.dumps(dict(state_counts), sort_keys=True),
        }
        if tool_errors:
            feedback["sandbox_tool_errors"] = "\n".join(tool_errors[:5])
        if eval_errors:
            feedback["held_out_eval_errors"] = "\n".join(eval_errors)

        summary = (
            f"outer_steps={outer_steps}, states={dict(state_counts)}, "
            f"final_reward={final_reward:.3f}"
        )
        return StarnessTrialTrace(
            case_name=task_id,
            score=final_reward,
            raw_reward=final_reward,
            cost_usd=0.0,
            duration_ms=0,
            final_state="",
            status="passed" if final_reward >= 0.5 else "failed",
            rewards={
                "final_test_reward": final_reward,
                "final_quality_reward": quality_reward,
                "performance_penalty": perf_penalty,
            },
            feedback=feedback,
            trajectory_summary=summary,
            error=eval_errors[0] if eval_errors else None,
        )
