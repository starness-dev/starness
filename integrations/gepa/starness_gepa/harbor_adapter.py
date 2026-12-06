"""GEPA ``GEPAAdapter`` backed by ``harbor run`` (for Terminal-Bench & containerized benchmarks).

Supports both:
- **Mode A (``mode="params"``):** Evolves ``Ctx`` fields (e.g. ``system_prompt``) passed to
  ``StarnessHostAgent`` via ``--ak extra_context=<json>``.
- **Mode B (``mode="chart"``):** Evolves the full ``.star`` harness file itself, gated by
  ``starness check`` + ``starness test`` at $0 cost before launching Harbor Docker trials.
"""

from __future__ import annotations

import json
import shutil
import subprocess
import tempfile
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Callable, Sequence

from .adapter import (
    EvaluationBatch,
    GEPAAdapter,
    StarnessTrialTrace,
    _coerce_param_value,
    summarize_atif_trajectory,
)


@dataclass(frozen=True)
class HarborTask:
    """One Harbor benchmark task name (e.g. ``fix-git``) for GEPA train/val splits."""

    task_name: str
    difficulty: str = ""


class StarnessHarborGepaAdapter(GEPAAdapter):
    """GEPA adapter that evaluates Starness harnesses via ``harbor run``."""

    def __init__(
        self,
        *,
        dataset: str = "terminal-bench@2.0",
        chart_file: str | Path,
        test_file: str | Path | None = None,
        model: str = "openai/gpt-5.4-mini",
        mode: str = "params",
        chart_component_key: str = "chart.star",
        harbor_bin: str = "harbor",
        starness_bin: str = "starness",
        agent_import: str = "starness_harbor:StarnessHostAgent",
        environment: str = "docker",
        concurrency: int = 2,
        max_cost_usd: float | None = 0.75,
        cost_penalty_weight: float = 0.0,
        base_context: dict[str, Any] | None = None,
        jobs_root: str | Path | None = None,
        runner: Callable[[list[str]], subprocess.CompletedProcess[str]] | None = None,
    ) -> None:
        if mode not in {"params", "chart"}:
            raise ValueError(f"mode must be 'params' or 'chart', got {mode!r}")

        self.dataset = dataset
        self.chart_file = Path(chart_file).expanduser().resolve()
        self.test_file = Path(test_file).expanduser().resolve() if test_file else None
        self.model = model
        self.mode = mode
        self.chart_component_key = chart_component_key
        self.harbor_bin = harbor_bin
        self.starness_bin = starness_bin
        self.agent_import = agent_import
        self.environment = environment
        self.concurrency = concurrency
        self.max_cost_usd = max_cost_usd
        self.cost_penalty_weight = cost_penalty_weight
        self.base_context = dict(base_context or {})
        self.jobs_root = Path(jobs_root).expanduser().resolve() if jobs_root else None
        self._run_cmd = runner or self._default_runner
        self._eval_counter = 0

    @staticmethod
    def _default_runner(cmd: list[str]) -> subprocess.CompletedProcess[str]:
        return subprocess.run(cmd, capture_output=True, text=True, check=False)

    def evaluate(
        self,
        batch: Sequence[HarborTask],
        candidate: dict[str, str],
        capture_traces: bool = False,
    ) -> EvaluationBatch:
        self._eval_counter += 1
        with tempfile.TemporaryDirectory(prefix="starness_harbor_gepa_") as tmp:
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
                                case_name=t.task_name,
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

            jobs_dir = self.jobs_root if self.jobs_root is not None else (tmp_dir / "jobs")
            jobs_dir.mkdir(parents=True, exist_ok=True)
            job_name = f"gepa_eval_{self._eval_counter:03d}"

            cmd: list[str] = [
                self.harbor_bin,
                "run",
                "-d",
                self.dataset,
                "-a",
                self.agent_import,
                "--ak",
                f"chart={chart_path}",
                "--ak",
                f"starness_bin={self.starness_bin}",
                "-m",
                self.model,
                "-e",
                self.environment,
                "-n",
                str(self.concurrency),
                "-o",
                str(jobs_dir),
                "--job-name",
                job_name,
                "-q",
            ]
            if self.max_cost_usd is not None:
                cmd.extend(["--ak", f"max_cost_usd={self.max_cost_usd}"])
            if extra_context:
                cmd.extend(["--ak", f"extra_context={json.dumps(extra_context, ensure_ascii=False)}"])
            for task in batch:
                cmd.extend(["-i", task.task_name])

            proc = self._run_cmd(cmd)
            job_dir = jobs_dir / job_name

            outputs: list[Any] = []
            scores: list[float] = []
            traces: list[StarnessTrialTrace] | None = [] if capture_traces else None

            for task in batch:
                tr = self._load_trial_trace(job_dir, task.task_name, proc)
                outputs.append(
                    {
                        "task_name": task.task_name,
                        "reward": tr.raw_reward,
                        "score": tr.score,
                        "cost_usd": tr.cost_usd,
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
                        "Static/offline safety gate failed before Harbor ran ($0 spent):\n"
                        + tr.gate_error
                    )
                else:
                    fb_parts = [
                        f"task={tr.case_name}, reward={tr.raw_reward:.3f}, "
                        f"cost_usd=${tr.cost_usd:.4f}, status={tr.status}"
                    ]
                    for k, v in tr.feedback.items():
                        if v:
                            fb_parts.append(f"[{k}]\n{v}")
                    if tr.error:
                        fb_parts.append(f"[error]\n{tr.error}")
                    fb = "\n".join(fb_parts)

                records.append(
                    {
                        "Inputs": {"task_name": tr.case_name},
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

        check_proc = self._run_cmd([self.starness_bin, "check", *check_files])
        if check_proc.returncode != 0:
            msg = (check_proc.stderr or check_proc.stdout).strip()
            return f"starness check failed:\n{msg}", None

        if staged_test is not None:
            test_proc = self._run_cmd([self.starness_bin, "test", str(staged_test)])
            if test_proc.returncode != 0:
                msg = (test_proc.stdout + "\n" + test_proc.stderr).strip()
                return f"starness test failed:\n{msg}", None

        return None, staged_chart

    def _load_trial_trace(
        self,
        job_dir: Path,
        task_name: str,
        proc: subprocess.CompletedProcess[str],
    ) -> StarnessTrialTrace:
        matches = sorted(job_dir.glob(f"{task_name}__*/result.json"))
        if not matches:
            err = (proc.stderr or proc.stdout).strip()[:800]
            return StarnessTrialTrace(
                case_name=task_name,
                score=0.0,
                raw_reward=0.0,
                cost_usd=0.0,
                duration_ms=0,
                final_state="",
                status="missing_result",
                error=f"harbor trial result not found for `{task_name}` (exit={proc.returncode}): {err}",
            )

        trial_dir = matches[-1].parent
        data = json.loads(matches[-1].read_text(encoding="utf-8"))
        vr = data.get("verifier_result") or {}
        rewards = vr.get("rewards") or {}
        raw_reward = float(rewards.get("reward", 0.0)) if rewards else 0.0
        ar = data.get("agent_result") or {}
        cost_usd = float(ar.get("cost_usd") or 0.0)
        penalized_score = max(0.0, raw_reward - self.cost_penalty_weight * cost_usd)

        exc = data.get("exception_info")
        error = str(exc.get("exception_message") or exc) if isinstance(exc, dict) else None

        trajectory_summary = ""
        atif_path = trial_dir / "agent" / "trajectory.json"
        if atif_path.is_file():
            try:
                atif = json.loads(atif_path.read_text(encoding="utf-8"))
                trajectory_summary = summarize_atif_trajectory(atif)
            except Exception:
                pass

        feedback: dict[str, str] = {}
        verifier_stdout = trial_dir / "verifier" / "test-stdout.txt"
        if verifier_stdout.is_file():
            raw_v = verifier_stdout.read_text(encoding="utf-8", errors="replace").strip()
            if raw_v:
                feedback["verifier_stdout"] = raw_v[-1500:]

        return StarnessTrialTrace(
            case_name=task_name,
            score=penalized_score,
            raw_reward=raw_reward,
            cost_usd=cost_usd,
            duration_ms=0,
            final_state="",
            status="passed" if raw_reward >= 1.0 else ("error" if error else "failed"),
            rewards={"reward": raw_reward},
            feedback=feedback,
            trajectory_summary=trajectory_summary,
            error=error,
        )
