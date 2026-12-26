import { useEffect, useState } from "react";
import type {
  InstanceSnapshot,
  MachineSecretStatus,
  MachineSummary,
  SimplifiedGraph,
} from "../api";
import { ApiError, setMachineSecret } from "../api";
import { humanizeTitle } from "../lib/format";
import { ConstellationDiagram } from "./ConstellationDiagram";
import { DiagramViewport } from "./DiagramViewport";
import { MermaidDiagram } from "./MermaidDiagram";
import { StarnessFooter } from "./StarnessFooter";
import { SpinnerIcon, TypedSchemaForm } from "./TypedSchemaForm";

interface StartRunViewProps {
  selectedMachine: MachineSummary;
  instances: InstanceSnapshot[];
  mermaidDiagram: string;
  simplifiedGraph: SimplifiedGraph | null;
  onBackHome: () => void;
  onViewRuns: () => void;
  onShareWorkflow: () => void;
  onSecretsUpdated: () => Promise<void>;
  onStartRun: (opts: { id?: string; input?: Record<string, unknown> }) => Promise<void>;
}

function SecretsDisclosure({
  machineId,
  secrets,
  onSecretsUpdated,
}: {
  machineId: string;
  secrets: MachineSecretStatus[];
  onSecretsUpdated: () => Promise<void>;
}) {
  const configuredCount = secrets.filter((s) => s.configured).length;
  const allConfigured = configuredCount === secrets.length;
  const missingRequired = secrets.filter((s) => !s.optional && !s.configured);

  const [expanded, setExpanded] = useState(!allConfigured);
  const [drafts, setDrafts] = useState<Record<string, string>>({});
  const [savingName, setSavingName] = useState<string | null>(null);
  const [savedName, setSavedName] = useState<string | null>(null);
  const [saveError, setSaveError] = useState<string | null>(null);

  useEffect(() => {
    setExpanded(!allConfigured);
    setDrafts({});
    setSaveError(null);
  }, [machineId, allConfigured]);

  const handleSave = async (name: string) => {
    const val = (drafts[name] ?? "").trim();
    if (!val) return;
    setSavingName(name);
    setSaveError(null);
    try {
      await setMachineSecret(machineId, name, val);
      setDrafts((prev) => ({ ...prev, [name]: "" }));
      setSavedName(name);
      await onSecretsUpdated();
      setTimeout(() => setSavedName((cur) => (cur === name ? null : cur)), 2000);
    } catch (err) {
      setSaveError(err instanceof Error ? err.message : String(err));
    } finally {
      setSavingName(null);
    }
  };

  return (
    <div className="rounded-xl border border-sky-300/15 bg-[#070d1c]">
      <button
        type="button"
        onClick={() => setExpanded((v) => !v)}
        aria-expanded={expanded}
        className="flex w-full cursor-pointer items-center justify-between gap-2 px-3.5 py-2.5 text-left"
      >
        <div className="flex items-center gap-2 font-mono text-xs">
          {allConfigured ? (
            <span className="text-emerald-400">
              ✓ Secrets ({configuredCount}/{secrets.length} set)
            </span>
          ) : (
            <span className="text-slate-200">
              Secrets ({configuredCount}/{secrets.length} set)
            </span>
          )}
          {missingRequired.length > 0 && (
            <span className="rounded-full border border-sky-300/20 bg-[#0d1424] px-2 py-0.5 text-[10px] text-slate-300">
              {missingRequired.length} required
            </span>
          )}
        </div>
        <svg
          width="14"
          height="14"
          viewBox="0 0 24 24"
          fill="none"
          stroke="currentColor"
          strokeWidth="2"
          strokeLinecap="round"
          strokeLinejoin="round"
          aria-hidden="true"
          className={`shrink-0 text-slate-400 transition-transform ${expanded ? "rotate-180" : ""}`}
        >
          <path d="m6 9 6 6 6-6" />
        </svg>
      </button>

      {expanded && (
        <div className="flex flex-col gap-3 border-t border-sky-300/10 px-3.5 py-3">
          {saveError && (
            <p role="alert" className="text-xs text-rose-300">
              {saveError}
            </p>
          )}
          {secrets.map((s) => {
            const val = drafts[s.name] ?? "";
            const isSaving = savingName === s.name;
            const justSaved = savedName === s.name;
            return (
              <div key={s.name} className="flex flex-col gap-1.5">
                <div className="flex items-center justify-between gap-2 font-mono text-[11px]">
                  <div className="flex items-center gap-2">
                    <label htmlFor={`secret-${s.name}`} className="font-semibold text-slate-200">
                      {s.name}
                    </label>
                    <span className="text-slate-400">
                      {s.optional ? "optional" : "required"}
                    </span>
                  </div>
                  <span className={s.configured ? "text-emerald-400" : "text-slate-400"}>
                    {justSaved ? "Saved ✓" : s.configured ? "✓ Set" : "Not set"}
                  </span>
                </div>
                <div className="flex items-center gap-2">
                  <input
                    id={`secret-${s.name}`}
                    type="password"
                    autoComplete="off"
                    value={val}
                    disabled={isSaving}
                    placeholder={
                      s.configured ? "•••••••• (enter new value to rotate)" : `Set ${s.name}…`
                    }
                    onChange={(e) =>
                      setDrafts((prev) => ({ ...prev, [s.name]: e.target.value }))
                    }
                    onKeyDown={(e) => {
                      if (e.key === "Enter" && val.trim()) {
                        e.preventDefault();
                        void handleSave(s.name);
                      }
                    }}
                    className="starness-input min-h-[38px] flex-1 rounded-lg border border-sky-300/15 bg-[#030712] px-3 py-1.5 font-mono text-xs text-slate-100 placeholder:text-slate-500"
                  />
                  <button
                    type="button"
                    disabled={isSaving || !val.trim()}
                    onClick={() => void handleSave(s.name)}
                    className="starness-btn min-h-[38px] shrink-0 cursor-pointer rounded-lg border border-sky-300/25 bg-[#0d1424] px-3 text-xs font-medium text-slate-200 hover:border-sky-300/45 disabled:cursor-not-allowed disabled:opacity-45"
                  >
                    {isSaving ? "Saving…" : "Save"}
                  </button>
                </div>
              </div>
            );
          })}
          {missingRequired.length > 0 && (
            <p className="text-[11px] text-slate-400">
              Save required secrets above before starting a run. Values are stored in the server
              keychain and never echoed back.
            </p>
          )}
        </div>
      )}
    </div>
  );
}

export function StartRunView({
  selectedMachine,
  instances,
  mermaidDiagram,
  simplifiedGraph,
  onBackHome,
  onViewRuns,
  onShareWorkflow,
  onSecretsUpdated,
  onStartRun,
}: StartRunViewProps) {
  const [instanceId, setInstanceId] = useState("");
  const [submitting, setSubmitting] = useState(false);
  const [errorBanner, setErrorBanner] = useState<{
    title: string;
    detail: string;
  } | null>(null);
  const [diagramMode, setDiagramMode] = useState<"summary" | "detailed">("summary");
  const [zoom, setZoom] = useState(1);
  const [offset, setOffset] = useState({ x: 0, y: 0 });

  const inputSchema = selectedMachine.input_schema;
  const hasInputs = Boolean(
    inputSchema?.properties && Object.keys(inputSchema.properties).length > 0,
  );
  const secrets = selectedMachine.secrets ?? [];
  const hasMissingRequiredSecrets = secrets.some((s) => !s.optional && !s.configured);

  const handleLaunch = async (values?: Record<string, unknown>) => {
    if (hasMissingRequiredSecrets) return;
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

  const secretsBlock =
    secrets.length > 0 ? (
      <SecretsDisclosure
        machineId={selectedMachine.id}
        secrets={secrets}
        onSecretsUpdated={onSecretsUpdated}
      />
    ) : null;

  return (
    <div className="starness-observatory-bg min-h-dvh w-full">
      <div className="mx-auto flex min-h-dvh w-full max-w-[680px] flex-col gap-6 px-4 py-6 sm:px-6 sm:py-10">
        {/* Header */}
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
                {humanizeTitle(selectedMachine.id)}
              </h1>
              <p className="mt-1 font-mono text-xs text-slate-400">
                {selectedMachine.id}
                {selectedMachine.description ? ` · ${selectedMachine.description}` : ""}
              </p>
            </div>

            <button
              type="button"
              onClick={onShareWorkflow}
              className="starness-btn inline-flex min-h-[38px] shrink-0 cursor-pointer items-center gap-1.5 whitespace-nowrap rounded-xl border border-sky-300/20 bg-[#0d1424] px-3.5 text-xs font-medium text-slate-200 hover:border-sky-300/40"
            >
              Share
            </button>
          </div>

          {/* Inline Underline Tabs: New run | Runs (N) */}
          <div className="mt-2 flex gap-5 border-b border-sky-300/15">
            <button
              type="button"
              className="cursor-pointer border-b-2 border-[#38bdf8] pb-2.5 text-sm font-semibold text-slate-50"
            >
              New run
            </button>
            <button
              type="button"
              onClick={onViewRuns}
              className="cursor-pointer border-b-2 border-transparent pb-2.5 text-sm font-medium text-slate-400 hover:text-slate-200"
            >
              Runs ({instances.length})
            </button>
          </div>
        </header>

        {/* Start Run Form Card */}
        <section className="flex flex-col gap-4 rounded-2xl border border-sky-300/15 bg-[#0d1424] p-5 sm:p-6">
          {errorBanner && (
            <div
              role="alert"
              className="flex flex-col gap-1 rounded-xl border border-rose-400/35 bg-rose-500/10 px-3.5 py-3"
            >
              <div className="font-mono text-[10px] font-semibold tracking-wider text-rose-300">
                {errorBanner.title}
              </div>
              <div className="text-xs leading-relaxed text-rose-200">{errorBanner.detail}</div>
            </div>
          )}

          {hasInputs ? (
            <TypedSchemaForm
              schema={inputSchema}
              defaults={selectedMachine.default_context}
              submitLabel="Start run"
              submittingLabel="Starting…"
              submitting={submitting}
              submitDisabled={hasMissingRequiredSecrets}
              showInstanceIdField
              instanceId={instanceId}
              onInstanceIdChange={setInstanceId}
              extraContent={secretsBlock}
              onSubmit={(vals) => handleLaunch(vals)}
            />
          ) : (
            <div className="flex flex-col gap-4">
              {secretsBlock}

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

              <div className="flex flex-col gap-3 rounded-xl border border-sky-300/15 bg-[#070d1c] p-4 sm:flex-row sm:items-center sm:justify-between">
                <div className="flex flex-col gap-0.5">
                  <div className="text-sm font-semibold text-slate-100">No inputs required</div>
                  <div className="text-xs text-slate-400">
                    Starts immediately in{" "}
                    <code className="text-slate-300">{selectedMachine.initial}</code>.
                  </div>
                </div>
                <button
                  type="button"
                  disabled={submitting || hasMissingRequiredSecrets}
                  onClick={() => handleLaunch()}
                  className="starness-btn inline-flex min-h-[44px] shrink-0 cursor-pointer items-center justify-center gap-2 whitespace-nowrap rounded-xl bg-[#38bdf8] px-5 text-sm font-semibold text-[#030712] hover:bg-sky-300 disabled:cursor-not-allowed disabled:opacity-45 sm:min-h-[40px]"
                >
                  {submitting && <SpinnerIcon className="h-4 w-4 text-[#030712]" />}
                  <span>{submitting ? "Starting…" : "Start run"}</span>
                </button>
              </div>
            </div>
          )}
        </section>

        {/* Inline Workflow Diagram Card */}
        <section className="flex flex-col overflow-hidden rounded-2xl border border-sky-300/15 bg-[#0d1424]">
          <div className="flex flex-wrap items-center justify-between gap-2 border-b border-sky-300/15 bg-[#070d1c] px-4 py-2.5">
            <span className="font-mono text-[11px] font-semibold uppercase tracking-wider text-slate-400">
              Workflow diagram
            </span>
            <div className="flex items-center gap-2">
              <div className="inline-flex rounded-lg bg-[#0d1424] p-0.5">
                {(
                  [
                    ["summary", "Summary"],
                    ["detailed", "Detailed"],
                  ] as const
                ).map(([mode, label]) => (
                  <button
                    key={mode}
                    type="button"
                    onClick={() => {
                      setDiagramMode(mode);
                      setZoom(1);
                      setOffset({ x: 0, y: 0 });
                    }}
                    className={`cursor-pointer rounded-md px-2.5 py-1 text-xs font-medium ${
                      diagramMode === mode
                        ? "bg-[#38bdf8] text-[#030712]"
                        : "text-slate-400 hover:text-slate-200"
                    }`}
                  >
                    {label}
                  </button>
                ))}
              </div>
              <div className="inline-flex items-center gap-1 font-mono text-xs text-slate-300">
                <button
                  type="button"
                  onClick={() => setZoom((z) => Math.max(0.5, Number((z - 0.15).toFixed(2))))}
                  aria-label="Zoom out"
                  className="flex h-7 w-7 cursor-pointer items-center justify-center rounded-md border border-sky-300/15 bg-[#0d1424] hover:border-sky-300/35"
                >
                  −
                </button>
                <button
                  type="button"
                  onClick={() => setZoom((z) => Math.min(2.5, Number((z + 0.15).toFixed(2))))}
                  aria-label="Zoom in"
                  className="flex h-7 w-7 cursor-pointer items-center justify-center rounded-md border border-sky-300/15 bg-[#0d1424] hover:border-sky-300/35"
                >
                  +
                </button>
                <button
                  type="button"
                  onClick={() => {
                    setZoom(1);
                    setOffset({ x: 0, y: 0 });
                  }}
                  className="h-7 cursor-pointer rounded-md border border-sky-300/15 bg-[#0d1424] px-2 text-[11px] hover:border-sky-300/35"
                >
                  Reset
                </button>
              </div>
            </div>
          </div>

          <div className="h-[340px] w-full">
            <DiagramViewport
              zoom={zoom}
              offset={offset}
              onZoomChange={setZoom}
              onOffsetChange={setOffset}
            >
              {diagramMode === "summary" && simplifiedGraph ? (
                <ConstellationDiagram graph={simplifiedGraph} variant="summary" />
              ) : (
                <MermaidDiagram
                  source={mermaidDiagram}
                  activeStates={[]}
                  graph={simplifiedGraph}
                  hideControls
                />
              )}
            </DiagramViewport>
          </div>
        </section>

        <StarnessFooter />
      </div>
    </div>
  );
}
