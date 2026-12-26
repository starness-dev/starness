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
import { HomeView } from "./components/HomeView";
import { InspectorPanel, type InspectorTab } from "./components/InspectorPanel";
import { RunsView } from "./components/RunsView";
import { ShareModal } from "./components/ShareModal";
import { StartRunView } from "./components/StartRunView";
import { createLayeredStateStore } from "./lib/layeredStore";

type RouteState =
  | { view: "home" }
  | { view: "start"; machineId: string }
  | { view: "runs"; machineId: string }
  | { view: "run"; machineId: string; instanceId: string };

function parseRouteFromHash(): RouteState {
  const hash = window.location.hash.replace(/^#\/?/, "");
  if (!hash) return { view: "home" };
  const parts = hash.split("/").filter(Boolean).map(decodeURIComponent);
  if (parts.length >= 3 && (parts[1] === "runs" || parts[1] === "instances")) {
    return { view: "run", machineId: parts[0], instanceId: parts[2] };
  }
  if (parts.length === 2 && (parts[1] === "runs" || parts[1] === "instances")) {
    return { view: "runs", machineId: parts[0] };
  }
  if (parts.length >= 1) {
    return { view: "start", machineId: parts[0] };
  }
  return { view: "home" };
}

function navigateTo(next: RouteState) {
  let hash = "#/";
  if (next.view === "start") {
    hash = `#/${encodeURIComponent(next.machineId)}`;
  } else if (next.view === "runs") {
    hash = `#/${encodeURIComponent(next.machineId)}/runs`;
  } else if (next.view === "run") {
    hash = `#/${encodeURIComponent(next.machineId)}/runs/${encodeURIComponent(next.instanceId)}`;
  }
  if (window.location.hash !== hash) {
    window.location.hash = hash;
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
  const [shareTarget, setShareTarget] = useState<{
    machine: MachineSummary;
    instance?: InstanceSnapshot | null;
  } | null>(null);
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

  const go = useCallback((next: RouteState) => {
    navigateTo(next);
    setRoute(next);
  }, []);

  const handleApiError = useCallback((err: unknown) => {
    if (err instanceof UnauthorizedError) {
      setAuthRequired(true);
      return true;
    }
    return false;
  }, []);

  const refreshMachines = useCallback(async () => {
    try {
      const list = await listMachines();
      setMachines(list);
      setAuthRequired(false);
      setAuthError(null);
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

  const activeMachineId = route.view === "home" ? "" : route.machineId;
  const selectedMachine =
    machines.find((m) => m.id === activeMachineId) ?? (route.view === "home" ? null : machines[0] ?? null);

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

  // Refresh instances whenever returning to Start Run or Runs views
  useEffect(() => {
    if (!activeMachineId || (route.view !== "runs" && route.view !== "start")) return;
    let cancelled = false;
    void (async () => {
      try {
        const insts = await listInstances(activeMachineId);
        if (!cancelled) setInstances(insts);
      } catch (err) {
        if (!cancelled) handleApiError(err);
      }
    })();
    return () => {
      cancelled = true;
    };
  }, [activeMachineId, route.view, handleApiError]);

  // Load active instance snapshot + subscribe to live SSE trace
  useEffect(() => {
    if (route.view !== "run" || !activeMachineId) {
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
  }, [activeMachineId, route, handleApiError]);

  const handleStartRun = async (opts: { id?: string; input?: Record<string, unknown> }) => {
    if (!activeMachineId) return;
    const created = await createInstance(activeMachineId, opts);
    setInstances((prev) => [created, ...prev.filter((i) => i.id !== created.id)]);
    stateStoreRef.current = createLayeredStateStore();
    stateStoreRef.current.setServerContext(created.context);
    setSnapshot(created);
    go({ view: "run", machineId: activeMachineId, instanceId: created.id });
    void refreshMachines();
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
        Loading statecharts…
      </div>
    );
  }

  if (machines.length === 0) {
    return (
      <div className="starness-observatory-bg flex min-h-dvh items-center justify-center p-6 text-center text-sm text-slate-400">
        No statecharts registered on this server.
      </div>
    );
  }

  const shareModal = shareTarget && (
    <ShareModal
      open={Boolean(shareTarget)}
      onClose={() => setShareTarget(null)}
      machine={shareTarget.machine}
      instance={shareTarget.instance}
    />
  );

  // Home View (#/)
  if (route.view === "home") {
    return (
      <>
        <HomeView
          machines={machines}
          onStartRun={(machineId) => go({ view: "start", machineId })}
          onViewRuns={(machineId) => go({ view: "runs", machineId })}
        />
        {shareModal}
      </>
    );
  }

  if (!selectedMachine) {
    return (
      <HomeView
        machines={machines}
        onStartRun={(machineId) => go({ view: "start", machineId })}
        onViewRuns={(machineId) => go({ view: "runs", machineId })}
      />
    );
  }

  // Runs List View (#/:machine/runs)
  if (route.view === "runs") {
    return (
      <>
        <RunsView
          machine={selectedMachine}
          instances={instances}
          onBackHome={() => {
            void refreshMachines();
            go({ view: "home" });
          }}
          onNewRunTab={() => go({ view: "start", machineId: selectedMachine.id })}
          onOpenInstance={(instId) =>
            go({ view: "run", machineId: selectedMachine.id, instanceId: instId })
          }
          onShareWorkflow={() => setShareTarget({ machine: selectedMachine })}
          onShareInstance={(inst) => setShareTarget({ machine: selectedMachine, instance: inst })}
        />
        {shareModal}
      </>
    );
  }

  // Active Single-Run View (#/:machine/runs/:id)
  if (route.view === "run" && snapshot) {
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
          onBackToWorkflow={() => {
            void refreshMachines();
            go({ view: "start", machineId: selectedMachine.id });
          }}
          onShareInstance={() => setShareTarget({ machine: selectedMachine, instance: snapshot })}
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
        {shareModal}
      </>
    );
  }

  // Start Run View (#/:machine)
  return (
    <>
      <StartRunView
        selectedMachine={selectedMachine}
        instances={instances}
        mermaidDiagram={mermaidDiagram}
        simplifiedGraph={simplifiedGraph}
        onBackHome={() => {
          void refreshMachines();
          go({ view: "home" });
        }}
        onViewRuns={() => go({ view: "runs", machineId: selectedMachine.id })}
        onShareWorkflow={() => setShareTarget({ machine: selectedMachine })}
        onSecretsUpdated={refreshMachines}
        onStartRun={handleStartRun}
      />
      {shareModal}
    </>
  );
}
