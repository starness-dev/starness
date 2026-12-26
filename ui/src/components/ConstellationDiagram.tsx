import type { DiagramNodeKind, SimplifiedGraph, SimplifiedNode } from "../api";

interface ConstellationDiagramProps {
  graph: SimplifiedGraph;
  variant: "mini" | "summary";
  activeStates?: string[];
  zoom?: number;
}

const KIND_COLORS: Record<
  DiagramNodeKind,
  { stroke: string; fill: string; text: string; glow: string }
> = {
  acp: { stroke: "#38bdf8", fill: "#0c2d48", text: "#bae6fd", glow: "rgba(56,189,248,0.4)" },
  llm: { stroke: "#818cf8", fill: "#1e1b4b", text: "#c7d2fe", glow: "rgba(129,140,248,0.4)" },
  decide: { stroke: "#facc15", fill: "#3b2804", text: "#fef08a", glow: "rgba(250,204,21,0.35)" },
  exec: { stroke: "#2dd4bf", fill: "#0d3331", text: "#99f6e4", glow: "rgba(45,212,191,0.35)" },
  http: { stroke: "#60a5fa", fill: "#12264f", text: "#bfdbfe", glow: "rgba(96,165,250,0.35)" },
  mcp: { stroke: "#c084fc", fill: "#2e1065", text: "#e9d5ff", glow: "rgba(192,132,252,0.35)" },
  human: { stroke: "#e2e8f0", fill: "#162033", text: "#f8fafc", glow: "rgba(226,232,240,0.35)" },
  outcome: { stroke: "#34d399", fill: "#063326", text: "#a7f3d0", glow: "rgba(52,211,153,0.35)" },
  stopped: { stroke: "#fb7185", fill: "#3b0c18", text: "#fecdd3", glow: "rgba(251,113,133,0.35)" },
  step: { stroke: "#94a3b8", fill: "#111b2e", text: "#cbd5e1", glow: "rgba(148,163,184,0.3)" },
};

function isNodeActive(nodeId: string, activeStates: string[]): boolean {
  return activeStates.some(
    (s) => s === nodeId || s.endsWith(`.${nodeId}`) || nodeId.endsWith(`.${s}`),
  );
}

export function ConstellationDiagram({
  graph,
  variant,
  activeStates = [],
  zoom = 1,
}: ConstellationDiagramProps) {
  const isMini = variant === "mini";
  const rankGap = isMini ? 92 : 144;
  const laneGap = isMini ? 116 : 176;
  const nodeR = isMini ? 14 : 20;
  const labelClearance = isMini ? 20 : 38;
  const padX = isMini ? 70 : 110;
  const padY = isMini ? 44 : 56;

  if (graph.nodes.length === 0) {
    return (
      <div className="flex h-full items-center justify-center p-6 text-xs text-slate-400">
        No diagram nodes available.
      </div>
    );
  }

  const minLane = Math.min(...graph.nodes.map((n) => n.lane));
  const maxLane = Math.max(...graph.nodes.map((n) => n.lane));
  const maxRank = Math.max(...graph.nodes.map((n) => n.rank));

  const spanLanes = Math.max(maxLane - minLane, 1);
  const width = Math.max(320, spanLanes * laneGap + padX * 2);
  const height = Math.max(240, maxRank * rankGap + padY * 2 + (isMini ? 24 : 44));
  const centerX = width / 2;
  const midLane = (minLane + maxLane) / 2;

  const posMap = new Map<string, { x: number; y: number; node: SimplifiedNode }>();
  for (const node of graph.nodes) {
    const x = centerX + (node.lane - midLane) * laneGap;
    const y = padY + node.rank * rankGap;
    posMap.set(node.id, { x, y, node });
  }

  return (
    <div className="flex h-full w-full items-center justify-center overflow-auto p-3">
      <svg
        width={Math.round(width * zoom)}
        height={Math.round(height * zoom)}
        viewBox={`0 0 ${width} ${height}`}
        className="max-w-none select-none"
        role="img"
        aria-label={`${graph.title} statechart diagram (${variant})`}
      >
        <defs>
          <marker
            id={`arrow-${variant}`}
            viewBox="0 0 10 10"
            refX="8"
            refY="5"
            markerWidth="6"
            markerHeight="6"
            orient="auto-start-reverse"
          >
            <path d="M 0 1.5 L 9 5 L 0 8.5 z" fill="rgba(148, 163, 184, 0.55)" />
          </marker>
          <marker
            id={`arrow-loop-${variant}`}
            viewBox="0 0 10 10"
            refX="8"
            refY="5"
            markerWidth="6"
            markerHeight="6"
            orient="auto-start-reverse"
          >
            <path d="M 0 1.5 L 9 5 L 0 8.5 z" fill="rgba(56, 189, 248, 0.7)" />
          </marker>
        </defs>

        {/* Parallel group enclosures */}
        {graph.parallel_groups.map((pg) => {
          const x1 = centerX + (pg.min_lane - midLane) * laneGap - (isMini ? 36 : 56);
          const x2 = centerX + (pg.max_lane - midLane) * laneGap + (isMini ? 36 : 56);
          const y = padY + pg.rank * rankGap - (isMini ? 28 : 38);
          const h = isMini ? 68 : 94;
          return (
            <g key={pg.id}>
              <rect
                x={x1}
                y={y}
                width={Math.max(x2 - x1, 90)}
                height={h}
                rx={12}
                fill="rgba(56, 189, 248, 0.04)"
                stroke="rgba(125, 211, 252, 0.22)"
                strokeDasharray="4 4"
              />
              {!isMini && (
                <text
                  x={x1 + 10}
                  y={y + 14}
                  fill="#94a3b8"
                  fontSize="10"
                  fontFamily="JetBrains Mono, monospace"
                >
                  {pg.label} (parallel)
                </text>
              )}
            </g>
          );
        })}

        {/* Edges */}
        {graph.edges.map((edge, idx) => {
          const a = posMap.get(edge.from);
          const b = posMap.get(edge.to);
          if (!a || !b) return null;

          if (edge.is_loop_back) {
            const curveOffset = Math.max(a.x, b.x) + (isMini ? 56 : 92);
            const path = `M ${a.x + nodeR} ${a.y} C ${curveOffset} ${a.y}, ${curveOffset} ${b.y}, ${b.x + nodeR + 4} ${b.y}`;
            return (
              <g key={`${edge.from}-${edge.to}-${idx}`}>
                <path
                  d={path}
                  fill="none"
                  stroke="rgba(56, 189, 248, 0.55)"
                  strokeWidth={1.5}
                  strokeDasharray="4 3"
                  markerEnd={`url(#arrow-loop-${variant})`}
                />
                {!isMini && edge.label && (
                  <text
                    x={curveOffset + 4}
                    y={(a.y + b.y) / 2}
                    fill="#94a3b8"
                    fontSize="10"
                    fontFamily="JetBrains Mono, monospace"
                    textAnchor="start"
                  >
                    {edge.label}
                  </text>
                )}
              </g>
            );
          }

          const startY = a.y + nodeR + labelClearance;
          const endY = b.y - nodeR - 6;
          const dy = Math.max(24, endY - startY);
          const midY = (startY + endY) / 2;
          const d =
            Math.abs(a.x - b.x) < 2
              ? `M ${a.x} ${startY} L ${b.x} ${endY}`
              : `M ${a.x} ${startY} C ${a.x} ${startY + dy * 0.45}, ${b.x} ${endY - dy * 0.45}, ${b.x} ${endY}`;

          return (
            <g key={`${edge.from}-${edge.to}-${idx}`}>
              <path
                d={d}
                fill="none"
                stroke={edge.is_human ? "rgba(186, 230, 253, 0.55)" : "rgba(148, 163, 184, 0.4)"}
                strokeWidth={1.5}
                markerEnd={`url(#arrow-${variant})`}
              />
              {!isMini && edge.label && (
                <text
                  x={(a.x + b.x) / 2 + (b.x < a.x ? -10 : 10)}
                  y={midY}
                  fill="#94a3b8"
                  fontSize="10"
                  fontFamily="JetBrains Mono, monospace"
                  textAnchor={b.x < a.x ? "end" : "start"}
                >
                  {edge.label}
                </text>
              )}
            </g>
          );
        })}

        {/* Nodes */}
        {graph.nodes.map((node) => {
          const p = posMap.get(node.id);
          if (!p) return null;
          const colors = KIND_COLORS[node.kind] ?? KIND_COLORS.step;
          const active = isNodeActive(node.id, activeStates);

          return (
            <g key={node.id} transform={`translate(${p.x}, ${p.y})`}>
              {active && (
                <circle
                  r={nodeR + 8}
                  fill="rgba(56, 189, 248, 0.16)"
                  stroke="#38bdf8"
                  strokeWidth={1.5}
                  strokeOpacity={0.7}
                />
              )}
              <circle
                r={nodeR}
                fill={colors.fill}
                stroke={active ? "#38bdf8" : colors.stroke}
                strokeWidth={active ? 2.5 : 1.75}
              />
              {node.is_final && (
                <circle
                  r={nodeR - 4}
                  fill="none"
                  stroke={colors.stroke}
                  strokeWidth={1}
                  strokeOpacity={0.6}
                />
              )}
              <circle r={isMini ? 3.5 : 4.5} fill={active ? "#38bdf8" : colors.stroke} />
              <text
                y={nodeR + (isMini ? 14 : 17)}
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
                  fill="#94a3b8"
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
