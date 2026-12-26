import { useCallback, useEffect, useRef, useState } from "react";
import {
  type InstanceSnapshot,
  type MachineSummary,
  type SimplifiedGraph,
  type TraceRecord,
  UnauthorizedError,
  cancelInstance,
  clearAuthToken,
  createInstance,
  getDiagram,
  getDiagramGraph,
  getInstance,
  listInstances,
  listMachines,
  sendEvent,
  setAuthToken,
  subscribeInstanceTrace,
  uploadInstanceFile,
} from "./api";
import { ActiveRunView } from "./components/ActiveRunView";
import { InspectorPanel, type InspectorTab } from "./components/InspectorPanel";
import { StartRunView } from "./components/StartRunView";
import { createLayeredStateStore } from "./lib/layeredStore";

interface RouteState {
  machineId?: string;
  instanceId?: string;
}

function parseRouteFromHash(): RouteState {
  const hash = window.location.hash.replace(/^#\/?/, "");
  if (!hash) return {};
  const parts = hash.split("/").filter(Boolean).map(decodeURIComponent);
  if (parts.length >= 3 && (parts[1] === "runs" || parts[1] === "instances")) {
    return { machineId: parts[0], instanceId: parts[2] };
  }
  if (parts.length >= 1) {
    return { machineId: parts[0] };
  }
  return {};
}

function setRouteHash(machineId: string, instanceId?: string) {
  const next = instanceId
    ? `#/${encodeURIComponent(machineId)}/runs/${encodeURIComponent(instanceId)}`
    : `#/${encodeURIComponent(machineId)}`;
  if (window.location.hash !== next) {
    window.location.hash = next;
  }
}

export function App() {
  const [route, setRoute] = useState<RouteState>(() => parseRouteFromHash());
  const [machines, setMachines] = useState<MachineSummary[]>([]);
  const [loading, setLoading] = useState(true);
  const [instances, setInstances] = useState<InstanceSnapshot[]>([]);
  const [snapshot, setSnapshot] = useState<InstanceSnapshot | null>(null);
  const [traces, setTraces] = useState<TraceRecord[]>([]);
  const [mermaidDiagram, setMermaidDiagram] = useState<string>("");
  const [simplifiedGraph, setSimplifiedGraph] = useState<SimplifiedGraph | null>(null);
  const [inspectOpen, setInspectOpen] = useState(false);
  const [inspectTab, setInspectTab] = useState<InspectorTab>("diagram");
  const [submittingEvent, setSubmittingEvent] = useState<string | null>(null);
  const [runError, setRunError] = useState<string | null>(null);
  const [authRequired, setAuthRequired] = useState(false);
  const [tokenInput, setTokenInput] = useState("");
  const [authError, setAuthError] = useState<string | null>(null);

  const stateStoreRef = useRef(createLayeredStateStore());

  useEffect(() => {
    const onHash = () => setRoute(parseRouteFromHash());
    window.addEventListener("hashchange", onHash);
    return () => window.removeEventListener("hashchange", onHash);
  }, []);

  const handleApiError = useCallback((err: unknown) => {
    if (err instanceof UnauthorizedError) {
      setAuthRequired(true);
      return true;
    }
    return false;
  }, []);

  // Load registered machines
  const refreshMachines = useCallback(async () => {
    try {
      const list = await listMachines();
      setMachines(list);
      setAuthRequired(false);
      setAuthError(null);
      if (list.length > 0 && !parseRouteFromHash().machineId) {
        setRoute({ machineId: list[0].id });
      }
    } catch (err) {
      if (!handleApiError(err)) {
        setRunError(err instanceof Error ? err.message : String(err));
      }
    } finally {
      setLoading(false);
    }
  }, [handleApiError]);

  useEffect(() => {
    void refreshMachines();
  }, [refreshMachines]);

  const activeMachineId = route.machineId ?? machines[0]?.id ?? "";
  const selectedMachine = machines.find((m) => m.id === activeMachineId) ?? machines[0] ?? null;

  // Load diagrams and recent runs for the active machine
  useEffect(() => {
    if (!activeMachineId) return;
    let cancelled = false;
    void (async () => {
      try {
        const [mermaid, graph, insts] = await Promise.all([
          getDiagram(activeMachineId),
          getDiagramGraph(activeMachineId),
          listInstances(activeMachineId),
        ]);
        if (cancelled) return;
        setMermaidDiagram(mermaid);
        setSimplifiedGraph(graph);
        setInstances(insts);
      } catch (err) {
        if (!cancelled) handleApiError(err);
      }
    })();
    return () => {
      cancelled = true;
    };
  }, [activeMachineId, handleApiError]);

  // Load active instance snapshot + subscribe to live SSE trace
  useEffect(() => {
    if (!activeMachineId || !route.instanceId) {
      setSnapshot(null);
      setTraces([]);
      return;
    }
    const instId = route.instanceId;
    let cancelled = false;
    stateStoreRef.current = createLayeredStateStore();
    setTraces([]);
    setRunError(null);

    const refreshSnapshot = async () => {
      try {
        const snap = await getInstance(activeMachineId, instId);
        if (cancelled) return;
        stateStoreRef.current.setServerContext(snap.context);
        setSnapshot(snap);
      } catch (err) {
        if (!cancelled && !handleApiError(err)) {
          setRunError(err instanceof Error ? err.message : String(err));
        }
      }
    };

    void refreshSnapshot();

    const unsub = subscribeInstanceTrace(
      activeMachineId,
      instId,
      (rec) => {
        if (cancelled) return;
        setTraces((prev) => {
          if (prev.some((p) => p.seq === rec.seq && p.kind === rec.kind)) return prev;
          return [...prev, rec];
        });
        if (rec.kind !== "service_progress") {
          void refreshSnapshot();
        }
      },
      () => setAuthRequired(true),
    );

    return () => {
      cancelled = true;
      unsub();
    };
  }, [activeMachineId, route.instanceId, handleApiError]);

  const handleStartRun = async (opts: { id?: string; input?: Record<string, unknown> }) => {
    if (!activeMachineId) return;
    const created = await createInstance(activeMachineId, opts);
    setInstances((prev) => [created, ...prev.filter((i) => i.id !== created.id)]);
    stateStoreRef.current = createLayeredStateStore();
    stateStoreRef.current.setServerContext(created.context);
    setSnapshot(created);
    setRouteHash(activeMachineId, created.id);
    setRoute({ machineId: activeMachineId, instanceId: created.id });
  };

  const handleSendEvent = async (
    eventName: string,
    payload?: Record<string, unknown>,
    draftFields?: string[],
  ) => {
    if (!activeMachineId || !snapshot) return;
    setSubmittingEvent(eventName);
    setRunError(null);
    try {
      const next = await sendEvent(activeMachineId, snapshot.id, eventName, payload);
      if (draftFields && draftFields.length > 0) {
        stateStoreRef.current.clearDrafts();
      }
      stateStoreRef.current.setServerContext(next.context);
      setSnapshot(next);
    } catch (err) {
      if (!handleApiError(err)) {
        setRunError(err instanceof Error ? err.message : String(err));
      }
    } finally {
      setSubmittingEvent(null);
    }
  };

  const handleCancelRun = async () => {
    if (!activeMachineId || !snapshot) return;
    try {
      await cancelInstance(activeMachineId, snapshot.id);
      const next = await getInstance(activeMachineId, snapshot.id);
      setSnapshot(next);
    } catch (err) {
      if (!handleApiError(err)) {
        setRunError(err instanceof Error ? err.message : String(err));
      }
    }
  };

  // Auth Gate
  if (authRequired) {
    return (
      <div className="starness-observatory-bg flex min-h-dvh items-center justify-center p-4">
        <form
          onSubmit={async (e) => {
            e.preventDefault();
            setAuthToken(tokenInput);
            setAuthError(null);
            try {
              const list = await listMachines();
              setMachines(list);
              setAuthRequired(false);
            } catch {
              clearAuthToken();
              setAuthError("Invalid bearer token. Please try again.");
            }
          }}
          className="flex w-full max-w-sm flex-col gap-4 rounded-2xl border border-sky-300/20 bg-[#0d1424] p-6"
        >
          <div>
            <h1 className="text-lg font-bold text-slate-50">Authentication required</h1>
            <p className="mt-1 text-xs text-slate-400">
              Enter the bearer token configured for this Starness server.
            </p>
          </div>
          {authError && <p className="text-xs text-rose-300">{authError}</p>}
          <input
            type="password"
            value={tokenInput}
            onChange={(e) => setTokenInput(e.target.value)}
            placeholder="Bearer token"
            className="starness-input min-h-[44px] w-full rounded-xl border border-sky-300/20 bg-[#070d1c] px-3 py-2 font-mono text-sm text-slate-100"
          />
          <button
            type="submit"
            className="starness-btn min-h-[44px] cursor-pointer rounded-xl bg-[#38bdf8] px-4 text-sm font-semibold text-[#030712] hover:bg-sky-300"
          >
            Unlock
          </button>
        </form>
      </div>
    );
  }

  if (loading) {
    return (
      <div className="starness-observatory-bg flex min-h-dvh items-center justify-center text-sm text-slate-400">
        Loading statechart…
      </div>
    );
  }

  if (!selectedMachine) {
    return (
      <div className="starness-observatory-bg flex min-h-dvh items-center justify-center p-6 text-center text-sm text-slate-400">
        No statecharts registered on this server.
      </div>
    );
  }

  // Single-Run View
  if (route.instanceId && snapshot) {
    return (
      <>
        <ActiveRunView
          machine={selectedMachine}
          snapshot={snapshot}
          traces={traces}
          stateStore={stateStoreRef.current}
          submittingEvent={submittingEvent}
          errorMessage={runError}
          onDismissError={() => setRunError(null)}
          onSendEvent={handleSendEvent}
          onCancelRun={handleCancelRun}
          onUploadFile={async (file, filename, mime) => {
            try {
              return await uploadInstanceFile(activeMachineId, snapshot.id, file, filename, mime);
            } catch (err) {
              handleApiError(err);
              throw err;
            }
          }}
          onOpenInspect={(tab = "diagram") => {
            setInspectTab(tab);
            setInspectOpen(true);
          }}
        />
        <InspectorPanel
          open={inspectOpen}
          initialTab={inspectTab}
          onClose={() => setInspectOpen(false)}
          snapshot={snapshot}
          traces={traces}
          mermaidDiagram={mermaidDiagram}
          simplifiedGraph={simplifiedGraph}
        />
      </>
    );
  }

  // Start Run / Launcher View
  return (
    <StartRunView
      machines={machines}
      selectedMachine={selectedMachine}
      onSelectMachine={(id) => {
        setRouteHash(id);
        setRoute({ machineId: id });
      }}
      instances={instances}
      onOpenInstance={(instId) => {
        setRouteHash(selectedMachine.id, instId);
        setRoute({ machineId: selectedMachine.id, instanceId: instId });
      }}
      mermaidDiagram={mermaidDiagram}
      simplifiedGraph={simplifiedGraph}
      onStartRun={handleStartRun}
    />
  );
}
