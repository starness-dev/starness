import { useEffect, useRef, useState } from "react";
import { JSONUIProvider, Renderer } from "@json-render/react";
import type {
  AcceptedEventSchema,
  InstanceSnapshot,
  MachineSummary,
  TraceRecord,
  UploadedFile,
} from "../api";
import {
  formatDurationMs,
  formatSchemaType,
  humanizeEvent,
  humanizeField,
  humanizeTitle,
  isDangerEvent,
} from "../lib/format";
import { deepMergePayload, type LayeredStateStore } from "../lib/layeredStore";
import { starnessRegistry } from "../registry";
import { ConversationView, LiveTracesContext, UploadFileContext } from "./AiElements";
import { MessageResponse } from "@/components/ai-elements/message";
import { StarnessFooter } from "./StarnessFooter";
import { SpinnerIcon, TypedSchemaForm } from "./TypedSchemaForm";

interface ActiveRunViewProps {
  machine: MachineSummary | null;
  snapshot: InstanceSnapshot;
  traces: TraceRecord[];
  stateStore: LayeredStateStore;
  submittingEvent: string | null;
  errorMessage: string | null;
  onDismissError: () => void;
  onSendEvent: (
    eventName: string,
    payload?: Record<string, unknown>,
    draftFields?: string[],
  ) => Promise<void>;
  onCancelRun: () => Promise<void>;
  onUploadFile: (file: Blob, filename: string, mime?: string) => Promise<UploadedFile>;
  onOpenInspect: (initialTab?: "diagram" | "activity") => void;
  onBackToWorkflow: () => void;
  onShareInstance: () => void;
}

function isErrorTerminal(snapshot: InstanceSnapshot): boolean {
  if (snapshot.status === "failed") return true;
  if (snapshot.status === "completed") {
    const leaf = snapshot.active_states[0]?.split(".").pop()?.toLowerCase() ?? "";
    return ["failed", "error", "aborted", "timed_out", "timeout_failed"].includes(leaf);
  }
  return false;
}

function getLatestRunningInfo(traces: TraceRecord[], activeStates: string[]) {
  const latestState = activeStates[0] ?? "running";
  let moduleLabel = "@starness/invoke";
  let startedAtMs: number | undefined;
  let seq: number | undefined;
  let progressTag: string | null = null;
  let progressLine: string | null = null;

  for (let i = traces.length - 1; i >= 0; i--) {
    const t = traces[i];
    if (!progressLine && t.kind === "service_progress") {
      const channel = typeof t.channel === "string" ? t.channel : "Stream";
      const text =
        typeof t.text === "string"
          ? t.text
          : typeof t.message === "string"
            ? t.message
            : typeof t.summary === "string"
              ? t.summary
              : null;
      if (text) {
        progressTag = channel;
        progressLine = text;
      }
    }
    if (t.kind === "service_started") {
      seq = t.seq;
      startedAtMs = t.timestamp_ms;
      const src = typeof t.src === "string" ? t.src : typeof t.service === "string" ? t.service : "";
      if (src.startsWith("@starness/")) {
        moduleLabel = src;
      } else if (src.includes("acp")) {
        moduleLabel = "@starness/acp";
      } else if (src.includes("llm")) {
        moduleLabel = "@starness/llm";
      } else if (src.includes("decide")) {
        moduleLabel = "@starness/decide";
      } else if (src.includes("http")) {
        moduleLabel = "@starness/http";
      } else if (src.includes("exec")) {
        moduleLabel = "@starness/exec";
      } else if (src.includes("mcp")) {
        moduleLabel = "@starness/mcp";
      } else if (src) {
        moduleLabel = src;
      }
      break;
    }
  }

  return {
    state: latestState,
    moduleLabel,
    startedAtMs,
    seq,
    progressTag,
    progressLine,
  };
}

const VALID_MESSAGE_ROLES = new Set(["user", "assistant", "system", "tool"]);

function isConversationArray(val: unknown): val is Array<Record<string, unknown>> {
  if (!Array.isArray(val) || val.length === 0) return false;
  return val.every((item) => {
    if (!item || typeof item !== "object" || Array.isArray(item)) return false;
    const obj = item as Record<string, unknown>;
    return (
      typeof obj.role === "string" &&
      VALID_MESSAGE_ROLES.has(obj.role.toLowerCase()) &&
      ("text" in obj || "parts" in obj || "raw" in obj)
    );
  });
}

function isMarkdownLike(val: string): boolean {
  return val.length > 80 || /\n|\*\*|^#{1,3}\s|^[-*]\s|```/m.test(val);
}

function isCompactScalar(val: unknown): boolean {
  if (typeof val === "number" || typeof val === "boolean") return true;
  if (typeof val === "string") return val.length <= 80 && !val.includes("\n");
  return false;
}

function stripNoisyFields(val: unknown): unknown {
  if (Array.isArray(val)) return val.map(stripNoisyFields);
  if (val && typeof val === "object") {
    const out: Record<string, unknown> = {};
    for (const [k, v] of Object.entries(val as Record<string, unknown>)) {
      if (k === "raw" || k === "signature" || v === null || v === undefined || v === "") continue;
      if (Array.isArray(v) && v.length === 0) continue;
      out[k] = stripNoisyFields(v);
    }
    return out;
  }
  return val;
}

function formatContextValue(val: unknown): string {
  if (val === null || val === undefined) return "—";
  if (typeof val === "string") return val;
  if (typeof val === "number" || typeof val === "boolean") return String(val);
  try {
    return JSON.stringify(stripNoisyFields(val), null, 2);
  } catch {
    return String(val);
  }
}

function Layer1ContextValue({
  val,
  traces,
  isActive,
}: {
  val: unknown;
  traces: TraceRecord[];
  isActive: boolean;
}) {
  if (isConversationArray(val)) {
    return (
      <LiveTracesContext.Provider value={{ traces, isActive }}>
        <ConversationView messages={val} />
      </LiveTracesContext.Provider>
    );
  }

  if (typeof val === "string") {
    if (isMarkdownLike(val)) {
      return (
        <div className="prose prose-invert prose-sm max-w-none text-slate-100">
          <MessageResponse>{val}</MessageResponse>
        </div>
      );
    }
    return <div className="whitespace-pre-wrap break-words text-sm text-slate-100">{val}</div>;
  }

  if (typeof val === "number" || typeof val === "boolean") {
    return <div className="font-mono text-sm text-slate-100">{String(val)}</div>;
  }

  const cleaned = stripNoisyFields(val);
  if (cleaned && typeof cleaned === "object" && !Array.isArray(cleaned)) {
    const entries = Object.entries(cleaned as Record<string, unknown>);
    if (entries.length > 0 && entries.length <= 6 && entries.every(([, v]) => isCompactScalar(v))) {
      return (
        <dl className="grid grid-cols-1 gap-2 sm:grid-cols-2">
          {entries.map(([k, v]) => (
            <div key={k} className="rounded-lg border border-sky-300/10 bg-[#070d1c] px-3 py-2">
              <dt className="font-mono text-[10px] text-slate-400">{k}</dt>
              <dd className="mt-0.5 break-all font-mono text-xs text-slate-100">{String(v)}</dd>
            </div>
          ))}
        </dl>
      );
    }
  }

  const summary = Array.isArray(val)
    ? `${val.length} ${val.length === 1 ? "item" : "items"}`
    : `${Object.keys((cleaned as Record<string, unknown>) ?? {}).length} fields`;

  return (
    <details className="rounded-xl border border-sky-300/15 bg-[#070d1c]">
      <summary className="cursor-pointer px-3 py-2 font-mono text-xs text-slate-300 hover:text-slate-100">
        View structured data ({summary})
      </summary>
      <pre className="max-h-72 overflow-auto border-t border-sky-300/10 p-3 font-mono text-xs leading-relaxed text-slate-200">
        {formatContextValue(val)}
      </pre>
    </details>
  );
}

export function ActiveRunView({
  machine,
  snapshot,
  traces,
  stateStore,
  submittingEvent,
  errorMessage,
  onDismissError,
  onSendEvent,
  onCancelRun,
  onUploadFile,
  onOpenInspect,
  onBackToWorkflow,
  onShareInstance,
}: ActiveRunViewProps) {
  const [secondaryDialogEvent, setSecondaryDialogEvent] =
    useState<AcceptedEventSchema | null>(null);
  const [cancelling, setCancelling] = useState(false);
  const [copiedOutput, setCopiedOutput] = useState(false);
  const [nowMs, setNowMs] = useState(() => Date.now());
  const dialogRef = useRef<HTMLDialogElement | null>(null);

  useEffect(() => {
    const dlg = dialogRef.current;
    if (!dlg) return;
    if (secondaryDialogEvent) {
      if (!dlg.open) dlg.showModal();
    } else if (dlg.open) {
      dlg.close();
    }
  }, [secondaryDialogEvent]);

  useEffect(() => {
    const hasTimer =
      snapshot.status === "waiting" &&
      typeof snapshot.next_wake_at_epoch_ms === "number" &&
      snapshot.next_wake_at_epoch_ms > Date.now();
    if (snapshot.status !== "active" && !hasTimer) return;
    const id = window.setInterval(() => setNowMs(Date.now()), hasTimer ? 1000 : 250);
    return () => window.clearInterval(id);
  }, [snapshot.status, snapshot.next_wake_at_epoch_ms]);

  const errorTerminal = isErrorTerminal(snapshot);
  const displayError =
    snapshot.error ||
    (typeof snapshot.context?.error === "string" && snapshot.context.error.trim()
      ? snapshot.context.error
      : "Run terminated with an unspecified error.");
  const activeStateLabel = snapshot.active_states.join(", ") || snapshot.status;
  const activeStateDesc = snapshot.active_states
    .map((sid) => snapshot.active_state_descriptions?.[sid])
    .filter(Boolean)
    .join(" · ");

  // Accepted events (prefer structured accepted_events, fall back to allowed_events)
  const acceptedEvents: AcceptedEventSchema[] =
    snapshot.accepted_events && snapshot.accepted_events.length > 0
      ? snapshot.accepted_events
      : (snapshot.allowed_events ?? []).map((name) => ({ name }));

  const primaryEvent = acceptedEvents[0] ?? null;
  const secondaryEvents = acceptedEvents.slice(1);

  // Context summary entries (skip null/empty internal fields)
  const contextEntries = Object.entries(snapshot.context ?? {}).filter(([, val]) => {
    if (val === null || val === undefined || val === "") return false;
    if (Array.isArray(val) && val.length === 0) return false;
    return true;
  });

  const runningInfo = getLatestRunningInfo(traces, snapshot.active_states);
  const elapsedMs = runningInfo.startedAtMs
    ? Math.max(0, nowMs - runningInfo.startedAtMs)
    : Math.max(0, nowMs - snapshot.updated_at_ms);

  const handleCopyOutput = async () => {
    try {
      const text =
        typeof snapshot.output === "string"
          ? snapshot.output
          : JSON.stringify(snapshot.output ?? {}, null, 2);
      await navigator.clipboard.writeText(text);
      setCopiedOutput(true);
      setTimeout(() => setCopiedOutput(false), 1800);
    } catch {
      // Ignore clipboard unavailability
    }
  };

  return (
    <div className="starness-observatory-bg min-h-dvh w-full">
      <div className="mx-auto flex min-h-dvh w-full max-w-[680px] flex-col gap-5 px-4 py-6 sm:px-6 sm:py-10">
        {/* Single-Run Header */}
        <header className="flex flex-col gap-2">
          <button
            type="button"
            onClick={onBackToWorkflow}
            className="w-fit cursor-pointer font-mono text-xs text-slate-400 transition-colors hover:text-sky-300"
          >
            ← {humanizeTitle(snapshot.machine)}
          </button>

          <div className="flex items-start justify-between gap-3">
            <div className="min-w-0 flex flex-col gap-1.5">
              <h1 className="truncate text-2xl font-bold text-slate-50 sm:text-3xl">
                {humanizeTitle(snapshot.machine)}
              </h1>
              <p className="truncate font-mono text-xs text-slate-400">
                {snapshot.id} · {snapshot.machine}
                {activeStateDesc ? ` · ${activeStateDesc}` : ""}
              </p>
              <div className="mt-0.5 flex flex-wrap items-center gap-2">
                <span
                  className={`inline-flex items-center gap-1.5 rounded-full border px-2.5 py-0.5 font-mono text-[11px] ${
                    errorTerminal
                      ? "border-rose-400/35 bg-rose-400/10 text-rose-300"
                      : snapshot.status === "completed"
                        ? "border-emerald-400/35 bg-emerald-400/10 text-emerald-300"
                        : snapshot.status === "active"
                          ? "border-sky-400/35 bg-sky-400/10 text-sky-300"
                          : "border-slate-400/30 bg-slate-400/10 text-slate-200"
                  }`}
                >
                  {snapshot.status === "active" ? (
                    <SpinnerIcon className="h-3 w-3 text-[#38bdf8]" />
                  ) : (
                    <span
                      className={`h-1.5 w-1.5 rounded-full ${
                        errorTerminal
                          ? "bg-rose-400"
                          : snapshot.status === "completed"
                            ? "bg-emerald-400"
                            : "bg-slate-400"
                      }`}
                    />
                  )}
                  <span>{activeStateLabel}</span>
                </span>
              </div>
            </div>

            <div className="flex shrink-0 items-center gap-2">
              <button
                type="button"
                onClick={onShareInstance}
                className="starness-btn inline-flex min-h-[40px] cursor-pointer items-center rounded-xl border border-sky-300/20 bg-[#0d1424] px-3 text-xs font-medium text-slate-200 hover:border-sky-300/40 hover:text-white"
              >
                Share
              </button>
              <button
                type="button"
                onClick={() => onOpenInspect("diagram")}
                className="starness-btn inline-flex min-h-[40px] cursor-pointer items-center gap-2 rounded-xl border border-sky-300/25 bg-[#0d1424] px-3.5 text-xs font-semibold text-slate-200 hover:border-sky-300/45 hover:text-white"
              >
                <svg
                  width="14"
                  height="14"
                  viewBox="0 0 24 24"
                  fill="none"
                  stroke="currentColor"
                  strokeWidth="2"
                  aria-hidden="true"
                >
                  <rect x="3" y="3" width="18" height="18" rx="3" />
                  <path d="M15 3v18" />
                </svg>
                <span>Inspect</span>
              </button>
            </div>
          </div>
        </header>

        {/* Inline error banner (e.g. failed POST /events) */}
        {errorMessage && (
          <div
            role="alert"
            className="flex items-start justify-between gap-3 rounded-xl border border-rose-400/35 bg-rose-500/10 px-4 py-3 text-xs text-rose-200"
          >
            <span>{errorMessage}</span>
            <button
              type="button"
              onClick={onDismissError}
              className="shrink-0 cursor-pointer text-rose-300 hover:text-white"
              aria-label="Dismiss error"
            >
              ✕
            </button>
          </div>
        )}

        {/* Main Stage by Lifecycle Status */}
        <main className="flex flex-col gap-4">
          {/* TIMER PARKED BANNER (shown automatically when parked on an after timer) */}
          {snapshot.status === "waiting" &&
            typeof snapshot.next_wake_at_epoch_ms === "number" &&
            snapshot.next_wake_at_epoch_ms > nowMs && (
              <section className="flex items-center justify-between gap-3 rounded-2xl border border-sky-300/20 bg-[#0d1424] px-5 py-3.5">
                <div className="flex flex-col gap-0.5">
                  <div className="text-sm font-semibold text-slate-100">
                    Resumes in{" "}
                    <span className="font-mono text-sky-300">
                      {formatDurationMs(snapshot.next_wake_at_epoch_ms - nowMs)}
                    </span>
                  </div>
                  <div className="text-xs text-slate-400">
                    Parked on an <code className="font-mono text-slate-300">after</code> timer in{" "}
                    <code className="font-mono text-slate-300">{activeStateLabel}</code>.
                  </div>
                </div>
                <span className="shrink-0 rounded-md border border-sky-300/20 bg-[#070d1c] px-2.5 py-1 font-mono text-[11px] text-slate-300">
                  timer
                </span>
              </section>
            )}
          {/* COMPLETED (non-error terminal) */}
          {snapshot.status === "completed" && !errorTerminal && (
            <section className="flex flex-col gap-4 rounded-2xl border border-emerald-400/30 bg-[#0d1424] p-5 sm:p-6">
              <div className="flex items-center justify-between gap-2">
                <div className="flex items-center gap-2">
                  <span className="h-2 w-2 rounded-full bg-emerald-400" />
                  <h2 className="text-base font-semibold text-slate-50">
                    Finished in <code className="font-mono text-emerald-300">{activeStateLabel}</code>
                  </h2>
                </div>
                <span className="font-mono text-xs text-slate-400">
                  {formatDurationMs(snapshot.updated_at_ms - snapshot.created_at_ms)} total
                </span>
              </div>

              {snapshot.output !== null && snapshot.output !== undefined && (
                <div className="flex flex-col gap-2 rounded-xl border border-sky-300/15 bg-[#070d1c] p-4">
                  <div className="font-mono text-[10px] font-semibold uppercase tracking-wider text-slate-400">
                    Output
                  </div>
                  {typeof snapshot.output === "object" && !Array.isArray(snapshot.output) ? (
                    <dl className="flex flex-col gap-2 font-mono text-xs">
                      {Object.entries(snapshot.output as Record<string, unknown>).map(([k, v]) => (
                        <div key={k} className="flex items-baseline justify-between gap-4">
                          <dt className="text-slate-400">{k}</dt>
                          <dd className="break-all text-right text-slate-100">
                            {formatContextValue(v)}
                          </dd>
                        </div>
                      ))}
                    </dl>
                  ) : (
                    <pre className="overflow-x-auto whitespace-pre-wrap font-mono text-xs text-slate-100">
                      {formatContextValue(snapshot.output)}
                    </pre>
                  )}
                </div>
              )}

              <div className="flex flex-wrap justify-end gap-2">
                {snapshot.output !== null && snapshot.output !== undefined && (
                  <button
                    type="button"
                    onClick={handleCopyOutput}
                    className="starness-btn min-h-[40px] cursor-pointer rounded-xl border border-sky-300/20 bg-[#070d1c] px-4 text-xs font-medium text-slate-200 hover:border-sky-300/40"
                  >
                    {copiedOutput ? "Copied" : "Copy output"}
                  </button>
                )}
                <button
                  type="button"
                  onClick={() => onOpenInspect("activity")}
                  className="starness-btn min-h-[40px] cursor-pointer rounded-xl border border-sky-300/20 bg-[#070d1c] px-4 text-xs font-medium text-slate-200 hover:border-sky-300/40"
                >
                  Inspect run
                </button>
                <button
                  type="button"
                  onClick={onBackToWorkflow}
                  className="starness-btn min-h-[40px] cursor-pointer rounded-xl bg-[#38bdf8] px-4 text-xs font-semibold text-[#030712] hover:bg-sky-300"
                >
                  Start another run
                </button>
              </div>
            </section>
          )}

          {/* FAILED (status === "failed" OR error final state) */}
          {errorTerminal && (
            <section className="flex flex-col gap-4 rounded-2xl border border-rose-400/35 bg-[#0d1424] p-5 sm:p-6">
              <div className="flex items-center justify-between gap-2">
                <div className="flex items-center gap-2">
                  <span className="h-2 w-2 rounded-full bg-rose-400" />
                  <h2 className="text-base font-semibold text-rose-100">
                    Failed in <code className="font-mono text-rose-300">{activeStateLabel}</code>
                  </h2>
                </div>
                <span className="rounded-md border border-rose-400/30 bg-rose-500/15 px-2 py-0.5 font-mono text-[11px] font-semibold text-rose-200">
                  {runningInfo.moduleLabel}
                </span>
              </div>

              <pre className="overflow-x-auto whitespace-pre-wrap rounded-xl border border-rose-400/25 bg-[#070d1c] p-3.5 font-mono text-xs leading-relaxed text-rose-200">
                {displayError}
              </pre>

              <div className="flex flex-wrap items-center justify-between gap-2">
                <span className="font-mono text-xs text-slate-400">
                  {formatDurationMs(snapshot.updated_at_ms - snapshot.created_at_ms)} total
                </span>
                <div className="flex flex-wrap items-center gap-2">
                  <button
                    type="button"
                    onClick={() => onOpenInspect("activity")}
                    className="starness-btn min-h-[40px] cursor-pointer rounded-xl border border-rose-400/35 bg-rose-500/10 px-4 text-xs font-medium text-rose-100 hover:bg-rose-500/20"
                  >
                    Inspect error
                  </button>
                  <button
                    type="button"
                    onClick={onBackToWorkflow}
                    className="starness-btn min-h-[40px] cursor-pointer rounded-xl bg-[#38bdf8] px-4 text-xs font-semibold text-[#030712] hover:bg-sky-300"
                  >
                    Start another run
                  </button>
                </div>
              </div>
            </section>
          )}

          {/* CANCELLED */}
          {snapshot.status === "cancelled" && (
            <section className="flex flex-wrap items-center justify-between gap-3 rounded-2xl border border-slate-400/25 bg-[#0d1424] px-5 py-4">
              <div className="flex items-center gap-2.5">
                <span className="h-2 w-2 rounded-full bg-slate-400" />
                <span className="text-sm font-semibold text-slate-100">Run cancelled</span>
                <span className="font-mono text-xs text-slate-400">
                  stopped in {activeStateLabel}
                </span>
              </div>
              <div className="flex items-center gap-2">
                <button
                  type="button"
                  onClick={() => onOpenInspect("activity")}
                  className="starness-btn cursor-pointer rounded-lg border border-sky-300/20 px-3 py-1.5 text-xs font-medium text-slate-300 hover:text-white"
                >
                  Inspect
                </button>
                <button
                  type="button"
                  onClick={onBackToWorkflow}
                  className="starness-btn cursor-pointer rounded-lg bg-[#38bdf8] px-3 py-1.5 text-xs font-semibold text-[#030712] hover:bg-sky-300"
                >
                  Start another run
                </button>
              </div>
            </section>
          )}

          {/* ACTIVE / LIVE STREAMING (reuses Activity card grammar right on main view) */}
          {snapshot.status === "active" && !snapshot.ui && (
            <section className="flex flex-col gap-3 rounded-2xl border border-sky-400/30 bg-[#0d1424] p-5 sm:p-6">
              <div className="flex items-center justify-between gap-2">
                <div className="flex items-center gap-2">
                  <SpinnerIcon className="h-4 w-4 text-[#38bdf8]" />
                  <span className="rounded-md border border-sky-400/30 bg-sky-400/15 px-2 py-0.5 font-mono text-[11px] font-semibold text-sky-200">
                    {runningInfo.moduleLabel}
                  </span>
                  <span className="font-mono text-sm font-semibold text-slate-50">
                    {runningInfo.state}
                  </span>
                </div>
                <span className="font-mono text-xs text-slate-400">
                  {runningInfo.seq ? `#${runningInfo.seq} · ` : ""}
                  {formatDurationMs(elapsedMs) || "0.0s"}
                </span>
              </div>

              <div className="flex flex-col gap-1.5 rounded-xl border border-sky-300/15 bg-[#070d1c] px-3.5 py-3">
                {runningInfo.progressTag && (
                  <div className="font-mono text-[11px] text-sky-300">
                    {runningInfo.progressTag}
                  </div>
                )}
                <div className="text-xs leading-relaxed text-slate-200">
                  {runningInfo.progressLine ??
                    `Executing ${runningInfo.state}… streaming updates live.`}
                </div>
              </div>

              <div className="flex items-center justify-between pt-1">
                <span className="font-mono text-[11px] text-slate-400">
                  Streaming via SSE · live
                </span>
                <button
                  type="button"
                  disabled={cancelling}
                  onClick={async () => {
                    setCancelling(true);
                    try {
                      await onCancelRun();
                    } finally {
                      setCancelling(false);
                    }
                  }}
                  className="starness-btn inline-flex min-h-[38px] cursor-pointer items-center gap-1.5 rounded-xl border border-rose-400/30 px-3.5 text-xs font-medium text-rose-200 hover:bg-rose-500/15 disabled:opacity-60"
                >
                  {cancelling && <SpinnerIcon className="h-3.5 w-3.5 text-rose-200" />}
                  <span>{cancelling ? "Cancelling…" : "Cancel run"}</span>
                </button>
              </div>
            </section>
          )}

          {/* LAYER 2 (.ui.json) OVERRIDE VIEW */}
          {snapshot.ui && (snapshot.status === "waiting" || snapshot.status === "active") && (
            <section className="rounded-2xl border border-sky-300/15 bg-[#0d1424] p-4 sm:p-6">
              <UploadFileContext.Provider value={onUploadFile}>
                <LiveTracesContext.Provider
                  value={{ traces, isActive: snapshot.status === "active" }}
                >
                  <JSONUIProvider
                    key={snapshot.id}
                    registry={starnessRegistry}
                    store={stateStore}
                    handlers={{
                      send_event: async (params: Record<string, unknown>) => {
                        const evName = String(params.event ?? "");
                        const explicitPayload =
                          params.payload && typeof params.payload === "object"
                            ? (params.payload as Record<string, unknown>)
                            : {};
                        const fields = Array.isArray(params.fields)
                          ? params.fields.map(String)
                          : undefined;
                        const omitDrafts = Array.isArray(params.omit_drafts)
                          ? params.omit_drafts.map(String)
                          : undefined;
                        const draftPayload = stateStore.getDraftPayload(fields, omitDrafts);
                        const mergedPayload = deepMergePayload(draftPayload, explicitPayload);
                        await onSendEvent(evName, mergedPayload, fields);
                      },
                    }}
                  >
                    <Renderer spec={snapshot.ui} registry={starnessRegistry} />
                  </JSONUIProvider>
                </LiveTracesContext.Provider>
              </UploadFileContext.Provider>
            </section>
          )}

          {/* LAYER 1 (ZERO-CONFIG DEFAULT) WAITING VIEW */}
          {!snapshot.ui && snapshot.status === "waiting" && (
            <>
              {/* Context Summary Card */}
              {contextEntries.length > 0 && (() => {
                const scalarEntries = contextEntries.filter(([, val]) => isCompactScalar(val));
                const richEntries = contextEntries.filter(([, val]) => !isCompactScalar(val));
                return (
                  <section className="flex flex-col gap-4 rounded-2xl border border-sky-300/15 bg-[#0d1424] p-5">
                    {scalarEntries.length > 0 && (
                      <div className="flex flex-wrap items-center gap-x-5 gap-y-2 border-b border-sky-300/10 pb-3 last:border-b-0 last:pb-0">
                        {scalarEntries.map(([key, val]) => (
                          <div key={key} className="flex items-baseline gap-2">
                            <span className="text-xs font-medium text-slate-400">
                              {humanizeField(key)}
                            </span>
                            <span className="font-mono text-xs font-semibold text-slate-100">
                              {String(val)}
                            </span>
                          </div>
                        ))}
                      </div>
                    )}
                    {richEntries.map(([key, val]) => {
                      const propSchema = machine?.context_schema?.properties?.[key];
                      const isConvo = isConversationArray(val);
                      return (
                        <div
                          key={key}
                          className="flex flex-col gap-2 border-b border-sky-300/10 pb-4 last:border-b-0 last:pb-0"
                        >
                          <div className="flex items-center justify-between gap-2">
                            <span className="text-xs font-semibold text-slate-300">
                              {humanizeField(key)}
                            </span>
                            <span className="font-mono text-[11px] text-sky-300/80">
                              {isConvo
                                ? `${val.length} ${val.length === 1 ? "message" : "messages"}`
                                : `${key}: ${formatSchemaType(propSchema)}`}
                            </span>
                          </div>
                          <Layer1ContextValue
                            val={val}
                            traces={traces}
                            isActive={snapshot.status === "active"}
                          />
                        </div>
                      );
                    })}
                  </section>
                );
              })()}

              {/* Primary Event Inline Form + Secondary Action Buttons */}
              {primaryEvent && (
                <section className="rounded-2xl border border-sky-300/15 bg-[#0d1424] p-5 sm:p-6">
                  <TypedSchemaForm
                    schema={primaryEvent.payload_schema}
                    defaults={snapshot.context}
                    submitLabel={humanizeEvent(primaryEvent.name)}
                    submittingLabel="Sending…"
                    submitting={submittingEvent === primaryEvent.name}
                    onSubmit={(vals) => onSendEvent(primaryEvent.name, vals)}
                    secondaryActions={secondaryEvents.map((ev) => {
                      const hasFields = Boolean(
                        ev.payload_schema?.properties &&
                          Object.keys(ev.payload_schema.properties).length > 0,
                      );
                      const danger = isDangerEvent(ev.name);
                      const isSendingThis = submittingEvent === ev.name;
                      return (
                        <button
                          key={ev.name}
                          type="button"
                          disabled={Boolean(submittingEvent)}
                          onClick={() => {
                            if (hasFields) {
                              setSecondaryDialogEvent(ev);
                            } else {
                              void onSendEvent(ev.name, {});
                            }
                          }}
                          className={`starness-btn inline-flex min-h-[40px] cursor-pointer items-center justify-center gap-1.5 rounded-xl border px-3.5 text-xs font-medium transition-colors disabled:opacity-50 ${
                            danger
                              ? "border-rose-400/30 bg-[#070d1c] text-rose-200 hover:bg-rose-500/15"
                              : "border-sky-300/20 bg-[#132038] text-slate-200 hover:border-sky-300/40"
                          }`}
                        >
                          {isSendingThis && <SpinnerIcon className="h-3.5 w-3.5" />}
                          <span>
                            {humanizeEvent(ev.name)}
                            {hasFields ? "…" : ""}
                          </span>
                        </button>
                      );
                    })}
                  />
                </section>
              )}
            </>
          )}
        </main>

        <StarnessFooter />
      </div>

      {/* Secondary Action Modal Dialog (only when a secondary event requires payload inputs) */}
      <dialog
        ref={dialogRef}
        className="starness-modal"
        onClose={() => setSecondaryDialogEvent(null)}
        onClick={(e) => {
          if (e.target === dialogRef.current) setSecondaryDialogEvent(null);
        }}
      >
        {secondaryDialogEvent && (
          <div className="flex flex-col gap-4 p-5 sm:p-6">
            <div className="flex items-start justify-between gap-3">
              <div>
                <h2 className="text-lg font-bold text-slate-50">
                  {humanizeEvent(secondaryDialogEvent.name)}
                </h2>
                <p className="mt-0.5 font-mono text-xs text-slate-400">
                  {secondaryDialogEvent.name}
                  {secondaryDialogEvent.description ? ` · ${secondaryDialogEvent.description}` : ""}
                </p>
              </div>
              <button
                type="button"
                onClick={() => setSecondaryDialogEvent(null)}
                aria-label="Close dialog"
                className="flex h-8 w-8 cursor-pointer items-center justify-center rounded-lg border border-sky-300/20 bg-[#0d1424] text-slate-300 hover:text-white"
              >
                ✕
              </button>
            </div>
            <TypedSchemaForm
              schema={secondaryDialogEvent.payload_schema}
              submitLabel={humanizeEvent(secondaryDialogEvent.name)}
              submittingLabel="Sending…"
              submitting={submittingEvent === secondaryDialogEvent.name}
              onSubmit={async (vals) => {
                await onSendEvent(secondaryDialogEvent.name, vals);
                setSecondaryDialogEvent(null);
              }}
              secondaryActions={
                <button
                  type="button"
                  onClick={() => setSecondaryDialogEvent(null)}
                  className="starness-btn min-h-[40px] cursor-pointer rounded-xl border border-sky-300/20 px-4 text-xs font-medium text-slate-300 hover:text-white"
                >
                  Cancel
                </button>
              }
            />
          </div>
        )}
      </dialog>
    </div>
  );
}
