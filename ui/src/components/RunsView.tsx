import { useMemo, useState } from "react";
import type { InstanceSnapshot, MachineSummary } from "../api";
import { formatDurationMs, humanizeTitle } from "../lib/format";
import { StarnessFooter } from "./StarnessFooter";

type RunFilter = "all" | "waiting" | "active" | "completed" | "failed";

interface RunsViewProps {
  machine: MachineSummary;
  instances: InstanceSnapshot[];
  onBackHome: () => void;
  onNewRunTab: () => void;
  onOpenInstance: (instanceId: string) => void;
  onShareWorkflow: () => void;
  onShareInstance: (inst: InstanceSnapshot) => void;
}

function isErrorTerminal(inst: InstanceSnapshot): boolean {
  if (inst.status === "failed") return true;
  if (inst.status === "completed") {
    const leaf = inst.active_states[0]?.split(".").pop()?.toLowerCase() ?? "";
    return ["failed", "error", "aborted", "timed_out", "timeout_failed"].includes(leaf);
  }
  return false;
}

export function RunsView({
  machine,
  instances,
  onBackHome,
  onNewRunTab,
  onOpenInstance,
  onShareWorkflow,
  onShareInstance,
}: RunsViewProps) {
  const [filter, setFilter] = useState<RunFilter>("all");

  const counts = useMemo(() => {
    let waiting = 0;
    let active = 0;
    let completed = 0;
    let failed = 0;
    for (const inst of instances) {
      if (isErrorTerminal(inst)) failed++;
      else if (inst.status === "waiting") waiting++;
      else if (inst.status === "active") active++;
      else if (inst.status === "completed") completed++;
    }
    return { all: instances.length, waiting, active, completed, failed };
  }, [instances]);

  const filtered = useMemo(() => {
    if (filter === "all") return instances;
    return instances.filter((inst) => {
      if (filter === "failed") return isErrorTerminal(inst);
      if (filter === "completed") return inst.status === "completed" && !isErrorTerminal(inst);
      return inst.status === filter;
    });
  }, [instances, filter]);

  return (
    <div className="starness-observatory-bg min-h-dvh w-full">
      <div className="mx-auto flex min-h-dvh w-full max-w-[720px] flex-col gap-5 px-4 py-6 sm:px-6 sm:py-10">
        <header className="flex flex-col gap-2">
          <button
            type="button"
            onClick={onBackHome}
            className="w-fit cursor-pointer font-mono text-xs text-slate-400 transition-colors hover:text-sky-300"
          >
            ← All workflows
          </button>

          <div className="flex items-start justify-between gap-3">
            <div className="min-w-0">
              <h1 className="truncate text-2xl font-bold text-slate-50 sm:text-3xl">
                {humanizeTitle(machine.id)}
              </h1>
              <p className="mt-1 font-mono text-xs text-slate-400">
                {machine.id}
                {machine.description ? ` · ${machine.description}` : ""}
              </p>
            </div>
            <div className="flex shrink-0 items-center gap-2">
              <button
                type="button"
                onClick={onShareWorkflow}
                className="starness-btn inline-flex min-h-[38px] cursor-pointer items-center gap-1.5 whitespace-nowrap rounded-xl border border-sky-300/20 bg-[#0d1424] px-3 text-xs font-medium text-slate-200 hover:border-sky-300/40"
              >
                Share
              </button>
              <button
                type="button"
                onClick={onNewRunTab}
                className="starness-btn inline-flex min-h-[38px] cursor-pointer items-center whitespace-nowrap rounded-xl bg-[#38bdf8] px-3.5 text-xs font-semibold text-[#030712] hover:bg-sky-300"
              >
                + New run
              </button>
            </div>
          </div>

          {/* Underline Tabs: New run | Runs (N) */}
          <div className="mt-2 flex gap-5 border-b border-sky-300/15">
            <button
              type="button"
              onClick={onNewRunTab}
              className="cursor-pointer border-b-2 border-transparent pb-2.5 text-sm font-medium text-slate-400 hover:text-slate-200"
            >
              New run
            </button>
            <button
              type="button"
              className="cursor-pointer border-b-2 border-[#38bdf8] pb-2.5 text-sm font-semibold text-slate-50"
            >
              Runs ({instances.length})
            </button>
          </div>
        </header>

        {/* Filter Chips */}
        <div className="flex flex-wrap items-center gap-2">
          {(
            [
              ["all", `All (${counts.all})`],
              ["waiting", `Waiting (${counts.waiting})`],
              ["active", `Running (${counts.active})`],
              ["completed", `Completed (${counts.completed})`],
              ["failed", `Failed (${counts.failed})`],
            ] as const
          ).map(([key, label]) => (
            <button
              key={key}
              type="button"
              onClick={() => setFilter(key)}
              className={`min-h-[34px] cursor-pointer rounded-full border px-3 text-xs font-medium transition-colors ${
                filter === key
                  ? "border-sky-400/50 bg-sky-400/15 text-sky-100"
                  : "border-sky-300/15 bg-[#0d1424] text-slate-400 hover:text-slate-200"
              }`}
            >
              {label}
            </button>
          ))}
        </div>

        {/* Runs List */}
        <main className="overflow-hidden rounded-2xl border border-sky-300/15 bg-[#0d1424]">
          {filtered.length === 0 ? (
            <div className="px-5 py-10 text-center text-xs text-slate-400">
              No runs match this filter.
            </div>
          ) : (
            <ul className="divide-y divide-sky-300/10">
              {filtered.map((inst) => {
                const errTerm = isErrorTerminal(inst);
                const stateLabel = inst.active_states.join(", ") || inst.status;
                const dur = formatDurationMs(inst.updated_at_ms - inst.created_at_ms);
                return (
                  <li
                    key={inst.id}
                    className="flex flex-col justify-between gap-3 px-4 py-4 sm:flex-row sm:items-center sm:px-5"
                  >
                    <div className="min-w-0 flex flex-col gap-1">
                      <div className="flex flex-wrap items-center gap-2">
                        <span className="font-mono text-xs font-semibold text-slate-50">
                          {inst.id}
                        </span>
                        <span
                          className={`rounded-full border px-2 py-0.5 font-mono text-[10px] ${
                            errTerm
                              ? "border-rose-400/35 bg-rose-500/15 text-rose-200"
                              : inst.status === "completed"
                                ? "border-emerald-400/35 bg-emerald-400/15 text-emerald-200"
                                : inst.status === "active"
                                  ? "border-sky-400/35 bg-sky-400/15 text-sky-200"
                                  : "border-slate-400/30 bg-slate-400/15 text-slate-200"
                          }`}
                        >
                          {stateLabel}
                        </span>
                      </div>
                      <span className="truncate text-xs text-slate-400">
                        {errTerm && (inst.error || typeof inst.context?.error === "string")
                          ? String(inst.error || inst.context?.error)
                          : `${inst.status}${dur ? ` · ${dur}` : ""}`}
                      </span>
                    </div>

                    <div className="flex shrink-0 items-center gap-2">
                      <button
                        type="button"
                        onClick={() => onShareInstance(inst)}
                        className="starness-btn flex min-h-[38px] flex-1 cursor-pointer items-center justify-center rounded-xl border border-sky-300/20 px-3 text-xs font-medium text-slate-300 hover:border-sky-300/40 hover:text-white sm:flex-initial"
                      >
                        Share
                      </button>
                      <button
                        type="button"
                        onClick={() => onOpenInstance(inst.id)}
                        className="starness-btn flex min-h-[38px] flex-1 cursor-pointer items-center justify-center whitespace-nowrap rounded-xl border border-sky-300/30 bg-[#132038] px-3.5 text-xs font-semibold text-slate-50 hover:border-sky-300/50 sm:flex-initial"
                      >
                        Open →
                      </button>
                    </div>
                  </li>
                );
              })}
            </ul>
          )}
        </main>

        <StarnessFooter />
      </div>
    </div>
  );
}
