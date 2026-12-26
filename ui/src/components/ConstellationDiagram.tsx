import { useId } from "react";
import type { DiagramNodeKind, SimplifiedGraph, SimplifiedNode } from "../api";

interface ConstellationDiagramProps {
  graph: SimplifiedGraph;
  variant: "mini" | "summary";
  activeStates?: string[];
  zoom?: number;
}

const KIND_META: Record<
  DiagramNodeKind,
  {
    color: string;
    planetHi: string;
    planetMid: string;
    planetDark: string;
    iconColor: string;
  }
> = {
  acp: {
    color: "#38bdf8",
    planetHi: "#7dd3fc",
    planetMid: "#0c4a6e",
    planetDark: "#051829",
    iconColor: "#e0f2fe",
  },
  llm: {
    color: "#818cf8",
    planetHi: "#c7d2fe",
    planetMid: "#312e81",
    planetDark: "#111033",
    iconColor: "#eef2ff",
  },
  decide: {
    color: "#facc15",
    planetHi: "#fef08a",
    planetMid: "#ca8a04",
    planetDark: "#3b2804",
    iconColor: "#fefce8",
  },
  exec: {
    color: "#2dd4bf",
    planetHi: "#99f6e4",
    planetMid: "#134e4a",
    planetDark: "#051e1d",
    iconColor: "#ccfbf1",
  },
  http: {
    color: "#60a5fa",
    planetHi: "#bfdbfe",
    planetMid: "#1e3a8a",
    planetDark: "#091538",
    iconColor: "#dbeafe",
  },
  mcp: {
    color: "#c084fc",
    planetHi: "#e9d5ff",
    planetMid: "#581c87",
    planetDark: "#1c0830",
    iconColor: "#f3e8ff",
  },
  human: {
    color: "#e879f9",
    planetHi: "#f5d0fe",
    planetMid: "#701a75",
    planetDark: "#240938",
    iconColor: "#fdf4ff",
  },
  outcome: {
    color: "#34d399",
    planetHi: "#a7f3d0",
    planetMid: "#065f46",
    planetDark: "#032119",
    iconColor: "#d1fae5",
  },
  stopped: {
    color: "#94a3b8",
    planetHi: "#cbd5e1",
    planetMid: "#334155",
    planetDark: "#0f172a",
    iconColor: "#e2e8f0",
  },
  step: {
    color: "#94a3b8",
    planetHi: "#cbd5e1",
    planetMid: "#334155",
    planetDark: "#0f172a",
    iconColor: "#f1f5f9",
  },
};

function isNodeActive(nodeId: string, activeStates: string[]): boolean {
  return activeStates.some(
    (s) => s === nodeId || s.endsWith(`.${nodeId}`) || nodeId.endsWith(`.${s}`),
  );
}

function NodeIcon({ kind, color }: { kind: DiagramNodeKind; color: string }) {
  switch (kind) {
    case "human":
      return (
        <g stroke={color} strokeWidth={1.6} fill="none" strokeLinecap="round" strokeLinejoin="round">
          <circle cx={0} cy={-3.5} r={3.2} />
          <path d="M -6 6.5 C -6 3, -3.2 1.2, 0 1.2 C 3.2 1.2, 6 3, 6 6.5" />
        </g>
      );
    case "acp":
      return (
        <g stroke={color} strokeWidth={1.7} fill="none" strokeLinecap="round" strokeLinejoin="round">
          <path d="M -3.5 -4 L -7.5 0 L -3.5 4" />
          <path d="M 3.5 -4 L 7.5 0 L 3.5 4" />
          <path d="M 1.2 -5.5 L -1.2 5.5" />
        </g>
      );
    case "llm":
      return (
        <g fill={color}>
          <path d="M 0 -7.5 L 1.9 -1.9 L 7.5 0 L 1.9 1.9 L 0 7.5 L -1.9 1.9 L -7.5 0 L -1.9 -1.9 Z" />
        </g>
      );
    case "decide":
      return (
        <g stroke={color} strokeWidth={1.7} fill="none" strokeLinecap="round" strokeLinejoin="round">
          <path d="M 0 6.5 L 0 0.5" />
          <path d="M 0 0.5 L -5.5 -5" />
          <path d="M 0 0.5 L 5.5 -5" />
          <path d="M -5.5 -1.5 L -5.5 -5 L -2 -5" />
          <path d="M 5.5 -1.5 L 5.5 -5 L 2 -5" />
        </g>
      );
    case "exec":
      return (
        <g stroke={color} strokeWidth={1.7} fill="none" strokeLinecap="round" strokeLinejoin="round">
          <path d="M -6 -3.5 L -1.5 0.5 L -6 4.5" />
          <path d="M 0.5 4.5 L 6.5 4.5" />
        </g>
      );
    case "http":
      return (
        <g stroke={color} strokeWidth={1.5} fill="none">
          <circle cx={0} cy={0} r={6.5} />
          <ellipse cx={0} cy={0} rx={3} ry={6.5} />
          <line x1={-6.5} y1={0} x2={6.5} y2={0} />
        </g>
      );
    case "mcp":
      return (
        <g stroke={color} strokeWidth={1.6} fill="none" strokeLinecap="round" strokeLinejoin="round">
          <circle cx={-4.5} cy={0} r={2.2} />
          <circle cx={4.5} cy={-3.5} r={2.2} />
          <circle cx={4.5} cy={3.5} r={2.2} />
          <line x1={-2.3} y1={-0.7} x2={2.4} y2={-2.6} />
          <line x1={-2.3} y1={0.7} x2={2.4} y2={2.6} />
        </g>
      );
    case "outcome":
      return (
        <path
          d="M -5.5 0.5 L -1.5 4.5 L 6 -4"
          stroke={color}
          strokeWidth={2}
          fill="none"
          strokeLinecap="round"
          strokeLinejoin="round"
        />
      );
    case "stopped":
      return (
        <g stroke={color} strokeWidth={1.8} strokeLinecap="round">
          <line x1={-4.5} y1={-4.5} x2={4.5} y2={4.5} />
          <line x1={4.5} y1={-4.5} x2={-4.5} y2={4.5} />
        </g>
      );
    default:
      return <circle r={3.5} fill={color} />;
  }
}

export function ConstellationDiagram({
  graph,
  variant,
  activeStates = [],
  zoom = 1,
}: ConstellationDiagramProps) {
  const uid = useId().replace(/:/g, "");
  const isMini = variant === "mini";

  if (graph.nodes.length === 0) {
    return (
      <div className="flex h-full items-center justify-center p-6 text-xs text-slate-400">
        No diagram nodes available.
      </div>
    );
  }

  // Horizontal left-to-right layout matching the Starness marketing site (SimplifiedDiagram.astro)
  const maxRank = Math.max(0, ...graph.nodes.map((n) => n.rank));
  const minLane = Math.min(0, ...graph.nodes.map((n) => n.lane));
  const maxLane = Math.max(0, ...graph.nodes.map((n) => n.lane));

  const colGap = isMini ? (maxRank >= 6 ? 48 : 58) : 184;
  const rowGap = isMini ? 36 : 108;
  const nodeR = isMini ? 11 : 22;
  const halfW = nodeR + 4;
  const halfH = nodeR + 4;
  const textBelow = isMini ? 16 : 38;

  const padLeft = isMini ? 28 : 92;
  const padRight = isMini ? 28 : 92;
  const laneSpan = maxLane - minLane;
  const centerY = 120 + (laneSpan * rowGap) / 2;

  const nodeById = new Map<string, SimplifiedNode>();
  const nodePos = new Map<string, { x: number; y: number }>();
  for (const n of graph.nodes) {
    nodeById.set(n.id, n);
    nodePos.set(n.id, {
      x: padLeft + n.rank * colGap,
      y: centerY + (n.lane - (minLane + maxLane) / 2) * rowGap,
    });
  }

  const width = Math.max(320, padLeft + maxRank * colGap + padRight);
  const allPts = Array.from(nodePos.values());
  const topMostNodeY = Math.min(...allPts.map((p) => p.y - halfH));
  const bottomMostNodeY = Math.max(...allPts.map((p) => p.y + halfH + textBelow));

  // Parallel group enclosures
  const groupBoxes = graph.parallel_groups
    .map((g) => {
      const pts = g.member_ids.map((id) => nodePos.get(id)).filter((p): p is { x: number; y: number } => Boolean(p));
      if (pts.length === 0) return null;
      const xs = pts.map((p) => p.x);
      const ys = pts.map((p) => p.y);
      const headerText = `PARALLEL · ${g.label.toUpperCase()}`;
      const minHeaderW = isMini ? 0 : headerText.length * 6.4 + 24;
      const padBoxX = isMini ? 16 : Math.max(62, minHeaderW / 2);
      const padBoxTop = isMini ? 14 : 46;
      const padBoxBottom = isMini ? 14 : 60;
      return {
        ...g,
        headerText,
        x: Math.min(...xs) - padBoxX,
        y: Math.min(...ys) - padBoxTop,
        w: Math.max(...xs) - Math.min(...xs) + padBoxX * 2,
        h: Math.max(...ys) - Math.min(...ys) + padBoxTop + padBoxBottom,
      };
    })
    .filter((x): x is NonNullable<typeof x> => x !== null);

  // Detect forward edges that skip ranks and would pass through intermediate nodes
  const needsTopBypass = (fromId: string, toId: string): boolean => {
    const n1 = nodeById.get(fromId);
    const n2 = nodeById.get(toId);
    const p1 = nodePos.get(fromId);
    const p2 = nodePos.get(toId);
    if (!n1 || !n2 || !p1 || !p2) return false;
    if (n2.rank - n1.rank < 2) return false;
    for (const mid of graph.nodes) {
      if (mid.rank <= n1.rank || mid.rank >= n2.rank) continue;
      const pm = nodePos.get(mid.id);
      if (!pm) continue;
      const t = (pm.x - p1.x) / Math.max(1, p2.x - p1.x);
      const chordY = p1.y + t * (p2.y - p1.y);
      if (Math.abs(pm.y - chordY) < (isMini ? 18 : 54)) {
        return true;
      }
    }
    return false;
  };

  const bypassEdges = graph.edges
    .filter((e) => !e.is_loop_back && needsTopBypass(e.from, e.to))
    .sort(
      (a, b) =>
        Math.abs((nodeById.get(a.to)?.rank ?? 0) - (nodeById.get(a.from)?.rank ?? 0)) -
        Math.abs((nodeById.get(b.to)?.rank ?? 0) - (nodeById.get(b.from)?.rank ?? 0)),
    );

  const loopEdges = graph.edges
    .filter((e) => e.is_loop_back)
    .sort(
      (a, b) =>
        Math.abs((nodeById.get(a.from)?.rank ?? 0) - (nodeById.get(a.to)?.rank ?? 0)) -
        Math.abs((nodeById.get(b.from)?.rank ?? 0) - (nodeById.get(b.to)?.rank ?? 0)),
    );

  const bypassIdxMap = new Map(bypassEdges.map((e, i) => [`${e.from}-->${e.to}`, i]));
  const loopIdxMap = new Map(loopEdges.map((e, i) => [`${e.from}-->${e.to}`, i]));

  const topLimit = Math.min(topMostNodeY, ...groupBoxes.map((g) => g.y));
  const bottomLimit = Math.max(bottomMostNodeY, ...groupBoxes.map((g) => g.y + g.h));

  let minVisualY = topLimit;
  let maxVisualY = bottomLimit;

  const renderedEdges = graph.edges
    .map((e) => {
      const p1 = nodePos.get(e.from);
      const p2 = nodePos.get(e.to);
      if (!p1 || !p2) return null;
      const key = `${e.from}-->${e.to}`;

      if (e.is_loop_back) {
        const idx = loopIdxMap.get(key) ?? 0;
        const sy = p1.y + halfH + (isMini ? 4 : 34);
        const ty = p2.y + halfH + (isMini ? 4 : 34);
        const peakTargetY = bottomLimit + (isMini ? 14 : 34) + idx * (isMini ? 12 : 34);
        const avgY = (sy + ty) / 2;
        const ctrlY = (peakTargetY - 0.25 * avgY) / 0.75;
        const d = `M ${p1.x} ${sy} C ${p1.x} ${ctrlY}, ${p2.x} ${ctrlY}, ${p2.x} ${ty}`;
        const lx = (p1.x + p2.x) / 2;
        const ly = peakTargetY;
        maxVisualY = Math.max(maxVisualY, peakTargetY + (isMini ? 8 : 18));
        return { ...e, d, lx, ly };
      }

      if (bypassIdxMap.has(key)) {
        const idx = bypassIdxMap.get(key)!;
        const sy = p1.y - halfH - 2;
        const ty = p2.y - halfH - 5;
        const peakTargetY = topLimit - (isMini ? 14 : 32) - idx * (isMini ? 12 : 34);
        const avgY = (sy + ty) / 2;
        const ctrlY = (peakTargetY - 0.25 * avgY) / 0.75;
        const d = `M ${p1.x} ${sy} C ${p1.x} ${ctrlY}, ${p2.x} ${ctrlY}, ${p2.x} ${ty}`;
        const lx = (p1.x + p2.x) / 2;
        const ly = peakTargetY;
        minVisualY = Math.min(minVisualY, peakTargetY - (isMini ? 8 : 18));
        return { ...e, d, lx, ly };
      }

      const sx = p1.x + halfW;
      const sy = p1.y;
      const tx = p2.x - halfW - (isMini ? 1 : 4);
      const ty = p2.y;
      const dx = Math.max(20, (tx - sx) * 0.5);
      const d = `M ${sx} ${sy} C ${sx + dx} ${sy}, ${tx - dx} ${ty}, ${tx} ${ty}`;
      const lx = (sx + tx) / 2;
      const ly = (sy + ty) / 2 - (Math.abs(ty - sy) < 6 ? 14 : 0);
      if (!isMini && e.label) {
        minVisualY = Math.min(minVisualY, ly - 14);
        maxVisualY = Math.max(maxVisualY, ly + 14);
      }
      return { ...e, d, lx, ly };
    })
    .filter((x): x is NonNullable<typeof x> => x !== null);

  // Prevent edge-label pills from overlapping each other or node title/role text
  if (!isMini) {
    const placedBoxes: Array<{ x1: number; y1: number; x2: number; y2: number }> = [];
    for (const n of graph.nodes) {
      const p = nodePos.get(n.id);
      if (!p) continue;
      placedBoxes.push({ x1: p.x - 66, y1: p.y + 18, x2: p.x + 66, y2: p.y + 56 });
    }
    const overlaps = (
      a: { x1: number; y1: number; x2: number; y2: number },
      b: { x1: number; y1: number; x2: number; y2: number },
    ) => a.x1 < b.x2 && a.x2 > b.x1 && a.y1 < b.y2 && a.y2 > b.y1;

    for (const e of renderedEdges) {
      if (!e.label) continue;
      const halfLabelW = Math.max(26, e.label.length * 3.6 + 12);
      const halfLabelH = 11;
      const baseLy = e.ly;
      const offsets = [0, -24, 24, -48, 48, -72, 72];
      for (const dy of offsets) {
        const cand = {
          x1: e.lx - halfLabelW,
          y1: baseLy + dy - halfLabelH,
          x2: e.lx + halfLabelW,
          y2: baseLy + dy + halfLabelH,
        };
        if (!placedBoxes.some((b) => overlaps(cand, b))) {
          e.ly = baseLy + dy;
          placedBoxes.push(cand);
          break;
        }
      }
      minVisualY = Math.min(minVisualY, e.ly - 16);
      maxVisualY = Math.max(maxVisualY, e.ly + 16);
    }
  }

  const vbPadY = isMini ? 12 : 24;
  const vbTop = Math.floor(minVisualY - vbPadY);
  const vbHeight = Math.ceil(maxVisualY - minVisualY + vbPadY * 2);

  return (
    <div className="flex h-full w-full items-center justify-center p-2">
      <svg
        viewBox={`0 ${vbTop} ${width} ${vbHeight}`}
        style={zoom !== 1 ? { width: `${Math.round(zoom * 100)}%` } : undefined}
        className="h-auto max-h-full w-full max-w-full select-none"
        role="img"
        aria-label={`${graph.title} statechart diagram (${variant})`}
      >
        <defs>
          {(Object.keys(KIND_META) as DiagramNodeKind[]).map((kind) => {
            const m = KIND_META[kind];
            return (
              <radialGradient key={kind} id={`planet-${uid}-${kind}`} cx="35%" cy="30%" r="70%">
                <stop offset="0%" stopColor={m.planetHi} stopOpacity={0.92} />
                <stop offset="48%" stopColor={m.planetMid} stopOpacity={0.96} />
                <stop offset="100%" stopColor={m.planetDark} stopOpacity={1} />
              </radialGradient>
            );
          })}
          <filter id={`glow-${uid}`} x="-40%" y="-40%" width="180%" height="180%">
            <feGaussianBlur stdDeviation="4" result="blur" />
            <feMerge>
              <feMergeNode in="blur" />
              <feMergeNode in="SourceGraphic" />
            </feMerge>
          </filter>
          <marker
            id={`arrow-${uid}`}
            viewBox="0 0 10 10"
            refX="8"
            refY="5"
            markerWidth="6"
            markerHeight="6"
            orient="auto-start-reverse"
          >
            <path d="M 0 1.5 L 9 5 L 0 8.5 z" fill="rgba(125, 211, 252, 0.7)" />
          </marker>
          <marker
            id={`arrow-human-${uid}`}
            viewBox="0 0 10 10"
            refX="8"
            refY="5"
            markerWidth="6"
            markerHeight="6"
            orient="auto-start-reverse"
          >
            <path d="M 0 1.5 L 9 5 L 0 8.5 z" fill="rgba(232, 121, 249, 0.85)" />
          </marker>
        </defs>

        {/* Parallel group enclosures */}
        {groupBoxes.map((pg) => (
          <g key={pg.id}>
            <rect
              x={pg.x}
              y={pg.y}
              width={pg.w}
              height={pg.h}
              rx={16}
              fill="rgba(56, 189, 248, 0.04)"
              stroke="rgba(125, 211, 252, 0.24)"
              strokeDasharray="4 4"
            />
            {!isMini && (
              <text
                x={pg.x + pg.w / 2}
                y={pg.y + 18}
                textAnchor="middle"
                fill="#94a3b8"
                fontSize="10"
                letterSpacing="0.08em"
                fontFamily="JetBrains Mono, monospace"
              >
                {pg.headerText}
              </text>
            )}
          </g>
        ))}

        {/* Edges */}
        {renderedEdges.map((edge, idx) => {
          const stroke = edge.is_human
            ? "rgba(232, 121, 249, 0.72)"
            : edge.is_loop_back
              ? "rgba(56, 189, 248, 0.65)"
              : "rgba(125, 211, 252, 0.58)";
          const marker = edge.is_human ? `url(#arrow-human-${uid})` : `url(#arrow-${uid})`;
          const pillW = edge.label ? Math.max(46, edge.label.length * 6.8 + 18) : 0;

          return (
            <g key={`${edge.from}-${edge.to}-${idx}`}>
              <path
                d={edge.d}
                fill="none"
                stroke={stroke}
                strokeWidth={1.6}
                strokeDasharray={edge.is_loop_back ? "5 4" : undefined}
                markerEnd={marker}
              />
              {!isMini && edge.label && (
                <g transform={`translate(${edge.lx}, ${edge.ly})`}>
                  <rect
                    x={-pillW / 2}
                    y={-10}
                    width={pillW}
                    height={20}
                    rx={10}
                    fill="#070d1c"
                    stroke={edge.is_human ? "rgba(232, 121, 249, 0.45)" : "rgba(125, 211, 252, 0.28)"}
                    strokeWidth={1}
                  />
                  <text
                    y={3.5}
                    textAnchor="middle"
                    fill="#e2e8f0"
                    fontSize="10"
                    fontFamily="Plus Jakarta Sans, system-ui, sans-serif"
                  >
                    {edge.label}
                  </text>
                </g>
              )}
            </g>
          );
        })}

        {/* Nodes */}
        {graph.nodes.map((node) => {
          const p = nodePos.get(node.id);
          if (!p) return null;
          const meta = KIND_META[node.kind] ?? KIND_META.step;
          const active = isNodeActive(node.id, activeStates);

          return (
            <g key={node.id} transform={`translate(${p.x}, ${p.y})`}>
              {/* Ambient planet halo */}
              <circle
                r={nodeR + (active ? 10 : 5)}
                fill={active ? "#38bdf8" : meta.color}
                fillOpacity={active ? 0.22 : 0.11}
                filter={`url(#glow-${uid})`}
              />
              {active && (
                <circle
                  r={nodeR + 6}
                  fill="none"
                  stroke="#38bdf8"
                  strokeWidth={1.75}
                  strokeOpacity={0.85}
                />
              )}
              {node.kind === "human" && (
                <ellipse
                  rx={nodeR + 8}
                  ry={nodeR * 0.42}
                  fill="none"
                  stroke="rgba(232, 121, 249, 0.45)"
                  strokeWidth={1.1}
                  transform="rotate(-14)"
                />
              )}
              <circle
                r={nodeR}
                fill={`url(#planet-${uid}-${node.kind})`}
                stroke={active ? "#38bdf8" : meta.color}
                strokeWidth={active ? 2.2 : 1.5}
              />
              {!isMini && <NodeIcon kind={node.kind} color={meta.iconColor} />}
              {isMini && <circle r={3} fill={meta.iconColor} />}
              <text
                y={nodeR + (isMini ? 13 : 17)}
                textAnchor="middle"
                fill={active ? "#f8fafc" : "#e2e8f0"}
                fontSize={isMini ? 10 : 12}
                fontWeight={active ? 700 : 600}
                fontFamily="Plus Jakarta Sans, system-ui, sans-serif"
              >
                {node.label}
              </text>
              {!isMini && (
                <text
                  y={nodeR + 31}
                  textAnchor="middle"
                  fill={meta.color}
                  fillOpacity={0.85}
                  fontSize={10}
                  fontFamily="JetBrains Mono, monospace"
                >
                  {node.role_label}
                </text>
              )}
            </g>
          );
        })}
      </svg>
    </div>
  );
}
