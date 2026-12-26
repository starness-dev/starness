import type { MachineSummary } from "../api";
import { humanizeTitle } from "../lib/format";
import { StarnessFooter } from "./StarnessFooter";

interface HomeViewProps {
  machines: MachineSummary[];
  onStartRun: (machineId: string) => void;
  onViewRuns: (machineId: string) => void;
}

export function HomeView({ machines, onStartRun, onViewRuns }: HomeViewProps) {
  const totalActive = machines.reduce(
    (sum, m) => sum + (m.instance_counts?.active ?? 0) + (m.instance_counts?.waiting ?? 0),
    0,
  );

  return (
    <div className="starness-observatory-bg min-h-dvh w-full">
      <div className="mx-auto flex min-h-dvh w-full max-w-[760px] flex-col gap-6 px-4 py-6 sm:px-6 sm:py-12">
        <header className="flex flex-col gap-1">
          <h1 className="text-2xl font-bold text-slate-50 sm:text-3xl">Starness Workflows</h1>
          <p className="text-xs text-slate-400 sm:text-sm">
            {machines.length} {machines.length === 1 ? "workflow" : "workflows"} · {totalActive}{" "}
            active {totalActive === 1 ? "run" : "runs"}
          </p>
        </header>

        <main className="flex flex-col gap-3.5">
          {machines.map((m) => {
            const totalRuns = Object.values(m.instance_counts ?? {}).reduce((a, b) => a + b, 0);
            const waiting = m.instance_counts?.waiting ?? 0;
            const running = m.instance_counts?.active ?? 0;
            const secrets = m.secrets ?? [];
            const missingSecrets = secrets.filter((s) => !s.configured);
            const missingRequired = missingSecrets.filter((s) => !s.optional);

            return (
              <div
                key={m.id}
                className={`flex flex-col justify-between gap-4 rounded-2xl border bg-[#0d1424] p-5 sm:flex-row sm:items-center ${
                  missingRequired.length > 0 ? "border-sky-300/20" : "border-sky-300/15"
                }`}
              >
                <div className="min-w-0 flex flex-col gap-1.5">
                  <div className="flex flex-wrap items-baseline gap-2.5">
                    <h2 className="text-lg font-bold text-slate-50">{humanizeTitle(m.id)}</h2>
                    <span className="font-mono text-xs text-slate-400">{m.id}</span>
                  </div>
                  {m.description && (
                    <p className="text-xs leading-relaxed text-slate-300 sm:text-sm">
                      {m.description}
                    </p>
                  )}
                  <div className="flex flex-wrap items-center gap-2 pt-0.5 font-mono text-[11px]">
                    {secrets.length > 0 &&
                      (missingSecrets.length === 0 ? (
                        <span className="text-emerald-400">
                          ✓ Secrets ready ({secrets.length}/{secrets.length})
                        </span>
                      ) : (
                        <span className="text-slate-300">
                          {missingSecrets.length} secret{missingSecrets.length === 1 ? "" : "s"} not
                          set ({missingSecrets.map((s) => s.name).join(", ")})
                        </span>
                      ))}
                    <span className="text-slate-400">
                      {secrets.length > 0 ? "· " : ""}
                      {waiting > 0 ? `${waiting} waiting` : ""}
                      {waiting > 0 && running > 0 ? " · " : ""}
                      {running > 0 ? `${running} running` : ""}
                      {waiting === 0 && running === 0 ? `${totalRuns} runs` : ""}
                    </span>
                  </div>
                </div>

                <div className="flex shrink-0 items-center gap-2">
                  <button
                    type="button"
                    onClick={() => onViewRuns(m.id)}
                    className="starness-btn flex min-h-[42px] flex-1 cursor-pointer items-center justify-center whitespace-nowrap rounded-xl border border-sky-300/20 bg-[#070d1c] px-4 text-xs font-medium text-slate-200 hover:border-sky-300/40 sm:min-h-[38px] sm:flex-initial"
                  >
                    Runs ({totalRuns})
                  </button>
                  <button
                    type="button"
                    onClick={() => onStartRun(m.id)}
                    className="starness-btn flex min-h-[42px] flex-1 cursor-pointer items-center justify-center whitespace-nowrap rounded-xl bg-[#38bdf8] px-4 text-xs font-semibold text-[#030712] hover:bg-sky-300 sm:min-h-[38px] sm:flex-initial"
                  >
                    Start run…
                  </button>
                </div>
              </div>
            );
          })}
        </main>

        <StarnessFooter />
      </div>
    </div>
  );
}
