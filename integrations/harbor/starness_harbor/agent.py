"""Harbor ``BaseInstalledAgent`` adapter for running ``.star`` statecharts inside Harbor sandboxes."""

from __future__ import annotations

import asyncio
import json
import os
import shlex
from pathlib import Path
from typing import Any

try:
    from harbor.agents.base import BaseAgent
    from harbor.agents.installed.base import BaseInstalledAgent
    from harbor.environments.base import BaseEnvironment
    from harbor.models.agent.context import AgentContext
except ImportError:  # pragma: no cover - allows offline unit testing without harbor installed
    class BaseAgent:  # type: ignore[no-redef]
        def __init__(self, logs_dir: Path | None = None, model_name: str | None = None, **kwargs: Any) -> None:
            self.logs_dir = logs_dir or Path(".")
            self.model_name = model_name

    class BaseInstalledAgent(BaseAgent):  # type: ignore[no-redef]
        async def exec_as_agent(self, environment: Any, command: str, env: dict[str, str] | None = None) -> Any:
            return await environment.exec(command=command, env=env)

    BaseEnvironment = Any  # type: ignore[misc, assignment]
    AgentContext = Any  # type: ignore[misc, assignment]


DEFAULT_CONTAINER_CHART_DIR = "/opt/starness"
DEFAULT_ATIF_PATH = "/logs/agent/trajectory.json"
DEFAULT_TRACE_PATH = "/logs/agent/trace.jsonl"
DEFAULT_INSTALL_URL = "https://starness.dev/install.sh"


def normalize_model_name(model_name: str | None, *, strip_provider_prefix: bool = True) -> str | None:
    """Normalizes a Harbor ``provider/model`` identifier for Starness ``@starness/llm``."""
    if not model_name:
        return None
    cleaned = model_name.strip()
    if not cleaned:
        return None
    if strip_provider_prefix and "/" in cleaned:
        # Harbor uses `anthropic/claude-sonnet-4-6` or `openai/gpt-5`; Starness's `genai`
        # resolves bare model names automatically unless a custom provider prefix is needed.
        provider, rest = cleaned.split("/", 1)
        if provider.lower() in {"anthropic", "openai", "google", "gemini", "xai", "groq", "deepseek"}:
            return rest
    return cleaned


def build_starness_run_command(
    *,
    chart_path: str,
    instruction: str,
    model_name: str | None = None,
    context_key: str = "instruction",
    model_key: str = "model",
    extra_context: dict[str, Any] | None = None,
    event: str | None = None,
    event_field: str = "text",
    export: str | None = None,
    max_cost_usd: float | None = None,
    max_tokens: int | None = None,
    atif_path: str = DEFAULT_ATIF_PATH,
    trace_path: str = DEFAULT_TRACE_PATH,
    starness_bin: str = "starness",
) -> str:
    """Builds a shell-safe ``starness run`` command for execution inside a Harbor container."""
    ctx: dict[str, Any] = dict(extra_context or {})
    if event is None:
        ctx[context_key] = instruction
    if model_name:
        ctx[model_key] = model_name

    argv: list[str] = [
        starness_bin,
        "run",
        "--async",
        chart_path,
        "--atif",
        atif_path,
        "--trace",
        trace_path,
    ]
    if export:
        argv.extend(["--export", export])
    if ctx:
        argv.extend(["--context", json.dumps(ctx, ensure_ascii=False)])
    if event is not None:
        ev_payload = {"type": event, event_field: instruction}
        argv.extend(["--event", json.dumps(ev_payload, ensure_ascii=False)])
    if max_cost_usd is not None:
        argv.extend(["--max-cost-usd", f"{max_cost_usd}"])
    if max_tokens is not None:
        argv.extend(["--max-tokens", str(max_tokens)])

    return " ".join(shlex.quote(arg) for arg in argv)


def parse_atif_final_metrics(raw_json: str) -> dict[str, Any]:
    """Extracts token and cost metrics from an ATIF ``trajectory.json`` string."""
    data = json.loads(raw_json)
    fm = data.get("final_metrics") or {}
    return {
        "n_input_tokens": int(fm.get("total_prompt_tokens", 0) or 0),
        "n_output_tokens": int(fm.get("total_completion_tokens", 0) or 0),
        "n_cache_tokens": int(fm.get("total_cached_tokens", 0) or 0),
        "cost_usd": float(fm.get("total_cost_usd", 0.0) or 0.0),
        "total_steps": int(fm.get("total_steps", 0) or 0),
    }


class StarnessInstalledAgent(BaseInstalledAgent):
    """Harbor ``BaseInstalledAgent`` that installs and runs a ``.star`` harness inside the sandbox.

    Example::

        harbor run \\
          -d terminal-bench@2.0 -l 5 \\
          -a starness_harbor:StarnessInstalledAgent \\
          --ak chart=examples/06_harbor_coding_harness.star \\
          --ak max_cost_usd=1.50 \\
          -m anthropic/claude-sonnet-4-6 -e docker
    """

    def __init__(
        self,
        logs_dir: Path | None = None,
        model_name: str | None = None,
        *,
        chart: str,
        extra_files: list[str] | None = None,
        export: str | None = None,
        context_key: str = "instruction",
        model_key: str = "model",
        extra_context: dict[str, Any] | None = None,
        event: str | None = None,
        event_field: str = "text",
        max_cost_usd: float | None = None,
        max_tokens: int | None = None,
        strip_provider_prefix: bool = True,
        starness_bin_path: str | None = None,
        install_url: str = DEFAULT_INSTALL_URL,
        **kwargs: Any,
    ) -> None:
        super().__init__(logs_dir=logs_dir, model_name=model_name, **kwargs)
        self.chart_local_path = Path(chart).expanduser().resolve()
        self.extra_files = [Path(p).expanduser().resolve() for p in (extra_files or [])]
        self.export = export
        self.context_key = context_key
        self.model_key = model_key
        self.extra_context = (
            json.loads(extra_context)
            if isinstance(extra_context, str)
            else dict(extra_context or {})
        )
        self.event = event
        self.event_field = event_field
        self.max_cost_usd = float(max_cost_usd) if max_cost_usd is not None else None
        self.max_tokens = int(max_tokens) if max_tokens is not None else None
        self.strip_provider_prefix = strip_provider_prefix
        self.starness_bin_path = Path(starness_bin_path).expanduser().resolve() if starness_bin_path else None
        self.install_url = install_url
        self._container_chart_path = f"{DEFAULT_CONTAINER_CHART_DIR}/{self.chart_local_path.name}"

    @staticmethod
    def name() -> str:
        return "starness"

    def version(self) -> str:
        return "0.1.0"

    async def install(self, environment: BaseEnvironment) -> None:
        """Installs ``starness`` inside the sandbox and uploads the target ``.star`` workflow."""
        await self.exec_as_agent(
            environment,
            command=f"mkdir -p {shlex.quote(DEFAULT_CONTAINER_CHART_DIR)} /logs/agent",
        )

        if self.starness_bin_path is not None:
            await environment.upload_file(str(self.starness_bin_path), "/usr/local/bin/starness")
            await self.exec_as_agent(environment, command="chmod +x /usr/local/bin/starness")
        else:
            await self.exec_as_agent(
                environment,
                command=(
                    "if ! command -v starness >/dev/null 2>&1; then "
                    f"curl -fsSL {shlex.quote(self.install_url)} | sh && "
                    'export PATH="$HOME/.local/bin:$HOME/.cargo/bin:$PATH"; '
                    "fi"
                ),
            )

        await environment.upload_file(str(self.chart_local_path), self._container_chart_path)
        for extra in self.extra_files:
            dest = f"{DEFAULT_CONTAINER_CHART_DIR}/{extra.name}"
            await environment.upload_file(str(extra), dest)

    async def run(
        self,
        instruction: str,
        environment: BaseEnvironment,
        context: AgentContext,
    ) -> None:
        """Runs the uploaded ``.star`` harness headlessly and records ATIF + token/cost metrics."""
        resolved_model = normalize_model_name(
            self.model_name,
            strip_provider_prefix=self.strip_provider_prefix,
        )
        run_cmd = build_starness_run_command(
            chart_path=self._container_chart_path,
            instruction=instruction,
            model_name=resolved_model,
            context_key=self.context_key,
            model_key=self.model_key,
            extra_context=self.extra_context,
            event=self.event,
            event_field=self.event_field,
            export=self.export,
            max_cost_usd=self.max_cost_usd,
            max_tokens=self.max_tokens,
        )
        full_cmd = f'export PATH="$HOME/.local/bin:$HOME/.cargo/bin:$PATH"; {run_cmd}'
        provider_env = {
            k: v
            for k in ("OPENAI_API_KEY", "ANTHROPIC_API_KEY", "GEMINI_API_KEY", "GOOGLE_API_KEY", "XAI_API_KEY", "GROQ_API_KEY", "DEEPSEEK_API_KEY")
            if (v := os.environ.get(k))
        }
        await self.exec_as_agent(environment, command=full_cmd, env=provider_env or None)

        # Populate Harbor AgentContext usage metrics from the exported ATIF trajectory.
        await self._populate_context_from_atif(environment, context)

    async def _populate_context_from_atif(
        self,
        environment: BaseEnvironment,
        context: AgentContext,
    ) -> None:
        local_atif = self.logs_dir / "trajectory.json" if self.logs_dir else None
        raw: str | None = None

        if local_atif and local_atif.is_file():
            raw = local_atif.read_text(encoding="utf-8")
        elif hasattr(environment, "download_file") and local_atif is not None:
            try:
                local_atif.parent.mkdir(parents=True, exist_ok=True)
                await environment.download_file(DEFAULT_ATIF_PATH, str(local_atif))
                if local_atif.is_file():
                    raw = local_atif.read_text(encoding="utf-8")
            except Exception:
                raw = None

        if raw is None:
            return

        try:
            metrics = parse_atif_final_metrics(raw)
        except Exception:
            return

        if hasattr(context, "n_input_tokens"):
            context.n_input_tokens = metrics["n_input_tokens"]
        if hasattr(context, "n_output_tokens"):
            context.n_output_tokens = metrics["n_output_tokens"]
        if hasattr(context, "n_cache_tokens"):
            context.n_cache_tokens = metrics["n_cache_tokens"]
        if hasattr(context, "cost_usd"):
            context.cost_usd = metrics["cost_usd"]


class StarnessHostAgent(BaseAgent):
    """Harbor ``BaseAgent`` that runs ``starness`` on the host and proxies shell commands
    into the Harbor Docker container via ``docker_container`` in ``--context``.

    Ideal for local macOS/Linux development: uses your local (signed) ``starness`` binary
    and OS Keychain secrets directly without needing to build/upload a Linux binary into
    each container.
    """

    def __init__(
        self,
        logs_dir: Path | None = None,
        model_name: str | None = None,
        *,
        chart: str,
        starness_bin: str = "starness",
        export: str | None = None,
        context_key: str = "instruction",
        model_key: str = "model",
        docker_container_key: str = "docker_container",
        extra_context: dict[str, Any] | None = None,
        max_cost_usd: float | None = None,
        max_tokens: int | None = None,
        strip_provider_prefix: bool = True,
        **kwargs: Any,
    ) -> None:
        super().__init__(logs_dir=logs_dir, model_name=model_name, **kwargs)
        self.chart_local_path = Path(chart).expanduser().resolve()
        self.starness_bin = starness_bin
        self.export = export
        self.context_key = context_key
        self.model_key = model_key
        self.docker_container_key = docker_container_key
        self.extra_context = (
            json.loads(extra_context)
            if isinstance(extra_context, str)
            else dict(extra_context or {})
        )
        self.max_cost_usd = float(max_cost_usd) if max_cost_usd is not None else None
        self.max_tokens = int(max_tokens) if max_tokens is not None else None
        self.strip_provider_prefix = strip_provider_prefix

    @staticmethod
    def name() -> str:
        return "starness-host"

    def version(self) -> str:
        return "0.1.0"

    async def setup(self, environment: BaseEnvironment) -> None:
        return None

    async def _discover_container_id(self, environment: BaseEnvironment) -> str:
        # Harbor's DockerEnvironment exposes container name/id via attributes or `hostname`.
        for attr in ("container_name", "container_id", "_container_name"):
            val = getattr(environment, attr, None)
            if isinstance(val, str) and val.strip():
                return val.strip()
        res = await environment.exec("hostname")
        stdout = getattr(res, "stdout", None) or (res.get("stdout") if isinstance(res, dict) else "")
        cid = (stdout or "").strip().splitlines()[0].strip() if stdout else ""
        if not cid:
            raise RuntimeError("Could not determine Harbor Docker container ID via `hostname`")
        return cid

    async def run(
        self,
        instruction: str,
        environment: BaseEnvironment,
        context: AgentContext,
    ) -> None:
        container_id = await self._discover_container_id(environment)
        resolved_model = normalize_model_name(
            self.model_name,
            strip_provider_prefix=self.strip_provider_prefix,
        )

        self.logs_dir.mkdir(parents=True, exist_ok=True)
        atif_path = self.logs_dir / "trajectory.json"
        trace_path = self.logs_dir / "trace.jsonl"
        stdout_path = self.logs_dir / "starness.stdout.log"
        stderr_path = self.logs_dir / "starness.stderr.log"

        ctx: dict[str, Any] = dict(self.extra_context)
        ctx[self.context_key] = instruction
        ctx[self.docker_container_key] = container_id
        if resolved_model:
            ctx[self.model_key] = resolved_model

        argv: list[str] = [
            self.starness_bin,
            "run",
            "--async",
            str(self.chart_local_path),
            "--atif",
            str(atif_path),
            "--trace",
            str(trace_path),
            "--context",
            json.dumps(ctx, ensure_ascii=False),
        ]
        if self.export:
            argv.extend(["--export", self.export])
        if self.max_cost_usd is not None:
            argv.extend(["--max-cost-usd", f"{self.max_cost_usd}"])
        if self.max_tokens is not None:
            argv.extend(["--max-tokens", str(self.max_tokens)])

        proc = await asyncio.create_subprocess_exec(
            *argv,
            stdout=asyncio.subprocess.PIPE,
            stderr=asyncio.subprocess.PIPE,
        )
        out_bytes, err_bytes = await proc.communicate()
        stdout_path.write_bytes(out_bytes)
        stderr_path.write_bytes(err_bytes)

        if atif_path.is_file():
            try:
                metrics = parse_atif_final_metrics(atif_path.read_text(encoding="utf-8"))
                if hasattr(context, "n_input_tokens"):
                    context.n_input_tokens = metrics["n_input_tokens"]
                if hasattr(context, "n_output_tokens"):
                    context.n_output_tokens = metrics["n_output_tokens"]
                if hasattr(context, "n_cache_tokens"):
                    context.n_cache_tokens = metrics["n_cache_tokens"]
                if hasattr(context, "cost_usd"):
                    context.cost_usd = metrics["cost_usd"]
            except Exception:
                pass

