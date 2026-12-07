"""Standalone GEPA ``GEPAAdapter`` for Starness ``*_eval.star`` suites.

Supports two optimization modes:

- **Mode A (``mode="params"``, default):** Evolves a ``dict[str, str]`` of prompt strings,
  ``@starness/decide`` questions, or numeric thresholds (JSON-decoded when possible) passed
  to ``starness eval --context '<candidate_json>'``.
- **Mode B (``mode="chart"``):** Evolves the full ``.star`` statechart source code itself,
  gated by ``starness check`` + ``starness test`` at $0 cost before spending a single eval
  token; compiler or test failures are returned directly as reflective diagnostic feedback.
"""

from __future__ import annotations

import json
import os
import shutil
import subprocess
import tempfile
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any, Callable, Sequence

try:
    from gepa.core.adapter import EvaluationBatch, GEPAAdapter
except ImportError:  # pragma: no cover - allows offline unit testing without gepa installed
    @dataclass
    class EvaluationBatch:  # type: ignore[no-redef]
        outputs: list[Any]
        scores: list[float]
        trajectories: list[Any] | None = None

    class GEPAAdapter:  # type: ignore[no-redef]
        pass


@dataclass(frozen=True)
class StarnessEvalTask:
    """One case identifier from a ``*_eval.star`` suite used in GEPA train/val splits."""

    case_name: str
    metadata: dict[str, Any] = field(default_factory=dict)


@dataclass
class StarnessTrialTrace:
    """Actionable Side Information (ASI) captured from one Starness eval trial."""

    case_name: str
    score: float
    raw_reward: float
    cost_usd: float
    duration_ms: int
    final_state: str
    status: str
    rewards: dict[str, float] = field(default_factory=dict)
    feedback: dict[str, str] = field(default_factory=dict)
    trajectory_summary: str = ""
    error: str | None = None
    gate_error: str | None = None


def summarize_atif_trajectory(atif: dict[str, Any], *, max_steps: int = 12, max_chars: int = 3000) -> str:
    """Compresses an ATIF ``trajectory.json`` into a concise, state-attributed reflection summary."""
    steps = atif.get("steps") or []
    lines: list[str] = []
    for step in steps[:max_steps]:
        sid = step.get("step_id", "?")
        src = step.get("source", "agent")
        extra = step.get("extra") or {}
        st = extra.get("starness_state")
        header = f"[step {sid} | {src}" + (f" | state={st}]" if st else "]")

        parts: list[str] = [header]
        msg = step.get("message")
        if msg:
            parts.append(str(msg)[:400])
        tool_calls = step.get("tool_calls") or []
        if tool_calls:
            names = ", ".join(str(tc.get("function_name", "tool")) for tc in tool_calls)
            parts.append(f"tools=({names})")
        obs = step.get("observation") or {}
        results = obs.get("results") or []
        if results:
            snippet = str(results[0].get("content", ""))[:300]
            parts.append(f"obs={snippet!r}")
        if extra.get("error"):
            parts.append(f"error={extra['error']}")
        lines.append(" ".join(parts))

    if len(steps) > max_steps:
        lines.append(f"... ({len(steps) - max_steps} more steps omitted)")

    summary = "\n".join(lines)
    return summary[:max_chars]


def _coerce_param_value(raw: str) -> Any:
    """Parses JSON primitives (numbers/booleans) when a candidate string encodes a scalar."""
    stripped = raw.strip()
    if stripped in {"true", "false"}:
        return stripped == "true"
    try:
        if stripped and (stripped[0].isdigit() or stripped[0] == "-"):
            val = json.loads(stripped)
            if isinstance(val, (int, float)):
                return val
    except json.JSONDecodeError:
        pass
    return raw


_REFLECTION_CHART_SOURCE = """load("@starness/llm", "invoke_llm", "llm_text")

Ctx = record(
    model = field(str, "gpt-4o-mini"),
    prompt = field(str, ""),
    reply = field(str, ""),
    error = field(str, ""),
)

S = state_space("reflecting", "done", "failed")

chart: StateChart = statechart(
    id = "gepa_reflection_lm",
    initial = S.reflecting,
    context = Ctx(),
    states = {
        S.reflecting: state(
            invoke = invoke_llm(
                id = "reflect",
                model = lambda ctx: ctx.model,
                prompt = lambda ctx: ctx.prompt,
                on_done = outcome(target = S.done, assign = lambda ctx, ev: update(ctx, reply = llm_text(ev))),
                on_error = outcome(target = S.failed, assign = lambda ctx, ev: update(ctx, error = str(ev.get("error", "")))),
            ),
        ),
        S.done: final_state(output = {"status": "done"}),
        S.failed: final_state(output = {"status": "failed"}),
    },
)
"""


def make_starness_reflection_lm(
    model: str = "gpt-4o",
    *,
    starness_bin: str = "starness",
) -> Callable[[str | list[dict[str, Any]]], str]:
    """Returns a GEPA ``LanguageModel`` callable backed by ``starness run``.

    Routes reflection calls through Starness's native ``@starness/llm`` driver so
    credentials stored in the OS Keychain (``starness secrets set ...``) work
    automatically without exporting raw API keys into Python or ``litellm``.
    """

    def _call(prompt: str | list[dict[str, Any]]) -> str:
        if isinstance(prompt, list):
            rendered = "\n\n".join(
                f"[{m.get('role', 'user')}]\n{m.get('content', '')}" for m in prompt
            )
        else:
            rendered = str(prompt)

        with tempfile.TemporaryDirectory(prefix="starness_gepa_refl_") as tmp:
            tmp_dir = Path(tmp)
            chart_path = tmp_dir / "reflect.star"
            atif_path = tmp_dir / "trajectory.json"
            chart_path.write_text(_REFLECTION_CHART_SOURCE, encoding="utf-8")

            cmd = [
                starness_bin,
                "run",
                "--async",
                str(chart_path),
                "--context",
                json.dumps({"model": model, "prompt": rendered}, ensure_ascii=False),
                "--atif",
                str(atif_path),
                "--no-usage-summary",
            ]
            proc = subprocess.run(cmd, capture_output=True, text=True, check=False)
            if proc.returncode != 0:
                err = (proc.stderr or proc.stdout).strip()
                raise RuntimeError(f"starness reflection LM failed (exit {proc.returncode}): {err}")

            if atif_path.is_file():
                atif = json.loads(atif_path.read_text(encoding="utf-8"))
                for step in reversed(atif.get("steps") or []):
                    if step.get("source") == "agent" and step.get("message"):
                        return str(step["message"])
            raise RuntimeError("starness reflection LM produced no agent reply in ATIF trajectory")

    return _call


_CHART_AUTHOR_STAR = Path(__file__).resolve().parent / "chart_author.star"


def make_starness_chart_reflection_lm(
    model: str | None = None,
    *,
    starness_bin: str = "starness",
    chart_name: str = "chart.star",
    test_file: str | Path | None = None,
    skill_file: str | Path | None = None,
    max_repairs: int = 3,
    max_cost_usd: float | None = 1.0,
) -> Callable[[str | list[dict[str, Any]]], str]:
    """Returns a self-checking GEPA ``LanguageModel`` backed by ``chart_author.star``.

    Drafts ``.star`` code using ``SKILL.md``, validates it with ``starness check``
    (+ ``starness test`` when ``test_file`` is given), and automatically repairs
    diagnostics up to ``max_repairs`` times before returning the verified chart to GEPA.

    Pass ``model`` explicitly or set ``STARNESS_REFLECTION_MODEL`` / ``STARNESS_GEPA_MODEL``.
    """
    resolved_model = (
        model
        or os.environ.get("STARNESS_REFLECTION_MODEL")
        or os.environ.get("STARNESS_GEPA_MODEL")
    )
    if not resolved_model:
        raise ValueError(
            "make_starness_chart_reflection_lm requires `model` (or STARNESS_REFLECTION_MODEL / STARNESS_GEPA_MODEL env var)"
        )
    test_path = Path(test_file).expanduser().resolve() if test_file else None
    skill_doc = ""
    if skill_file is not None:
        sp = Path(skill_file).expanduser().resolve()
        if sp.is_file():
            skill_doc = sp.read_text(encoding="utf-8")[:6000]

    def _call(prompt: str | list[dict[str, Any]]) -> str:
        if isinstance(prompt, list):
            rendered = "\n\n".join(
                f"[{m.get('role', 'user')}]\n{m.get('content', '')}" for m in prompt
            )
        else:
            rendered = str(prompt)

        with tempfile.TemporaryDirectory(prefix="starness_chart_author_") as tmp:
            work_dir = Path(tmp)
            test_name = ""
            if test_path is not None and test_path.is_file():
                test_name = test_path.name
                shutil.copy2(test_path, work_dir / test_name)

            ctx = {
                "model": resolved_model,
                "starness_bin": starness_bin,
                "skill_doc": skill_doc,
                "work_dir": str(work_dir),
                "chart_name": chart_name,
                "test_name": test_name,
                "prompt": rendered,
                "max_repairs": max_repairs,
            }
            cmd = [
                starness_bin,
                "run",
                "--async",
                str(_CHART_AUTHOR_STAR),
                "--context",
                json.dumps(ctx, ensure_ascii=False),
                "--no-usage-summary",
            ]
            if max_cost_usd is not None:
                cmd.extend(["--max-cost-usd", str(max_cost_usd)])
            proc = subprocess.run(cmd, capture_output=True, text=True, check=False)
            draft_path = work_dir / chart_name
            if draft_path.is_file():
                source = draft_path.read_text(encoding="utf-8").strip()
                if source:
                    return f"```starlark\n{source}\n```"
            err = (proc.stderr or proc.stdout).strip()
            raise RuntimeError(
                f"starness chart author LM produced no draft (exit {proc.returncode}): {err}"
            )

    return _call


class StarnessGepaAdapter(GEPAAdapter):
    """GEPA adapter bridging ``starness check``, ``starness test``, and ``starness eval``."""

    def __init__(
        self,
        eval_file: str | Path,
        *,
        mode: str = "params",
        chart_file: str | Path | None = None,
        test_file: str | Path | None = None,
        chart_component_key: str = "chart.star",
        starness_bin: str = "starness",
        trials: int = 1,
        concurrency: int = 4,
        max_cost_usd: float | None = None,
        trial_max_cost_usd: float | None = None,
        cost_penalty_weight: float = 0.0,
        base_context: dict[str, Any] | None = None,
        runner: Callable[[list[str]], subprocess.CompletedProcess[str]] | None = None,
    ) -> None:
        if mode not in {"params", "chart"}:
            raise ValueError(f"mode must be 'params' or 'chart', got {mode!r}")
        if mode == "chart" and chart_file is None:
            raise ValueError("chart_file is required when mode='chart'")

        self.eval_file = Path(eval_file).expanduser().resolve()
        self.mode = mode
        self.chart_file = Path(chart_file).expanduser().resolve() if chart_file else None
        self.test_file = Path(test_file).expanduser().resolve() if test_file else None
        self.chart_component_key = chart_component_key
        self.starness_bin = starness_bin
        self.trials = trials
        self.concurrency = concurrency
        self.max_cost_usd = max_cost_usd
        self.trial_max_cost_usd = trial_max_cost_usd
        self.cost_penalty_weight = cost_penalty_weight
        self.base_context = dict(base_context or {})
        self._run_cmd = runner or self._default_runner

    @staticmethod
    def _default_runner(cmd: list[str]) -> subprocess.CompletedProcess[str]:
        return subprocess.run(cmd, capture_output=True, text=True, check=False)

    def evaluate(
        self,
        batch: Sequence[StarnessEvalTask],
        candidate: dict[str, str],
        capture_traces: bool = False,
    ) -> EvaluationBatch:
        """Evaluates ``candidate`` on ``batch``, returning scores and optional ATIF traces."""
        with tempfile.TemporaryDirectory(prefix="starness_gepa_") as tmp:
            tmp_dir = Path(tmp)
            eval_path = self.eval_file
            context_override = dict(self.base_context)

            if self.mode == "params":
                for k, v in candidate.items():
                    context_override[k] = _coerce_param_value(v)
            else:
                gate_error, staged_eval = self._stage_and_gate_chart(tmp_dir, candidate)
                if gate_error is not None:
                    traces = (
                        [
                            StarnessTrialTrace(
                                case_name=t.case_name,
                                score=0.0,
                                raw_reward=0.0,
                                cost_usd=0.0,
                                duration_ms=0,
                                final_state="",
                                status="gate_failed",
                                gate_error=gate_error,
                            )
                            for t in batch
                        ]
                        if capture_traces
                        else None
                    )
                    return EvaluationBatch(
                        outputs=[{"gate_error": gate_error} for _ in batch],
                        scores=[0.0 for _ in batch],
                        trajectories=traces,
                    )
                assert staged_eval is not None
                eval_path = staged_eval

            outputs: list[Any] = []
            scores: list[float] = []
            traces: list[StarnessTrialTrace] | None = [] if capture_traces else None

            for task in batch:
                case_out_dir = tmp_dir / "out" / task.case_name
                cmd = [
                    self.starness_bin,
                    "eval",
                    str(eval_path),
                    "--filter",
                    task.case_name,
                    "--trials",
                    str(self.trials),
                    "--concurrency",
                    str(self.concurrency),
                    "--out",
                    str(case_out_dir),
                    "--json",
                ]
                if context_override:
                    cmd.extend(["--context", json.dumps(context_override, ensure_ascii=False)])
                if self.max_cost_usd is not None:
                    cmd.extend(["--max-cost-usd", str(self.max_cost_usd)])
                if self.trial_max_cost_usd is not None:
                    cmd.extend(["--trial-max-cost-usd", str(self.trial_max_cost_usd)])

                proc = self._run_cmd(cmd)
                trace = self._parse_eval_result(task.case_name, proc, case_out_dir)
                outputs.append(
                    {
                        "final_state": trace.final_state,
                        "status": trace.status,
                        "rewards": trace.rewards,
                        "cost_usd": trace.cost_usd,
                        "error": trace.error,
                    }
                )
                scores.append(trace.score)
                if traces is not None:
                    traces.append(trace)

            return EvaluationBatch(outputs=outputs, scores=scores, trajectories=traces)

    def make_reflective_dataset(
        self,
        candidate: dict[str, str],
        eval_batch: EvaluationBatch,
        components_to_update: Sequence[str],
    ) -> dict[str, list[dict[str, Any]]]:
        """Builds GEPA reflection examples from captured ATIF trajectories and grader feedback."""
        traces: Sequence[StarnessTrialTrace] = eval_batch.trajectories or []
        dataset: dict[str, list[dict[str, Any]]] = {}

        for comp in components_to_update:
            records: list[dict[str, Any]] = []
            for tr in traces:
                if tr.gate_error:
                    feedback_text = (
                        "Static/offline safety gate failed before eval (zero tokens spent):\n"
                        + tr.gate_error
                    )
                else:
                    fb_lines = [f"{k}: {v}" for k, v in tr.feedback.items() if v]
                    if tr.error:
                        fb_lines.append(f"runtime_error: {tr.error}")
                    feedback_text = (
                        f"final_state={tr.final_state}, status={tr.status}, "
                        f"reward={tr.raw_reward:.3f}, cost_usd=${tr.cost_usd:.4f}\n"
                        + ("\n".join(fb_lines) if fb_lines else "No grader feedback.")
                    )

                records.append(
                    {
                        "Inputs": {"case_name": tr.case_name},
                        "Generated Outputs": tr.trajectory_summary or f"final_state={tr.final_state}",
                        "Feedback": feedback_text,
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
        """Stages mutated ``.star`` chart into a temp dir and runs ``starness check`` + ``starness test``."""
        assert self.chart_file is not None
        work_dir = tmp_dir / "staged"
        shutil.copytree(self.eval_file.parent, work_dir)

        new_src = candidate.get(self.chart_component_key)
        if not new_src:
            return f"candidate missing `{self.chart_component_key}` source", None

        rel_chart = self.chart_file.relative_to(self.eval_file.parent)
        staged_chart = work_dir / rel_chart
        staged_chart.write_text(new_src, encoding="utf-8")
        staged_eval = work_dir / self.eval_file.name

        # Gate 1: starness check (static typecheck + graph + secrets + eval validation)
        check_files = [str(staged_chart), str(staged_eval)]
        staged_test: Path | None = None
        if self.test_file is not None:
            rel_test = self.test_file.relative_to(self.eval_file.parent)
            staged_test = work_dir / rel_test
            check_files.append(str(staged_test))

        check_proc = self._run_cmd([self.starness_bin, "check", *check_files])
        if check_proc.returncode != 0:
            msg = (check_proc.stderr or check_proc.stdout).strip()
            return f"starness check failed:\n{msg}", None

        # Gate 2: starness test (deterministic offline unit tests, $0)
        if staged_test is not None:
            test_proc = self._run_cmd([self.starness_bin, "test", str(staged_test)])
            if test_proc.returncode != 0:
                msg = (test_proc.stdout + "\n" + test_proc.stderr).strip()
                return f"starness test failed:\n{msg}", None

        return None, staged_eval

    def _parse_eval_result(
        self,
        case_name: str,
        proc: subprocess.CompletedProcess[str],
        out_dir: Path,
    ) -> StarnessTrialTrace:
        if proc.returncode != 0:
            err = (proc.stderr or proc.stdout).strip()
            return StarnessTrialTrace(
                case_name=case_name,
                score=0.0,
                raw_reward=0.0,
                cost_usd=0.0,
                duration_ms=0,
                final_state="",
                status="error",
                error=f"starness eval exited {proc.returncode}: {err}",
            )

        try:
            payload = json.loads(proc.stdout)
            suite_entry = (payload.get("suites") or [])[0]
            report = suite_entry["report"]
            trials = report.get("trials") or []
            trial = next((t for t in trials if t.get("case_name") == case_name), trials[0])
        except Exception as exc:
            return StarnessTrialTrace(
                case_name=case_name,
                score=0.0,
                raw_reward=0.0,
                cost_usd=0.0,
                duration_ms=0,
                final_state="",
                status="parse_error",
                error=f"failed to parse starness eval JSON: {exc}",
            )

        raw_reward = float(trial.get("score", 0.0))
        cost_usd = float(trial.get("cost_usd", 0.0))
        penalized_score = max(0.0, raw_reward - self.cost_penalty_weight * cost_usd)

        feedback: dict[str, str] = {}
        for g in trial.get("graders") or []:
            fb = g.get("feedback") or g.get("error") or ""
            if fb:
                feedback[str(g.get("name", "grader"))] = str(fb)

        trajectory_summary = ""
        atif_path = out_dir / case_name / "attempt_1" / "agent" / "trajectory.json"
        if atif_path.is_file():
            try:
                atif_data = json.loads(atif_path.read_text(encoding="utf-8"))
                trajectory_summary = summarize_atif_trajectory(atif_data)
            except Exception:
                trajectory_summary = ""

        return StarnessTrialTrace(
            case_name=case_name,
            score=penalized_score,
            raw_reward=raw_reward,
            cost_usd=cost_usd,
            duration_ms=int(trial.get("duration_ms", 0)),
            final_state=str(trial.get("final_state", "")),
            status=str(trial.get("status", "")),
            rewards={str(k): float(v) for k, v in (trial.get("rewards") or {}).items()},
            feedback=feedback,
            trajectory_summary=trajectory_summary,
            error=trial.get("error"),
        )
