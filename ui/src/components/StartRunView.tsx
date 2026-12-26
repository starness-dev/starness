import { useState } from "react";
import type { InstanceSnapshot, MachineSummary, SimplifiedGraph } from "../api";
import { ApiError } from "../api";
import { humanizeTitle } from "../lib/format";
import { ConstellationDiagram } from "./ConstellationDiagram";
import { MermaidDiagram } from "./MermaidDiagram";
import { StarnessFooter } from "./StarnessFooter";
import { SpinnerIcon, TypedSchemaForm } from "./TypedSchemaForm";

interface StartRunViewProps {
  machines: MachineSummary[];
  selectedMachine: MachineSummary;
  onSelectMachine: (machineId: string) => void;
  instances: InstanceSnapshot[];
  onOpenInstance: (instanceId: string) => void;
  mermaidDiagram: string;
  simplifiedGraph: SimplifiedGraph | null;
  onStartRun: (opts: { id?: string; input?: Record<string, unknown> }) => Promise<void>;
}

export function StartRunView({
  machines,
  selectedMachine,
  onSelectMachine,
  instances,
  onOpenInstance,
  mermaidDiagram,
  simplifiedGraph,
  onStartRun,
}: StartRunViewProps) {
  const [tab, setTab] = useState<"new" | "diagram">("new");
  const [runsMenuOpen, setRunsMenuOpen] = useState(false);
  const [instanceId, setInstanceId] = useState("");
  const [submitting, setSubmitting] = useState(false);
  const [errorBanner, setErrorBanner] = useState<{
    title: string;
    detail: string;
  } | null>(null);
  const [diagramMode, setDiagramMode] = useState<"summary" | "full">("summary");

  const inputSchema = selectedMachine.input_schema;
  const hasInputs = Boolean(
    inputSchema?.properties && Object.keys(inputSchema.properties).length > 0,
  );

  const handleLaunch = async (values?: Record<string, unknown>) => {
    setSubmitting(true);
    setErrorBanner(null);
    try {
      await onStartRun({
        id: instanceId.trim() || undefined,
        input: values && Object.keys(values).length > 0 ? values : undefined,
      });
    } catch (err) {
      if (err instanceof ApiError) {
        if (err.status === 412) {
          setErrorBanner({
            title: "412 PRECONDITION FAILED · MISSING SECRETS",
            detail: err.message,
          });
        } else if (err.status === 409) {
          setErrorBanner({
            title: "409 CONFLICT · DUPLICATE INSTANCE ID",
            detail: err.message,
          });
        } else {
          setErrorBanner({
            title: `${err.status} ERROR`,
            detail: err.message,
          });
        }
      } else {
        setErrorBanner({
          title: "FAILED TO START RUN",
          detail: err instanceof Error ? err.message : String(err),
        });
      }
    } finally {
      setSubmitting(false);
    }
  };

  return (
    <div className="starness-observatory-bg min-h-dvh w-full">
      <div className="mx-auto flex min-h-dvh w-full max-w-[640px] flex-col gap-6 px-4 py-6 sm:px-6 sm:py-12">
        {/* Header */}
        <header className="flex flex-col gap-2">
          <div className="flex items-start justify-between gap-3">
            <div className="min-w-0">
              {machines.length > 1 && (
                <div className="mb-1.5">
                  <select
                    aria-label="Select statechart"
                    value={selectedMachine.id}
                    onChange={(e) => onSelectMachine(e.target.value)}
                    className="starness-input rounded-lg border border-sky-300/20 bg-[#0d1424] px-2.5 py-1 font-mono text-xs text-slate-300"
                  >
                    {machines.map((m) => (
                      <option key={m.id} value={m.id}>
                        {m.id}
                      </option>
                    ))}
                  </select>
                </div>
              )}
              <h1 className="truncate text-2xl font-bold text-slate-50 sm:text-3xl">
                {humanizeTitle(selectedMachine.id)}
              </h1>
              <p className="mt-1 font-mono text-xs text-slate-400">
                {selectedMachine.id}
                {selectedMachine.description ? ` · ${selectedMachine.description}` : ""}
              </p>
            </div>

            {/* Runs (N) menu button */}
            <div className="relative shrink-0">
              <button
                type="button"
                onClick={() => setRunsMenuOpen((v) => !v)}
                aria-expanded={runsMenuOpen}
                className="starness-btn inline-flex min-h-[40px] cursor-pointer items-center gap-1.5 rounded-xl border border-sky-300/20 bg-[#0d1424] px-3.5 text-xs font-medium text-slate-200 hover:border-sky-300/35"
              >
                <span>Runs ({instances.length})</span>
                <span aria-hidden="true" className="text-slate-400">
                  ▾
                </span>
              </button>

              {runsMenuOpen && (
                <div className="absolute right-0 z-30 mt-2 w-72 overflow-hidden rounded-xl border border-sky-300/25 bg-[#070d1c] shadow-2xl">
                  <div className="border-b border-sky-300/15 px-3 py-2 font-mono text-[10px] font-semibold uppercase tracking-wider text-slate-400">
                    Recent runs
                  </div>
                  {instances.length === 0 ? (
                    <div className="px-3 py-4 text-xs text-slate-400">
                      No runs yet for {selectedMachine.id}.
                    </div>
                  ) : (
                    <ul className="max-h-64 divide-y divide-sky-300/10 overflow-y-auto">
                      {instances.map((inst) => (
                        <li key={inst.id}>
                          <button
                            type="button"
                            onClick={() => {
                              setRunsMenuOpen(false);
                              onOpenInstance(inst.id);
                            }}
                            className="flex w-full cursor-pointer items-center justify-between px-3 py-2.5 text-left transition-colors hover:bg-[#0d1424]"
                          >
                            <div className="min-w-0">
                              <div className="truncate font-mono text-xs font-medium text-slate-100">
                                {inst.id}
                              </div>
                              <div className="truncate font-mono text-[11px] text-slate-400">
                                {inst.active_states.join(", ") || inst.status}
                              </div>
                            </div>
                            <span
                              className={`ml-2 shrink-0 rounded-full px-2 py-0.5 font-mono text-[10px] ${
                                inst.status === "completed"
                                  ? "bg-emerald-400/15 text-emerald-300"
                                  : inst.status === "failed"
                                    ? "bg-rose-400/15 text-rose-300"
                                    : inst.status === "active"
                                      ? "bg-sky-400/15 text-sky-300"
                                      : "bg-slate-400/15 text-slate-300"
                              }`}
                            >
                              {inst.status}
                            </span>
                          </button>
                        </li>
                      ))}
                    </ul>
                  )}
                </div>
              )}
            </div>
          </div>

          {/* Inline Tabs: New run | Diagram */}
          <div className="mt-2 flex gap-5 border-b border-sky-300/15">
            <button
              type="button"
              onClick={() => setTab("new")}
              className={`cursor-pointer border-b-2 pb-2.5 text-sm font-medium transition-colors ${
                tab === "new"
                  ? "border-[#38bdf8] text-slate-50"
                  : "border-transparent text-slate-400 hover:text-slate-200"
              }`}
            >
              New run
            </button>
            <button
              type="button"
              onClick={() => setTab("diagram")}
              className={`cursor-pointer border-b-2 pb-2.5 text-sm font-medium transition-colors ${
                tab === "diagram"
                  ? "border-[#38bdf8] text-slate-50"
                  : "border-transparent text-slate-400 hover:text-slate-200"
              }`}
            >
              Diagram
            </button>
          </div>
        </header>

        {/* Body */}
        {tab === "new" ? (
          <section className="flex flex-col gap-4 rounded-2xl border border-sky-300/15 bg-[#0d1424] p-5 sm:p-6">
            {errorBanner && (
              <div
                role="alert"
                className="flex flex-col gap-1 rounded-xl border border-rose-400/35 bg-rose-500/10 px-3.5 py-3"
              >
                <div className="font-mono text-[10px] font-semibold tracking-wider text-rose-300">
                  {errorBanner.title}
                </div>
                <div className="text-xs leading-relaxed text-rose-200">
                  {errorBanner.detail}
                </div>
              </div>
            )}

            {hasInputs ? (
              <TypedSchemaForm
                schema={inputSchema}
                defaults={selectedMachine.default_context}
                submitLabel="Start run"
                submittingLabel="Starting…"
                submitting={submitting}
                showInstanceIdField
                instanceId={instanceId}
                onInstanceIdChange={setInstanceId}
                onSubmit={(vals) => handleLaunch(vals)}
              />
            ) : (
              <div className="flex flex-col gap-4">
                <div className="flex flex-col gap-3 rounded-xl border border-sky-300/15 bg-[#070d1c] p-4 sm:flex-row sm:items-center sm:justify-between">
                  <div className="flex flex-col gap-0.5">
                    <div className="text-sm font-semibold text-slate-100">
                      No inputs required
                    </div>
                    <div className="text-xs text-slate-400">
                      Starts immediately in{" "}
                      <code className="text-slate-300">{selectedMachine.initial}</code>.
                    </div>
                  </div>
                  <button
                    type="button"
                    disabled={submitting}
                    onClick={() => handleLaunch()}
                    className="starness-btn inline-flex min-h-[44px] shrink-0 cursor-pointer items-center justify-center gap-2 whitespace-nowrap rounded-xl bg-[#38bdf8] px-5 text-sm font-semibold text-[#030712] hover:bg-sky-300 disabled:opacity-75 sm:min-h-[40px]"
                  >
                    {submitting && <SpinnerIcon className="h-4 w-4 text-[#030712]" />}
                    <span>{submitting ? "Starting…" : "Start run"}</span>
                  </button>
                </div>

                <div className="flex flex-col gap-1.5">
                  <div className="flex items-center justify-between">
                    <label
                      htmlFor="zero-input-instance-id"
                      className="text-xs font-medium text-slate-300"
                    >
                      Instance ID (optional)
                    </label>
                    <span className="font-mono text-[11px] text-slate-400">id: str</span>
                  </div>
                  <input
                    id="zero-input-instance-id"
                    type="text"
                    disabled={submitting}
                    value={instanceId}
                    placeholder="Auto-generated if left blank"
                    onChange={(e) => setInstanceId(e.target.value)}
                    className="starness-input min-h-[44px] w-full rounded-xl border border-sky-300/15 bg-[#070d1c] px-3 py-2 font-mono text-sm text-slate-100 placeholder:text-slate-400"
                  />
                </div>
              </div>
            )}
          </section>
        ) : (
          <section className="flex min-h-[420px] flex-col overflow-hidden rounded-2xl border border-sky-300/15 bg-[#0d1424]">
            <div className="flex items-center justify-between border-b border-sky-300/15 bg-[#070d1c] px-4 py-2.5">
              <span className="font-mono text-xs text-slate-400">
                {selectedMachine.id} · statechart
              </span>
              <div className="inline-flex rounded-lg bg-[#0d1424] p-0.5">
                {(["summary", "full"] as const).map((m) => (
                  <button
                    key={m}
                    type="button"
                    onClick={() => setDiagramMode(m)}
                    className={`cursor-pointer rounded-md px-2.5 py-1 text-xs font-medium capitalize ${
                      diagramMode === m
                        ? "bg-[#38bdf8] text-[#030712]"
                        : "text-slate-400 hover:text-slate-200"
                    }`}
                  >
                    {m}
                  </button>
                ))}
              </div>
            </div>
            <div className="flex-1 overflow-auto p-2">
              {diagramMode === "summary" && simplifiedGraph ? (
                <ConstellationDiagram graph={simplifiedGraph} variant="summary" />
              ) : (
                <MermaidDiagram source={mermaidDiagram} activeStates={[]} />
              )}
            </div>
          </section>
        )}

        <StarnessFooter />
      </div>
    </div>
  );
}
