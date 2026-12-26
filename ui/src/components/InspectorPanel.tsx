import { useEffect, useMemo, useRef, useState } from "react";
import type { InstanceSnapshot, SimplifiedGraph, TraceRecord } from "../api";
import { formatClockTime, formatDurationMs } from "../lib/format";
import { ConstellationDiagram } from "./ConstellationDiagram";
import { DiagramViewport } from "./DiagramViewport";
import { MermaidDiagram } from "./MermaidDiagram";
import { SpinnerIcon } from "./TypedSchemaForm";

export type InspectorTab = "diagram" | "activity";
type DiagramDetail = "summary" | "full";
type ActivityFilter = "all" | "invokes" | "transitions" | "errors";

interface InspectorPanelProps {
  open: boolean;
  initialTab: InspectorTab;
  onClose: () => void;
  snapshot: InstanceSnapshot;
  traces: TraceRecord[];
  mermaidDiagram: string;
  simplifiedGraph: SimplifiedGraph | null;
}

function classifyTrace(rec: TraceRecord): {
  category: "invoke" | "transition" | "error";
  moduleLabel?: string;
  title: string;
  isError: boolean;
  isHumanEvent: boolean;
} {
  const kind = String(rec.kind ?? "");
  const isError =
    kind.includes("error") ||
    rec.ok === false ||
    Boolean(rec.error) ||
    kind === "invoke_error";

  if (kind === "service_started" || kind === "service_finished" || kind === "service_progress") {
    const src = String(rec.src ?? rec.service ?? "");
    const moduleLabel = src.startsWith("@starness/")
      ? src
      : src.includes("acp")
        ? "@starness/acp"
        : src.includes("llm")
          ? "@starness/llm"
          : src.includes("decide")
            ? "@starness/decide"
            : src.includes("http")
              ? "@starness/http"
              : src.includes("exec")
                ? "@starness/exec"
                : src.includes("mcp")
                  ? "@starness/mcp"
                  : src || "@starness/invoke";
    const state = String(rec.state ?? rec.id ?? kind);
    return { category: isError ? "error" : "invoke", moduleLabel, title: state, isError, isHumanEvent: false };
  }

  if (kind === "event_received" || kind === "event") {
    const ev = String(rec.event ?? rec.type ?? "EVENT");
    return {
      category: "transition",
      moduleLabel: "human",
      title: ev,
      isError: false,
      isHumanEvent: true,
    };
  }

  const state =
    typeof rec.to === "string"
      ? `Transition → ${rec.to}`
      : typeof rec.state === "string"
        ? `${kind} · ${rec.state}`
        : kind;
  return { category: isError ? "error" : "transition", title: state, isError, isHumanEvent: false };
}

function computeShallowDiff(
  prev: Record<string, unknown> | undefined,
  curr: Record<string, unknown> | undefined,
): string[] {
  if (!curr) return ["(no context snapshot on this step)"];
  const lines: string[] = [];
  const p = prev ?? {};
  for (const [k, v] of Object.entries(curr)) {
    const serialized = JSON.stringify(v);
    if (!(k in p)) {
      lines.push(`+ ${k}: ${serialized}`);
    } else if (JSON.stringify(p[k]) !== serialized) {
      lines.push(`~ ${k}: ${serialized}`);
    }
  }
  for (const k of Object.keys(p)) {
    if (!(k in curr)) lines.push(`- ${k}`);
  }
  return lines.length > 0 ? lines : ["(no context changes)"];
}

export function InspectorPanel({
  open,
  initialTab,
  onClose,
  snapshot,
  traces,
  mermaidDiagram,
  simplifiedGraph,
}: InspectorPanelProps) {
  const [tab, setTab] = useState<InspectorTab>(initialTab);
  const [diagramDetail, setDiagramDetail] = useState<DiagramDetail>("summary");
  const [zoom, setZoom] = useState(1);
  const [offset, setOffset] = useState<{ x: number; y: number }>({ x: 0, y: 0 });
  const [filter, setFilter] = useState<ActivityFilter>("all");
  const [expandedSeq, setExpandedSeq] = useState<number | null>(null);
  const [contextMode, setContextMode] = useState<"diff" | "full">("diff");
  const [copiedSeq, setCopiedSeq] = useState<number | null>(null);
  const dialogRef = useRef<HTMLDialogElement | null>(null);
  const feedRef = useRef<HTMLDivElement | null>(null);

  useEffect(() => {
    setTab(initialTab);
  }, [initialTab, open]);

  useEffect(() => {
    const dlg = dialogRef.current;
    if (!dlg) return;
    if (open) {
      if (!dlg.open) dlg.showModal();
    } else if (dlg.open) {
      dlg.close();
    }
  }, [open]);

  // Newest-first trace entries (excluding noisy high-frequency progress chunks from main rows)
  const displayTraces = useMemo(() => {
    const significant = traces.filter((t) => t.kind !== "service_progress");
    return [...significant].reverse();
  }, [traces]);

  const counts = useMemo(() => {
    let invokes = 0;
    let transitions = 0;
    let errors = 0;
    for (const t of displayTraces) {
      const c = classifyTrace(t);
      if (c.isError) errors++;
      if (c.category === "invoke") invokes++;
      else if (c.category === "transition") transitions++;
    }
    return { all: displayTraces.length, invokes, transitions, errors };
  }, [displayTraces]);

  const filteredTraces = useMemo(() => {
    if (filter === "all") return displayTraces;
    return displayTraces.filter((t) => {
      const c = classifyTrace(t);
      if (filter === "errors") return c.isError;
      if (filter === "invokes") return c.category === "invoke";
      if (filter === "transitions") return c.category === "transition";
      return true;
    });
  }, [displayTraces, filter]);

  const activeStateSummary = snapshot.active_states.join(", ") || snapshot.status;

  const handleCopyContext = async (seq: number, text: string) => {
    try {
      await navigator.clipboard.writeText(text);
      setCopiedSeq(seq);
      setTimeout(() => setCopiedSeq(null), 1600);
    } catch {
      // Ignore
    }
  };

  return (
    <dialog
      ref={dialogRef}
      className="starness-drawer"
      onClose={onClose}
      onClick={(e) => {
        if (e.target === dialogRef.current) onClose();
      }}
    >
      {/* Mobile sheet grabber */}
      <div className="flex justify-center pt-2.5 sm:hidden">
        <div className="h-1 w-10 rounded-full bg-slate-400/35" />
      </div>

      {/* Drawer Header */}
      <div className="flex items-center justify-between border-b border-sky-300/15 px-5 py-3.5">
        <div className="min-w-0">
          <div className="truncate font-semibold text-slate-50">{snapshot.machine}</div>
          <div className="truncate font-mono text-[11px] text-slate-400">
            {snapshot.id} · {activeStateSummary}
          </div>
        </div>
        <button
          type="button"
          onClick={onClose}
          aria-label="Close inspector"
          className="starness-btn flex h-9 w-9 shrink-0 cursor-pointer items-center justify-center rounded-lg border border-sky-300/20 bg-[#0d1424] text-slate-300 hover:text-white"
        >
          ✕
        </button>
      </div>

      {/* 2 Tabs Only: Diagram | Activity */}
      <div className="flex border-b border-sky-300/15 bg-[#030712]">
        <button
          type="button"
          onClick={() => setTab("diagram")}
          className={`flex-1 cursor-pointer border-b-2 py-3 text-xs font-semibold transition-colors ${
            tab === "diagram"
              ? "border-[#38bdf8] bg-[#0d1424] text-slate-50"
              : "border-transparent text-slate-400 hover:text-slate-200"
          }`}
        >
          Diagram
        </button>
        <button
          type="button"
          onClick={() => setTab("activity")}
          className={`flex-1 cursor-pointer border-b-2 py-3 text-xs font-semibold transition-colors ${
            tab === "activity"
              ? "border-[#38bdf8] bg-[#0d1424] text-slate-50"
              : "border-transparent text-slate-400 hover:text-slate-200"
          }`}
        >
          Activity ({counts.all})
        </button>
      </div>

      {/* DIAGRAM TAB */}
      {tab === "diagram" ? (
        <div className="flex min-h-0 flex-1 flex-col">
          <div className="flex flex-wrap items-center justify-between gap-2 border-b border-sky-300/10 bg-[#050a16] px-4 py-2.5">
            <div className="inline-flex rounded-lg bg-[#0d1424] p-0.5">
              {(["summary", "full"] as const).map((mode) => (
                <button
                  key={mode}
                  type="button"
                  onClick={() => {
                    setDiagramDetail(mode);
                    setZoom(1);
                    setOffset({ x: 0, y: 0 });
                  }}
                  className={`min-h-[32px] cursor-pointer rounded-md px-3 text-xs font-medium capitalize transition-colors ${
                    diagramDetail === mode
                      ? "bg-[#38bdf8] text-[#030712]"
                      : "text-slate-400 hover:text-slate-200"
                  }`}
                >
                  {mode}
                </button>
              ))}
            </div>
            <div className="inline-flex items-center gap-1 rounded-lg border border-sky-300/15 bg-[#0d1424] px-1.5 py-0.5 font-mono text-[11px] text-slate-300">
              <button
                type="button"
                aria-label="Zoom out"
                onClick={() => setZoom((z) => Math.max(0.4, Number((z / 1.18).toFixed(2))))}
                className="flex h-7 w-7 cursor-pointer items-center justify-center rounded hover:bg-slate-800"
              >
                −
              </button>
              <button
                type="button"
                title="Reset zoom and pan"
                onClick={() => {
                  setZoom(1);
                  setOffset({ x: 0, y: 0 });
                }}
                className="cursor-pointer px-1.5 hover:text-white"
              >
                {Math.round(zoom * 100)}%
              </button>
              <button
                type="button"
                aria-label="Zoom in"
                onClick={() => setZoom((z) => Math.min(3, Number((z * 1.18).toFixed(2))))}
                className="flex h-7 w-7 cursor-pointer items-center justify-center rounded hover:bg-slate-800"
              >
                +
              </button>
            </div>
          </div>

          <div className="min-h-0 flex-1 overflow-hidden bg-[#030712]">
            <DiagramViewport
              zoom={zoom}
              offset={offset}
              onZoomChange={setZoom}
              onOffsetChange={setOffset}
            >
              {diagramDetail === "summary" && simplifiedGraph ? (
                <ConstellationDiagram
                  graph={simplifiedGraph}
                  variant="summary"
                  activeStates={snapshot.active_states}
                />
              ) : (
                <MermaidDiagram
                  source={mermaidDiagram}
                  activeStates={snapshot.active_states}
                  graph={simplifiedGraph}
                  hideControls
                />
              )}
            </DiagramViewport>
          </div>
        </div>
      ) : (
        /* ACTIVITY TAB */
        <div className="flex min-h-0 flex-1 flex-col">
          {/* Filter bar with counts */}
          <div className="flex flex-wrap items-center gap-1.5 border-b border-sky-300/10 bg-[#050a16] px-4 py-2.5">
            <svg
              width="13"
              height="13"
              viewBox="0 0 24 24"
              fill="none"
              stroke="#94a3b8"
              strokeWidth="2"
              strokeLinecap="round"
              strokeLinejoin="round"
              aria-hidden="true"
              className="mr-0.5 shrink-0"
            >
              <polygon points="22 3 2 3 10 12.46 10 19 14 21 14 12.46 22 3" />
            </svg>
            {(
              [
                ["all", `All (${counts.all})`],
                ["invokes", `Invokes (${counts.invokes})`],
                ["transitions", `Transitions (${counts.transitions})`],
                ["errors", `Errors (${counts.errors})`],
              ] as const
            ).map(([key, label]) => (
              <button
                key={key}
                type="button"
                onClick={() => setFilter(key)}
                className={`min-h-[32px] cursor-pointer rounded-full border px-3 text-[11px] font-medium transition-colors ${
                  filter === key
                    ? "border-sky-400/50 bg-sky-400/15 text-sky-100"
                    : "border-sky-300/15 bg-[#0d1424] text-slate-400 hover:text-slate-200"
                }`}
              >
                {label}
              </button>
            ))}
          </div>

          {/* Activity List */}
          <div ref={feedRef} className="min-h-0 flex-1 space-y-2 overflow-y-auto p-4">
            {/* In-progress spinning card at top when active */}
            {snapshot.status === "active" && (
              <div className="flex flex-col gap-1.5 rounded-xl border border-sky-400/45 bg-[#0d1424] px-3 py-2.5">
                <div className="flex items-center justify-between gap-2">
                  <div className="flex items-center gap-2">
                    <SpinnerIcon className="h-3.5 w-3.5 text-[#38bdf8]" />
                    <span className="rounded-md border border-sky-400/35 bg-sky-400/15 px-1.5 py-0.5 font-mono text-[10px] font-semibold text-sky-200">
                      live
                    </span>
                    <span className="font-mono text-xs font-semibold text-slate-50">
                      {activeStateSummary}
                    </span>
                  </div>
                  <span className="font-mono text-[10px] text-sky-300">running</span>
                </div>
              </div>
            )}

            {filteredTraces.length === 0 ? (
              <div className="py-10 text-center text-xs text-slate-400">
                No activity entries match this filter.
              </div>
            ) : (
              filteredTraces.map((rec, idx) => {
                const info = classifyTrace(rec);
                const isExpanded = expandedSeq === rec.seq;
                const dur =
                  typeof rec.duration_ms === "number"
                    ? formatDurationMs(rec.duration_ms)
                    : formatClockTime(rec.timestamp_ms);

                const stepCtx =
                  rec.context && typeof rec.context === "object"
                    ? (rec.context as Record<string, unknown>)
                    : snapshot.context;
                const prevRec = filteredTraces[idx + 1];
                const prevCtx =
                  prevRec?.context && typeof prevRec.context === "object"
                    ? (prevRec.context as Record<string, unknown>)
                    : undefined;

                const diffLines = isExpanded ? computeShallowDiff(prevCtx, stepCtx) : [];
                const fullJson = isExpanded ? JSON.stringify(stepCtx, null, 2) : "";

                return (
                  <div
                    key={`${rec.seq}-${idx}`}
                    className={`rounded-xl border transition-colors ${
                      info.isError
                        ? "border-rose-400/35 bg-[#0d1424]"
                        : isExpanded
                          ? "border-sky-400/45 bg-[#0d1424]"
                          : "border-sky-300/15 bg-[#0d1424]"
                    }`}
                  >
                    <button
                      type="button"
                      onClick={() => setExpandedSeq(isExpanded ? null : rec.seq)}
                      className="flex w-full cursor-pointer items-center justify-between gap-2 px-3 py-2.5 text-left"
                    >
                      <div className="flex min-w-0 items-center gap-2">
                        <span className="w-8 shrink-0 font-mono text-[10px] text-slate-400">
                          #{rec.seq}
                        </span>
                        {info.moduleLabel && (
                          <span
                            className={`shrink-0 rounded-md border px-1.5 py-0.5 font-mono text-[10px] font-semibold ${
                              info.isError
                                ? "border-rose-400/35 bg-rose-500/15 text-rose-200"
                                : info.isHumanEvent
                                  ? "border-slate-400/35 bg-slate-400/15 text-slate-200"
                                  : "border-sky-400/30 bg-sky-400/15 text-sky-200"
                            }`}
                          >
                            {info.moduleLabel}
                          </span>
                        )}
                        <span className="truncate font-mono text-xs font-medium text-slate-100">
                          {info.title}
                        </span>
                      </div>
                      <span className="shrink-0 font-mono text-[10px] text-slate-400">
                        {dur} {isExpanded ? "▾" : "▸"}
                      </span>
                    </button>

                    {isExpanded && (
                      <div className="flex flex-col gap-2.5 border-t border-sky-300/10 px-3 pb-3 pt-2.5">
                        {/* Unified Input / Output summary */}
                        {(rec.input !== undefined ||
                          rec.output !== undefined ||
                          rec.payload !== undefined ||
                          rec.error !== undefined) && (
                          <div className="flex flex-col gap-1 rounded-lg border border-sky-300/10 bg-[#070d1c] px-2.5 py-2 font-mono text-[10px]">
                            {rec.input !== undefined && (
                              <div className="flex gap-2">
                                <span className="w-10 shrink-0 text-slate-400">IN</span>
                                <span className="break-all text-slate-300">
                                  {JSON.stringify(rec.input)}
                                </span>
                              </div>
                            )}
                            {rec.payload !== undefined && (
                              <div className="flex gap-2">
                                <span className="w-10 shrink-0 text-slate-400">DATA</span>
                                <span className="break-all text-slate-200">
                                  {JSON.stringify(rec.payload)}
                                </span>
                              </div>
                            )}
                            {rec.output !== undefined && (
                              <div className="flex gap-2">
                                <span className="w-10 shrink-0 text-slate-400">OUT</span>
                                <span className="break-all text-slate-100">
                                  {JSON.stringify(rec.output)}
                                </span>
                              </div>
                            )}
                            {rec.error !== undefined && (
                              <div className="flex gap-2">
                                <span className="w-10 shrink-0 text-rose-300">ERR</span>
                                <span className="break-all text-rose-200">
                                  {String(rec.error)}
                                </span>
                              </div>
                            )}
                          </div>
                        )}

                        {/* Lazy Diff | Full context box */}
                        <div className="flex flex-col gap-2 rounded-lg border border-sky-300/15 bg-[#030712] p-2.5">
                          <div className="flex items-center justify-between gap-2">
                            <div className="inline-flex rounded-md bg-[#0d1424] p-0.5">
                              <button
                                type="button"
                                onClick={() => setContextMode("diff")}
                                className={`cursor-pointer rounded px-2 py-0.5 text-[11px] font-medium ${
                                  contextMode === "diff"
                                    ? "bg-[#38bdf8] text-[#030712]"
                                    : "text-slate-400 hover:text-slate-200"
                                }`}
                              >
                                Diff
                              </button>
                              <button
                                type="button"
                                onClick={() => setContextMode("full")}
                                className={`cursor-pointer rounded px-2 py-0.5 text-[11px] font-medium ${
                                  contextMode === "full"
                                    ? "bg-[#38bdf8] text-[#030712]"
                                    : "text-slate-400 hover:text-slate-200"
                                }`}
                              >
                                Full context
                              </button>
                            </div>
                            <button
                              type="button"
                              onClick={() =>
                                handleCopyContext(
                                  rec.seq,
                                  contextMode === "diff" ? diffLines.join("\n") : fullJson,
                                )
                              }
                              className="inline-flex cursor-pointer items-center gap-1 rounded-md border border-sky-300/20 bg-[#0d1424] px-2 py-1 text-[11px] text-sky-200 hover:border-sky-300/40"
                            >
                              <span>{copiedSeq === rec.seq ? "Copied" : "Copy"}</span>
                            </button>
                          </div>
                          <pre className="max-h-56 overflow-auto whitespace-pre-wrap font-mono text-[11px] leading-relaxed text-emerald-200">
                            {contextMode === "diff" ? diffLines.join("\n") : fullJson}
                          </pre>
                        </div>
                      </div>
                    )}
                  </div>
                );
              })
            )}
          </div>

          {/* Footer with Jump to latest ↑ */}
          <div className="flex items-center justify-between border-t border-sky-300/15 bg-[#050a16] px-4 py-2.5">
            <span className="font-mono text-[11px] text-slate-400">
              Diff runs lazily on expand
            </span>
            <button
              type="button"
              onClick={() => feedRef.current?.scrollTo({ top: 0, behavior: "smooth" })}
              className="cursor-pointer text-xs font-medium text-[#38bdf8] hover:text-sky-300"
            >
              Jump to latest ↑
            </button>
          </div>
        </div>
      )}
    </dialog>
  );
}
