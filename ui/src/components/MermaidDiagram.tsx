import { useEffect, useId, useRef, useState } from "react";
import mermaid from "mermaid";
import { Maximize2, Minimize2, RotateCcw, ZoomIn, ZoomOut } from "lucide-react";
import type { SimplifiedGraph } from "../api";

let initialized = false;

const ROLE_CLASS_MAP: Record<string, string> = {
  acp: "snAcp",
  llm: "snLlm",
  decide: "snDecide",
  exec: "snExec",
  http: "snHttp",
  mcp: "snMcp",
  human: "snHuman",
  outcome: "snOutcome",
  stopped: "snStopped",
};

const ROLE_CLASS_DEFS = [
  "    classDef snAcp fill:#0c4a6e,stroke:#38bdf8,color:#f8fafc,stroke-width:1.6px",
  "    classDef snLlm fill:#312e81,stroke:#818cf8,color:#f8fafc,stroke-width:1.6px",
  "    classDef snDecide fill:#422006,stroke:#facc15,color:#fefce8,stroke-width:1.6px",
  "    classDef snExec fill:#134e4a,stroke:#2dd4bf,color:#f8fafc,stroke-width:1.6px",
  "    classDef snHttp fill:#1e3a8a,stroke:#60a5fa,color:#f8fafc,stroke-width:1.6px",
  "    classDef snMcp fill:#581c87,stroke:#c084fc,color:#f8fafc,stroke-width:1.6px",
  "    classDef snHuman fill:#4a044e,stroke:#e879f9,color:#fdf4ff,stroke-width:1.8px",
  "    classDef snOutcome fill:#064e3b,stroke:#34d399,color:#ecfdf5,stroke-width:1.6px",
  "    classDef snStopped fill:#0f172a,stroke:#64748b,color:#94a3b8,stroke-width:1.2px",
];

const ERROR_TERMINAL_RE = /\b(failed|error|aborted|cancelled|canceled|timed_out|timeout_failed)\b/i;

export function MermaidDiagram({
  source,
  activeStates,
  graph,
  hideControls = false,
}: {
  source: string;
  activeStates?: string[];
  graph?: SimplifiedGraph | null;
  hideControls?: boolean;
}) {
  const id = useId().replace(/:/g, "_");
  const [svg, setSvg] = useState<string>("");
  const [error, setError] = useState<string | null>(null);
  const [scale, setScale] = useState<number>(1);
  const [offset, setOffset] = useState<{ x: number; y: number }>({ x: 0, y: 0 });
  const [dragging, setDragging] = useState(false);
  const [expanded, setExpanded] = useState(false);
  const dragStartRef = useRef<{ x: number; y: number; ox: number; oy: number } | null>(null);

  useEffect(() => {
    if (!source.trim()) {
      setSvg("");
      return;
    }
    if (!initialized) {
      mermaid.initialize({
        startOnLoad: false,
        theme: "base",
        securityLevel: "strict",
        fontFamily: '"Plus Jakarta Sans", -apple-system, BlinkMacSystemFont, sans-serif',
        state: { padding: 12 },
        themeVariables: {
          background: "transparent",
          primaryColor: "#132238",
          primaryTextColor: "#f8fafc",
          primaryBorderColor: "#38bdf8",
          lineColor: "#7dd3fc",
          secondaryColor: "#1e293b",
          tertiaryColor: "#0d1424",
          edgeLabelBackground: "#070d1c",
          clusterBkg: "#0f1b2e",
          clusterBorder: "#38bdf8",
          transitionColor: "#7dd3fc",
          transitionLabelColor: "#f1f5f9",
          stateLabelColor: "#f8fafc",
          specialStateColor: "#fbbf24",
          fontSize: "14px",
        },
      });
      initialized = true;
    }

    let cancelled = false;
    const renderKey = `mermaid_${id}_${Date.now()}`;
    const extraLines: string[] = [];

    // Apply Constellation-consistent role colors matching the marketing site
    const roleAssignments: string[] = [];
    const assignedIds = new Set<string>();
    if (graph?.nodes?.length) {
      for (const node of graph.nodes) {
        const leaf = node.id.split(".").pop()?.trim() ?? "";
        if (!leaf || !/^[A-Za-z0-9_]+$/.test(leaf)) continue;
        const cls = ROLE_CLASS_MAP[node.kind];
        if (cls) {
          roleAssignments.push(`    class ${leaf} ${cls}`);
          assignedIds.add(leaf);
        }
      }
    }
    // Style error/stopped terminal states (which are elided from simplified summary graphs)
    const terminalMatches = source.matchAll(/\b([A-Za-z0-9_]+)\s*-->\s*\[\*\]/g);
    for (const m of terminalMatches) {
      const stateId = m[1];
      if (!stateId || assignedIds.has(stateId)) continue;
      if (ERROR_TERMINAL_RE.test(stateId)) {
        roleAssignments.push(`    class ${stateId} snStopped`);
        assignedIds.add(stateId);
      } else {
        roleAssignments.push(`    class ${stateId} snOutcome`);
        assignedIds.add(stateId);
      }
    }
    if (roleAssignments.length > 0) {
      extraLines.push(...ROLE_CLASS_DEFS, ...roleAssignments);
    }

    if (activeStates && activeStates.length > 0) {
      const leafIds = Array.from(
        new Set(
          activeStates
            .map((st) => st.split(".").pop()?.trim() ?? "")
            .filter((s) => /^[A-Za-z0-9_]+$/.test(s)),
        ),
      );
      if (leafIds.length > 0) {
        extraLines.push(
          "    classDef starnessActive fill:#0c4a6e,stroke:#38bdf8,stroke-width:2.5px,color:#f0f9ff",
          ...leafIds.map((s) => `    class ${s} starnessActive`),
        );
      }
    }

    const decoratedSource =
      extraLines.length > 0 ? `${source}\n\n${extraLines.join("\n")}\n` : source;
    mermaid
      .render(renderKey, decoratedSource)
      .then(({ svg: rendered }) => {
        if (!cancelled) {
          setSvg(rendered);
          setError(null);
        }
      })
      .catch((err: unknown) => {
        if (!cancelled) {
          setError(err instanceof Error ? err.message : String(err));
        }
      });

    return () => {
      cancelled = true;
    };
  }, [source, activeStates, graph, id]);

  useEffect(() => {
    if (!expanded) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === "Escape") setExpanded(false);
    };
    window.addEventListener("keydown", onKey);
    return () => window.removeEventListener("keydown", onKey);
  }, [expanded]);

  const zoomBy = (factor: number) => {
    setScale((s) => Math.min(4, Math.max(0.4, Number((s * factor).toFixed(2)))));
  };

  const resetView = () => {
    setScale(1);
    setOffset({ x: 0, y: 0 });
  };

  const onPointerDown = (e: React.PointerEvent<HTMLDivElement>) => {
    if (e.button !== 0) return;
    e.currentTarget.setPointerCapture(e.pointerId);
    setDragging(true);
    dragStartRef.current = { x: e.clientX, y: e.clientY, ox: offset.x, oy: offset.y };
  };

  const onPointerMove = (e: React.PointerEvent<HTMLDivElement>) => {
    if (!dragging || !dragStartRef.current) return;
    const dx = e.clientX - dragStartRef.current.x;
    const dy = e.clientY - dragStartRef.current.y;
    setOffset({ x: dragStartRef.current.ox + dx, y: dragStartRef.current.oy + dy });
  };

  const onPointerUp = () => {
    setDragging(false);
    dragStartRef.current = null;
  };

  const onWheel = (e: React.WheelEvent<HTMLDivElement>) => {
    e.preventDefault();
    zoomBy(e.deltaY < 0 ? 1.12 : 0.89);
  };

  if (error) {
    return (
      <div className="rounded-lg border border-rose-500/30 bg-rose-950/20 p-3 text-xs text-rose-200">
        Diagram render error: {error}
        <pre className="mt-2 overflow-x-auto text-zinc-400">{source}</pre>
      </div>
    );
  }

  const canvas = (heightClass: string) => (
    <div className="space-y-2.5 flex flex-col">
      <div className="flex flex-wrap items-center justify-between gap-2 text-xs">
        <div className="flex flex-wrap items-center gap-1.5">
          {activeStates && activeStates.length > 0 && (
            <>
              <span className="text-zinc-400">Active:</span>
              {activeStates.map((st) => (
                <span
                  key={st}
                  className="rounded-full border border-sky-500/40 bg-sky-500/15 px-2.5 py-0.5 font-mono text-[11px] text-sky-200"
                >
                  {st}
                </span>
              ))}
            </>
          )}
        </div>
        <div className="inline-flex items-center gap-1 rounded-lg border border-zinc-800 bg-zinc-900 p-0.5 text-[11px] text-zinc-300">
          <button
            type="button"
            onClick={() => zoomBy(0.85)}
            title="Zoom out"
            className="rounded p-1 hover:bg-zinc-800 cursor-pointer"
          >
            <ZoomOut className="h-3.5 w-3.5" />
          </button>
          <span className="px-1.5 font-mono text-[10px] text-zinc-400 select-none">
            {Math.round(scale * 100)}%
          </span>
          <button
            type="button"
            onClick={() => zoomBy(1.18)}
            title="Zoom in"
            className="rounded p-1 hover:bg-zinc-800 cursor-pointer"
          >
            <ZoomIn className="h-3.5 w-3.5" />
          </button>
          <button
            type="button"
            onClick={resetView}
            title="Reset zoom & pan"
            className="rounded p-1 hover:bg-zinc-800 cursor-pointer"
          >
            <RotateCcw className="h-3.5 w-3.5" />
          </button>
          <button
            type="button"
            onClick={() => setExpanded((v) => !v)}
            title={expanded ? "Exit fullscreen (Esc)" : "Expand diagram"}
            className="rounded p-1 hover:bg-zinc-800 cursor-pointer"
          >
            {expanded ? <Minimize2 className="h-3.5 w-3.5" /> : <Maximize2 className="h-3.5 w-3.5" />}
          </button>
        </div>
      </div>

      <div
        onPointerDown={onPointerDown}
        onPointerMove={onPointerMove}
        onPointerUp={onPointerUp}
        onPointerCancel={onPointerUp}
        onWheel={onWheel}
        className={`relative overflow-hidden rounded-xl border border-zinc-800 bg-zinc-900/70 select-none ${heightClass} ${
          dragging ? "cursor-grabbing" : "cursor-grab"
        }`}
      >
        <div
          className="w-full h-full flex items-center justify-center p-4"
          style={{
            transform: `translate(${offset.x}px, ${offset.y}px) scale(${scale})`,
            transformOrigin: "center center",
            transition: dragging ? "none" : "transform 80ms ease-out",
          }}
          dangerouslySetInnerHTML={{ __html: svg }}
        />
        <span className="pointer-events-none absolute bottom-2 right-2.5 text-[10px] text-zinc-500">
          Drag to pan · Scroll to zoom
        </span>
      </div>
    </div>
  );

  if (hideControls) {
    return (
      <div
        className="flex items-center justify-center"
        dangerouslySetInnerHTML={{ __html: svg }}
      />
    );
  }

  if (expanded) {
    return (
      <div className="fixed inset-0 z-50 bg-zinc-950/90 backdrop-blur-sm p-6 flex flex-col">
        {canvas("flex-1 min-h-[75vh]")}
      </div>
    );
  }

  return canvas("min-h-[360px] h-[55vh]");
}
