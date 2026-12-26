import "@testing-library/jest-dom/vitest";
import { afterEach, describe, expect, it, vi } from "vitest";
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import type { InstanceSnapshot, MachineSummary, SimplifiedGraph, TraceRecord } from "../../api";
import * as api from "../../api";
import { ActiveRunView } from "../ActiveRunView";
import { HomeView } from "../HomeView";
import { InspectorPanel } from "../InspectorPanel";
import { RunsView } from "../RunsView";
import { ShareModal } from "../ShareModal";
import { StarnessFooter } from "../StarnessFooter";
import { StartRunView } from "../StartRunView";
import { TypedSchemaForm } from "../TypedSchemaForm";
import { createLayeredStateStore } from "../../lib/layeredStore";

if (typeof globalThis.ResizeObserver === "undefined") {
  globalThis.ResizeObserver = class ResizeObserver {
    observe() {}
    unobserve() {}
    disconnect() {}
  };
}

// jsdom does not implement HTMLDialogElement.prototype.showModal / close
if (typeof HTMLDialogElement !== "undefined") {
  HTMLDialogElement.prototype.showModal = function showModal() {
    this.setAttribute("open", "");
  };
  HTMLDialogElement.prototype.close = function close() {
    this.removeAttribute("open");
  };
}

vi.mock("mermaid", () => ({
  default: {
    initialize: vi.fn(),
    render: vi.fn(async () => ({ svg: '<svg id="mermaid_mock"><g /></svg>' })),
  },
}));

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
});

const SAMPLE_GRAPH: SimplifiedGraph = {
  workflow_id: "chat_harness",
  title: "Chat Harness",
  nodes: [
    {
      id: "gather_input",
      label: "Gather Input",
      kind: "human",
      role_label: "Human",
      is_initial: true,
      is_final: false,
      rank: 0,
      lane: 0,
    },
    {
      id: "thinking",
      label: "Thinking",
      kind: "llm",
      role_label: "LLM",
      is_initial: false,
      is_final: false,
      rank: 1,
      lane: 0,
    },
    {
      id: "done",
      label: "Done",
      kind: "outcome",
      role_label: "Done",
      is_initial: false,
      is_final: true,
      rank: 1,
      lane: 1,
    },
  ],
  edges: [
    { from: "gather_input", to: "thinking", label: "Prompt", is_loop_back: false, is_human: true },
    { from: "thinking", to: "gather_input", label: "Done", is_loop_back: true, is_human: false },
    { from: "gather_input", to: "done", label: "Exit", is_loop_back: false, is_human: true },
  ],
  parallel_groups: [],
  stats: { raw_nodes: 4, raw_edges: 5, simplified_nodes: 3, simplified_edges: 3 },
};

const MACHINE_WITH_MISSING_SECRET: MachineSummary = {
  id: "chat_harness",
  description: "Minimal multi-turn AI chat harness",
  initial: "gather_input",
  completable: true,
  default_context: {},
  instance_counts: { waiting: 1, active: 0, completed: 1, failed: 0 },
  secrets: [{ name: "OPENAI_API_KEY", optional: false, configured: false }],
};

const MACHINE_ALL_SECRETS_SET: MachineSummary = {
  ...MACHINE_WITH_MISSING_SECRET,
  id: "release_approval",
  description: "Release review workflow",
  secrets: [{ name: "OPENAI_API_KEY", optional: false, configured: true }],
  input_schema: {
    type: "object",
    required: ["release_tag"],
    properties: {
      release_tag: { type: "string", description: "v0.4.1" },
    },
  },
};

function makeSnapshot(overrides: Partial<InstanceSnapshot> = {}): InstanceSnapshot {
  return {
    machine: "chat_harness",
    id: "inst-123",
    status: "waiting",
    done: false,
    active_states: ["gather_input"],
    history: {},
    context: { model: "gpt-6-luna", messages: [] },
    output: null,
    error: null,
    created_at_ms: 1000,
    updated_at_ms: 2500,
    allowed_events: ["PROMPT"],
    accepted_events: [
      {
        name: "PROMPT",
        payload_schema: {
          type: "object",
          required: ["text"],
          properties: { text: { type: "string" } },
        },
      },
      {
        name: "CANCEL_RELEASE",
        payload_schema: {
          type: "object",
          required: ["reason"],
          properties: { reason: { type: "string" } },
        },
      },
    ],
    active_state_descriptions: { gather_input: "Waiting for user prompt" },
    ...overrides,
  };
}

describe("StarnessFooter", () => {
  it("renders Powered by Starness with homepage and GitHub links", () => {
    render(<StarnessFooter />);
    expect(screen.getByText(/Powered by/i)).toBeInTheDocument();
    expect(screen.getByRole("link", { name: /starness\.dev/i })).toHaveAttribute(
      "href",
      "https://starness.dev",
    );
    expect(screen.getByRole("link", { name: /github/i })).toHaveAttribute(
      "href",
      "https://github.com/starness-dev/starness",
    );
  });
});

describe("HomeView", () => {
  it("lists workflows, secret readiness, active counts, and routes Start run / Runs", () => {
    const onStartRun = vi.fn();
    const onViewRuns = vi.fn();
    render(
      <HomeView
        machines={[MACHINE_WITH_MISSING_SECRET, MACHINE_ALL_SECRETS_SET]}
        onStartRun={onStartRun}
        onViewRuns={onViewRuns}
      />,
    );

    expect(screen.getByText("Starness Workflows")).toBeInTheDocument();
    expect(screen.getByText("Chat Harness")).toBeInTheDocument();
    expect(screen.getByText("Release Approval")).toBeInTheDocument();
    expect(screen.getByText(/1 secret not set \(OPENAI_API_KEY\)/)).toBeInTheDocument();
    expect(screen.getByText(/✓ Secrets ready \(1\/1\)/)).toBeInTheDocument();

    fireEvent.click(screen.getAllByRole("button", { name: "Start run…" })[0]);
    expect(onStartRun).toHaveBeenCalledWith("chat_harness");

    fireEvent.click(screen.getAllByRole("button", { name: /Runs \(/ })[1]);
    expect(onViewRuns).toHaveBeenCalledWith("release_approval");
  });
});

describe("RunsView", () => {
  it("filters runs accurately including error-terminal final states and renders uniform Open → + Share", () => {
    const onBackHome = vi.fn();
    const onNewRunTab = vi.fn();
    const onOpenInstance = vi.fn();
    const onShareWorkflow = vi.fn();
    const onShareInstance = vi.fn();

    const instances: InstanceSnapshot[] = [
      makeSnapshot({ id: "inst-wait", status: "waiting", active_states: ["gather_input"] }),
      makeSnapshot({
        id: "inst-err-final",
        status: "completed",
        active_states: ["failed"],
        context: { error: "ApiKeyEnvNotFound" },
      }),
      makeSnapshot({ id: "inst-done", status: "completed", active_states: ["done"] }),
    ];

    render(
      <RunsView
        machine={MACHINE_WITH_MISSING_SECRET}
        instances={instances}
        onBackHome={onBackHome}
        onNewRunTab={onNewRunTab}
        onOpenInstance={onOpenInstance}
        onShareWorkflow={onShareWorkflow}
        onShareInstance={onShareInstance}
      />,
    );

    expect(screen.getByRole("button", { name: "All (3)" })).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Waiting (1)" })).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Completed (1)" })).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Failed (1)" })).toBeInTheDocument();

    // Filter to Failed -> only error-terminal instance remains
    fireEvent.click(screen.getByRole("button", { name: "Failed (1)" }));
    expect(screen.getByText("inst-err-final")).toBeInTheDocument();
    expect(screen.queryByText("inst-wait")).not.toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "Open →" }));
    expect(onOpenInstance).toHaveBeenCalledWith("inst-err-final");

    fireEvent.click(screen.getByRole("button", { name: "← All workflows" }));
    expect(onBackHome).toHaveBeenCalled();
  });
});

describe("StartRunView", () => {
  it("disables Start run when required secrets are unset, saves secrets, and renders inline Summary | Detailed diagram", async () => {
    const setSecretSpy = vi
      .spyOn(api, "setMachineSecret")
      .mockResolvedValue([{ name: "OPENAI_API_KEY", optional: false, configured: true }]);
    const onSecretsUpdated = vi.fn().mockResolvedValue(undefined);
    const onStartRun = vi.fn().mockResolvedValue(undefined);

    render(
      <StartRunView
        selectedMachine={MACHINE_WITH_MISSING_SECRET}
        instances={[]}
        mermaidDiagram={"stateDiagram-v2\n  [*] --> gather_input"}
        simplifiedGraph={SAMPLE_GRAPH}
        onBackHome={vi.fn()}
        onViewRuns={vi.fn()}
        onShareWorkflow={vi.fn()}
        onSecretsUpdated={onSecretsUpdated}
        onStartRun={onStartRun}
      />,
    );

    expect(screen.getByText("1 required")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Start run" })).toBeDisabled();

    // Save required secret
    const secretInput = screen.getByPlaceholderText("Set OPENAI_API_KEY…");
    fireEvent.change(secretInput, { target: { value: "sk-test-123" } });
    fireEvent.click(screen.getByRole("button", { name: "Save" }));
    await waitFor(() => {
      expect(setSecretSpy).toHaveBeenCalledWith("chat_harness", "OPENAI_API_KEY", "sk-test-123");
      expect(onSecretsUpdated).toHaveBeenCalled();
    });

    // Inline workflow diagram switches Summary -> Detailed
    expect(screen.getByText(/Workflow diagram/i)).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "Detailed" }));
    expect(screen.getByRole("button", { name: "Zoom in" })).toBeInTheDocument();
  });

  it("collapses Secrets disclosure when all secrets are configured and enables Start run", () => {
    render(
      <StartRunView
        selectedMachine={MACHINE_ALL_SECRETS_SET}
        instances={[]}
        mermaidDiagram={"stateDiagram-v2\n  [*] --> gather_input"}
        simplifiedGraph={SAMPLE_GRAPH}
        onBackHome={vi.fn()}
        onViewRuns={vi.fn()}
        onShareWorkflow={vi.fn()}
        onSecretsUpdated={vi.fn()}
        onStartRun={vi.fn()}
      />,
    );

    expect(screen.getByText("✓ Secrets (1/1 set)")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Start run" })).toBeEnabled();
  });
});

describe("TypedSchemaForm", () => {
  it("maps str, int, bool, enum (2-5 buttons & 6+ select), and list[enum] checkboxes", () => {
    const onSubmit = vi.fn();
    render(
      <TypedSchemaForm
        schema={{
          type: "object",
          required: ["tag"],
          properties: {
            tag: { type: "string" },
            retries: { type: "integer", default: 2 },
            auto_rollback: { type: "boolean", default: true },
            env: { type: "string", enum: ["dev", "staging", "prod"], default: "staging" },
            region: {
              type: "string",
              enum: ["iad", "sjc", "fra", "sin", "nrt", "lhr"],
              default: "iad",
            },
            checks: { type: "array", items: { type: "string", enum: ["clippy", "tests", "fmt"] } },
          },
        }}
        submitLabel="Approve & deploy"
        onSubmit={onSubmit}
      />,
    );

    // 6+ enum renders as <select>
    const regionSelect = screen.getByLabelText("Region") as HTMLSelectElement;
    expect(regionSelect.tagName).toBe("SELECT");
    fireEvent.change(regionSelect, { target: { value: "fra" } });

    // 2-5 enum renders as buttons
    fireEvent.click(screen.getByRole("button", { name: "prod" }));

    // list[enum] renders as checkboxes
    fireEvent.click(screen.getByLabelText("clippy"));
    fireEvent.click(screen.getByLabelText("tests"));

    // Required validation blocks empty submit
    fireEvent.click(screen.getByRole("button", { name: "Approve & deploy" }));
    expect(screen.getByText("Tag is required.")).toBeInTheDocument();
    expect(onSubmit).not.toHaveBeenCalled();

    // Fill required field and submit
    fireEvent.change(screen.getByLabelText(/Tag \*/), { target: { value: "v0.5.0" } });
    fireEvent.click(screen.getByRole("button", { name: "Approve & deploy" }));

    expect(onSubmit).toHaveBeenCalledWith({
      tag: "v0.5.0",
      retries: 2,
      auto_rollback: true,
      env: "prod",
      region: "fra",
      checks: ["clippy", "tests"],
    });
  });
});

describe("ActiveRunView", () => {
  const baseProps = {
    machine: MACHINE_ALL_SECRETS_SET,
    traces: [] as TraceRecord[],
    stateStore: createLayeredStateStore(),
    submittingEvent: null,
    errorMessage: null,
    onDismissError: vi.fn(),
    onSendEvent: vi.fn().mockResolvedValue(undefined),
    onCancelRun: vi.fn().mockResolvedValue(undefined),
    onUploadFile: vi.fn().mockResolvedValue({ blob_id: "b1", filename: "a.txt", bytes: 1 }),
    onOpenInspect: vi.fn(),
    onBackToWorkflow: vi.fn(),
    onShareInstance: vi.fn(),
  };

  it("renders Layer 1 conversation with You/Agent labels (hiding raw signatures) and secondary action dialog", () => {
    const snap = makeSnapshot({
      context: {
        model: "gpt-6-luna",
        messages: [
          { role: "user", text: "Explain chaos", call_id: null, raw: null },
          {
            role: "assistant",
            text: "Small changes amplify quickly.",
            raw: {
              role: "assistant",
              parts: [
                { thought: { text: "", signature: "SECRET_OPAQUE_BASE64_SIG_99999999" } },
                { text: { text: "Small changes amplify quickly." } },
              ],
            },
          },
        ],
      },
    });

    render(<ActiveRunView {...baseProps} snapshot={snap} />);
    expect(screen.getByText("You")).toBeInTheDocument();
    expect(screen.getByText("Agent")).toBeInTheDocument();
    expect(screen.getByText("Explain chaos")).toBeInTheDocument();
    expect(screen.getByText("Small changes amplify quickly.")).toBeInTheDocument();
    expect(screen.queryByText(/SECRET_OPAQUE_BASE64_SIG/)).not.toBeInTheDocument();

    // Secondary event with payload schema opens modal
    fireEvent.click(screen.getByRole("button", { name: /Cancel release…/i }));
    expect(screen.getByText("CANCEL_RELEASE")).toBeInTheDocument();
  });

  it("renders timer countdown banner when parked on next_wake_at_epoch_ms", () => {
    const snap = makeSnapshot({
      status: "waiting",
      next_wake_at_epoch_ms: Date.now() + 95_000,
    });
    render(<ActiveRunView {...baseProps} snapshot={snap} />);
    expect(screen.getByText(/Resumes in/i)).toBeInTheDocument();
    expect(screen.getByText("timer")).toBeInTheDocument();
  });

  it("renders rose Failed card (never green) when completed in error final state", () => {
    const snap = makeSnapshot({
      status: "completed",
      done: true,
      active_states: ["failed"],
      context: { error: "ApiKeyEnvNotFound: OPENAI_API_KEY" },
    });
    render(<ActiveRunView {...baseProps} snapshot={snap} />);
    expect(screen.getByText(/Failed in/i)).toBeInTheDocument();
    expect(screen.queryByText(/Finished in/i)).not.toBeInTheDocument();
    expect(screen.getByText(/ApiKeyEnvNotFound: OPENAI_API_KEY/)).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Start another run" })).toBeInTheDocument();
  });

  it("renders completed output card and live active card with Cancel run", () => {
    const { rerender } = render(
      <ActiveRunView
        {...baseProps}
        snapshot={makeSnapshot({
          status: "completed",
          done: true,
          active_states: ["done"],
          output: { release_url: "https://starness.dev" },
        })}
      />,
    );
    expect(screen.getByText(/Finished in/i)).toBeInTheDocument();
    expect(screen.getByText("https://starness.dev")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Copy output" })).toBeInTheDocument();

    rerender(
      <ActiveRunView
        {...baseProps}
        snapshot={makeSnapshot({ status: "active", active_states: ["thinking"] })}
      />,
    );
    expect(screen.getByRole("button", { name: "Cancel run" })).toBeInTheDocument();
  });
});

describe("InspectorPanel", () => {
  it("displays run usage totals, per-module driver metadata, and scrubbed expanded traces", () => {
    const traces: TraceRecord[] = [
      { seq: 1, kind: "started", states: ["gather_input"], timestamp_ms: 1000 },
      {
        seq: 2,
        kind: "service_finished",
        src: "__starness_builtin_http__",
        state: "fetch_commits",
        input: { method: "get", url: "https://api.github.com" },
        output: { status: 200 },
        duration_ms: 184,
      },
      {
        seq: 3,
        kind: "service_finished",
        src: "__starness_builtin_exec__",
        state: "run_tests",
        output: { exit_code: 0 },
        duration_ms: 420,
      },
      {
        seq: 4,
        kind: "service_finished",
        src: "__starness_builtin_llm__",
        state: "thinking",
        duration_ms: 1200,
        output: {
          model: "gpt-6-luna",
          text: "Hello",
          signature: "SUPER_LONG_OPAQUE_BASE64_SIGNATURE_STRING_1234567890",
          usage: {
            input_tokens: 24,
            output_tokens: 6,
            total_tokens: 30,
            cost_usd: 0.00001,
          },
        },
      },
    ];

    render(
      <InspectorPanel
        open
        initialTab="activity"
        onClose={vi.fn()}
        snapshot={makeSnapshot()}
        traces={traces}
        mermaidDiagram={"stateDiagram-v2\n  [*] --> gather_input"}
        simplifiedGraph={SAMPLE_GRAPH}
      />,
    );

    // Run total tokens + cost pill
    expect(screen.getByText(/30 tok · \$0\.00001/)).toBeInTheDocument();
    // Driver badges & metadata
    expect(screen.getByText("@starness/llm")).toBeInTheDocument();
    expect(screen.getByText("@starness/http")).toBeInTheDocument();
    expect(screen.getByText("GET · 200")).toBeInTheDocument();
    expect(screen.getByText("@starness/exec")).toBeInTheDocument();
    expect(screen.getByText("exit 0")).toBeInTheDocument();

    // Expand LLM trace -> shows usage bar & scrubs opaque signature
    fireEvent.click(screen.getByRole("button", { name: /thinking/i }));
    expect(screen.getByText("gpt-6-luna")).toBeInTheDocument();
    expect(screen.getByText("in: 24")).toBeInTheDocument();
    expect(screen.getByText("out: 6")).toBeInTheDocument();
    expect(screen.getByText(/<opaque:52B>/)).toBeInTheDocument();
    expect(screen.queryByText(/SUPER_LONG_OPAQUE_BASE64/)).not.toBeInTheDocument();
  });
});

describe("ShareModal", () => {
  it("switches between For Human direct link and For Agent self-contained prompt with llms.txt", () => {
    render(
      <ShareModal
        open
        onClose={vi.fn()}
        machine={MACHINE_ALL_SECRETS_SET}
        instance={makeSnapshot({ id: "inst-share-1" })}
      />,
    );

    expect(screen.getByText("Share run")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Copy link" })).toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "For Agent" }));
    expect(screen.getByText(/https:\/\/starness\.dev\/llms\.txt/)).toBeInTheDocument();
    expect(screen.getByRole("button", { name: "Copy agent prompt" })).toBeInTheDocument();
  });
});
