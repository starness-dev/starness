import { useEffect, useRef, useState } from "react";
import type { InstanceSnapshot, MachineSummary } from "../api";

interface ShareModalProps {
  open: boolean;
  onClose: () => void;
  machine: MachineSummary;
  instance?: InstanceSnapshot | null;
}

export function ShareModal({ open, onClose, machine, instance }: ShareModalProps) {
  const [tab, setTab] = useState<"human" | "agent">("human");
  const [copied, setCopied] = useState(false);
  const dialogRef = useRef<HTMLDialogElement | null>(null);

  useEffect(() => {
    const dlg = dialogRef.current;
    if (!dlg) return;
    if (open) {
      if (!dlg.open) dlg.showModal();
    } else if (dlg.open) {
      dlg.close();
    }
  }, [open]);

  const origin = typeof window !== "undefined" ? window.location.origin : "";
  const humanUrl = instance
    ? `${origin}/ui/#/${encodeURIComponent(machine.id)}/runs/${encodeURIComponent(instance.id)}`
    : `${origin}/ui/#/${encodeURIComponent(machine.id)}`;

  const apiUrl = instance
    ? `${origin}/statecharts/${encodeURIComponent(machine.id)}/instances/${encodeURIComponent(instance.id)}`
    : `${origin}/statecharts/${encodeURIComponent(machine.id)}`;

  const agentPrompt = instance
    ? [
        `You are interacting with a Starness durable statechart instance.`,
        `Starness exposes typed states, SSE traces, and strict JSON event schemas over HTTP.`,
        ``,
        `Instance: GET ${apiUrl}`,
        `Dispatch: POST ${apiUrl}/events  (body: {"type": "<EVENT>", ...})`,
        `Trace SSE: GET ${apiUrl}/trace`,
        `Current state: ${instance.status} in ${instance.active_states.join(", ") || instance.status}`,
        instance.accepted_events && instance.accepted_events.length > 0
          ? `Accepted events:\n${JSON.stringify(instance.accepted_events, null, 2)}`
          : `Accepted events: none (terminal or running)`,
        `Docs & primer: https://starness.dev/llms.txt`,
      ].join("\n")
    : [
        `You are interacting with a Starness durable statechart workflow: ${machine.id}.`,
        `Starness exposes typed states, SSE traces, and strict JSON event schemas over HTTP.`,
        ``,
        `Inspect: GET ${apiUrl} (pass Accept: text/markdown for this summary)`,
        `Start run: POST ${apiUrl}/instances`,
        `Diagram IR: GET ${apiUrl}/diagram?format=graph`,
        machine.input_schema
          ? `Input schema:\n${JSON.stringify(machine.input_schema, null, 2)}`
          : `Input schema: none required (POST {})`,
        `Docs & primer: https://starness.dev/llms.txt`,
      ].join("\n");

  const handleCopy = async (text: string) => {
    try {
      await navigator.clipboard.writeText(text);
      setCopied(true);
      setTimeout(() => setCopied(false), 1800);
    } catch {
      // Ignore
    }
  };

  return (
    <dialog
      ref={dialogRef}
      className="starness-modal"
      onClose={onClose}
      onClick={(e) => {
        if (e.target === dialogRef.current) onClose();
      }}
    >
      <div className="flex flex-col gap-4 p-5 sm:p-6">
        <div className="flex items-start justify-between gap-3">
          <div>
            <h2 className="text-lg font-bold text-slate-50">
              {instance ? "Share run" : "Share workflow"}
            </h2>
            <p className="mt-0.5 font-mono text-xs text-slate-400">
              {machine.id}
              {instance ? ` · ${instance.id}` : ""}
            </p>
          </div>
          <button
            type="button"
            onClick={onClose}
            aria-label="Close share dialog"
            className="flex h-8 w-8 cursor-pointer items-center justify-center rounded-lg border border-sky-300/20 bg-[#0d1424] text-slate-300 hover:text-white"
          >
            ✕
          </button>
        </div>

        {/* Consistent Underline Tabs */}
        <div className="flex gap-5 border-b border-sky-300/15">
          <button
            type="button"
            onClick={() => {
              setTab("human");
              setCopied(false);
            }}
            className={`cursor-pointer border-b-2 pb-2 text-xs font-semibold transition-colors ${
              tab === "human"
                ? "border-[#38bdf8] text-slate-50"
                : "border-transparent text-slate-400 hover:text-slate-200"
            }`}
          >
            For Human
          </button>
          <button
            type="button"
            onClick={() => {
              setTab("agent");
              setCopied(false);
            }}
            className={`cursor-pointer border-b-2 pb-2 text-xs font-semibold transition-colors ${
              tab === "agent"
                ? "border-[#38bdf8] text-slate-50"
                : "border-transparent text-slate-400 hover:text-slate-200"
            }`}
          >
            For Agent
          </button>
        </div>

        {tab === "human" ? (
          <div className="flex flex-col gap-3">
            <label className="text-xs font-medium text-slate-300">Direct link</label>
            <div className="flex flex-col gap-2 sm:flex-row">
              <input
                type="text"
                readOnly
                value={humanUrl}
                onFocus={(e) => e.currentTarget.select()}
                className="starness-input min-h-[42px] flex-1 rounded-xl border border-sky-300/20 bg-[#0d1424] px-3 font-mono text-xs text-slate-200"
              />
              <button
                type="button"
                onClick={() => handleCopy(humanUrl)}
                className="starness-btn min-h-[42px] shrink-0 cursor-pointer rounded-xl bg-[#38bdf8] px-4 text-xs font-semibold text-[#030712] hover:bg-sky-300"
              >
                {copied ? "Copied" : "Copy link"}
              </button>
            </div>
          </div>
        ) : (
          <div className="flex flex-col gap-3">
            <p className="text-xs leading-relaxed text-slate-400">
              Agents fetching <code className="text-slate-300">{apiUrl}</code> with{" "}
              <code className="text-slate-300">Accept: text/markdown</code> get this automatically,
              or copy the self-contained prompt below.
            </p>
            <pre className="max-h-56 overflow-auto whitespace-pre-wrap rounded-xl border border-sky-300/20 bg-[#030712] p-3 font-mono text-[11px] leading-relaxed text-slate-300">
              {agentPrompt}
            </pre>
            <div className="flex items-center justify-between gap-2">
              <span className="font-mono text-[10px] text-slate-400">
                Includes Starness primer + schema + llms.txt
              </span>
              <button
                type="button"
                onClick={() => handleCopy(agentPrompt)}
                className="starness-btn min-h-[40px] shrink-0 cursor-pointer rounded-xl bg-[#38bdf8] px-4 text-xs font-semibold text-[#030712] hover:bg-sky-300"
              >
                {copied ? "Copied" : "Copy agent prompt"}
              </button>
            </div>
          </div>
        )}
      </div>
    </dialog>
  );
}
