# `starness-harbor` — Harbor Agent Adapter for Starness

Run any Starness (`.star`) coding harness or workflow inside [**Harbor**](https://harborframework.com) sandboxes (Docker, Modal, Daytona, E2B, GKE) against custom Harbor task directories or public Harbor datasets.

## Install (with `uv`)

```bash
uv pip install -e integrations/harbor
# Or run directly without a persistent virtualenv:
# uv run --python 3.12 --with harbor --with-editable integrations/harbor harbor run ...
```

## Quickstart: Run Against a Harbor Task Directory

Start with a local task directory (or a small pilot slice `-l 5`) and a per-task `--max-cost-usd` cap:

```bash
export OPENAI_API_KEY="sk-..."

harbor run \
  -p ./evals/harbor_tasks \
  -a starness_harbor:StarnessInstalledAgent \
  --ak chart=examples/06_harbor_coding_harness.star \
  --ak max_cost_usd=1.50 \
  -m openai/gpt-5.4-mini \
  -e docker \
  -n 4
```

To run against a public Harbor registry dataset instead of a local directory, swap `-p ./evals/harbor_tasks` for `-d <dataset@version> -l 5`.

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
