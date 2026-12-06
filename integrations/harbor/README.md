# `starness-harbor` — Harbor Agent Adapter for Starness

Run any Starness (`.star`) coding harness or workflow inside [**Harbor**](https://harborframework.com) sandboxes (Docker, Modal, Daytona, E2B, GKE) against **Terminal-Bench**, **SWE-bench**, or custom Harbor task directories.

## Install (with `uv`)

```bash
uv pip install -e integrations/harbor
# Or run directly without a persistent virtualenv:
# uv run --python 3.12 --with harbor --with-editable integrations/harbor harbor run ...
```

## Quickstart: Terminal-Bench 5-Task Pilot

Start with a small 5-task slice and a per-task `--max-cost-usd` cap before running all 89 tasks:

```bash
export ANTHROPIC_API_KEY="sk-ant-..."

harbor run \
  -d terminal-bench@2.0 \
  -l 5 \
  --agent-import-path starness_harbor:StarnessInstalledAgent \
  --agent-kwarg chart=examples/06_harbor_coding_harness.star \
  --agent-kwarg max_cost_usd=1.50 \
  -m anthropic/claude-sonnet-4-6 \
  -e docker \
  -n 4
```

### Key `agent-kwarg` Options

| Option | Default | Description |
| :--- | :--- | :--- |
| `chart` | *(required)* | Local path to the `.star` workflow to upload and run in the container |
| `extra_files` | `[]` | Optional sibling `.star` modules loaded via `load(...)` |
| `context_key` | `"instruction"` | Context field populated with `instruction.md` |
| `model_key` | `"model"` | Context field populated with the normalized model name |
| `extra_context` | `{}` | Extra JSON fields merged into `--context` (e.g., custom `system_prompt`) |
| `event` / `event_field` | `None` / `"text"` | For interactive charts waiting on an event (dispatches `--event`) |
| `max_cost_usd` | `None` | Per-task hard USD cap forwarded as `--max-cost-usd` |
| `starness_bin_path` | `None` | Optional path to a prebuilt Linux `starness` binary to upload instead of installing via `starness.dev/install.sh` |

## ATIF Trajectories & Metrics

`StarnessInstalledAgent` passes `--atif /logs/agent/trajectory.json` and `--trace /logs/agent/trace.jsonl` to `starness run`, automatically populating Harbor's `AgentContext` token and USD metrics from `final_metrics`.
