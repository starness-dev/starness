import React, { useRef, useState } from "react";

interface DiagramViewportProps {
  zoom: number;
  offset: { x: number; y: number };
  onZoomChange: (next: number) => void;
  onOffsetChange: (next: { x: number; y: number }) => void;
  children: React.ReactNode;
}

export function DiagramViewport({
  zoom,
  offset,
  onZoomChange,
  onOffsetChange,
  children,
}: DiagramViewportProps) {
  const [dragging, setDragging] = useState(false);
  const dragStartRef = useRef<{ x: number; y: number; ox: number; oy: number } | null>(null);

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
    onOffsetChange({ x: dragStartRef.current.ox + dx, y: dragStartRef.current.oy + dy });
  };

  const onPointerUp = (e: React.PointerEvent<HTMLDivElement>) => {
    if (e.currentTarget.hasPointerCapture(e.pointerId)) {
      e.currentTarget.releasePointerCapture(e.pointerId);
    }
    setDragging(false);
    dragStartRef.current = null;
  };

  const onWheel = (e: React.WheelEvent<HTMLDivElement>) => {
    e.preventDefault();
    const factor = e.deltaY < 0 ? 1.12 : 0.89;
    const next = Math.min(3, Math.max(0.4, Number((zoom * factor).toFixed(2))));
    onZoomChange(next);
  };

  return (
    <div
      onPointerDown={onPointerDown}
      onPointerMove={onPointerMove}
      onPointerUp={onPointerUp}
      onPointerCancel={onPointerUp}
      onWheel={onWheel}
      className={`relative h-full w-full overflow-hidden touch-none select-none bg-[#030712] ${
        dragging ? "cursor-grabbing" : "cursor-grab"
      }`}
    >
      <div
        className="flex h-full w-full items-center justify-center p-4"
        style={{
          transform: `translate(${offset.x}px, ${offset.y}px) scale(${zoom})`,
          transformOrigin: "center center",
          transition: dragging ? "none" : "transform 80ms ease-out",
        }}
      >
        {children}
      </div>
      <span className="pointer-events-none absolute bottom-2.5 right-3 font-mono text-[10px] text-slate-400">
        Drag to pan · Scroll to zoom
      </span>
    </div>
  );
}
