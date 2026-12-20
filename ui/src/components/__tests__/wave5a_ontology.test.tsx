import "@testing-library/jest-dom/vitest";
import { afterEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { JSONUIProvider, Renderer } from "@json-render/react";
import { TooltipProvider } from "@/components/ui/tooltip";
import { starnessCatalog } from "../../catalog";
import { starnessRegistry } from "../../registry";
import { createLayeredStateStore } from "../../lib/layeredStore";
import { DiffReviewView, parseUnifiedDiff } from "../DiffReview";
import { MarkdownReviewView } from "../MarkdownReview";

if (typeof globalThis.ResizeObserver === "undefined") {
  globalThis.ResizeObserver = class ResizeObserver {
    observe() {}
    unobserve() {}
    disconnect() {}
  };
}

afterEach(() => {
  cleanup();
});

describe("LayeredStateStore", () => {
  it("prunes deleted server keys and never smuggles them as dirty client drafts", () => {
    const store = createLayeredStateStore({ keep: "yes", obsolete: "old" });
    store.setDraft("/note", "in progress");

    // Server removes `obsolete` and updates `keep`.
    store.setServerContext({ keep: "updated" });

    expect(store.get("/obsolete")).toBeUndefined();
    expect(store.get("/keep")).toBe("updated");
    expect(store.get("/note")).toBe("in progress");
    expect(store.getDraftPayload()).toEqual({ note: "in progress" });
    expect(store.getDraftPayload(["note"])).toEqual({ note: "in progress" });
    expect(store.getDraftPayload(["other"])).toEqual({});
    expect(store.getDraftPayload(undefined, ["/note"])).toEqual({});

    store.clearDrafts();
    expect(store.getDraftPayload()).toEqual({});
    expect(store.get("/note")).toBeUndefined();
  });

  it("resets serverContext and clears drafts on instance switch", () => {
    const store = createLayeredStateStore({ draft: "a" });
    store.setDraft("/draft", "edited");
    store.reset({ draft: "b" });
    expect(store.get("/draft")).toBe("b");
    expect(store.getDraftPayload()).toEqual({});
  });
});

describe("DiffReviewView explicit coordinates", () => {
  it("tracks oldLine and newLine independently and avoids duplicate attachment on repeated braces", async () => {
    const diff = `diff --git a/src/lib.rs b/src/lib.rs
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -10,6 +10,6 @@ fn demo() {
     if a {
-        old_one();
-    }
+        new_one();
+    }
     end();
 }`;
    const blocks = parseUnifiedDiff(diff);
    expect(blocks).toHaveLength(1);
    const delBrace = blocks[0].lines.find((l) => l.side === "old" && l.text === "-    }");
    const addBrace = blocks[0].lines.find((l) => l.side === "new" && l.text === "+    }");
    expect(delBrace?.oldLine).toBe(12);
    expect(delBrace?.newLine).toBeNull();
    expect(addBrace?.oldLine).toBeNull();
    expect(addBrace?.newLine).toBe(12);

    const repeatedDiff = `diff --git a/src/dup.rs b/src/dup.rs
--- a/src/dup.rs
+++ b/src/dup.rs
@@ -1,4 +1,4 @@
 fn a() {
 }
 fn b() {
 }`;
    const store = createLayeredStateStore({ draft_comments: [] });
    const dispatched: Array<Record<string, unknown>> = [];

    render(
      <TooltipProvider>
        <JSONUIProvider
          registry={starnessRegistry}
          store={store}
          handlers={{
            send_event: async (params: Record<string, unknown>) => {
              const fields = Array.isArray(params.fields) ? params.fields.map(String) : undefined;
              const omit = Array.isArray(params.omit_drafts)
                ? params.omit_drafts.map(String)
                : undefined;
              dispatched.push({
                event: params.event,
                payload: {
                  ...store.getDraftPayload(fields, omit),
                  ...(params.payload as Record<string, unknown>),
                },
              });
            },
          }}
        >
          <DiffReviewView
            props={{
              title: "Repeated Brace Review",
              diff: repeatedDiff,
              comments_path: "/draft_comments",
              approve_event: "APPROVE",
              revise_event: "REVISE",
            }}
          />
        </JSONUIProvider>
      </TooltipProvider>,
    );

    const braceLines = screen.getAllByText("}");
    expect(braceLines).toHaveLength(2);
    fireEvent.click(braceLines[1]);

    // Only one composer should open (for line 4, not both line 2 and line 4).
    const editors = screen.getAllByPlaceholderText("Write review comment...");
    expect(editors).toHaveLength(1);
    fireEvent.change(editors[0], { target: { value: "Second brace comment" } });
    fireEvent.click(screen.getByRole("button", { name: "Add Comment" }));

    expect(screen.getAllByText("Second brace comment")).toHaveLength(1);

    fireEvent.click(screen.getByRole("button", { name: /Request Changes/i }));
    await waitFor(() => {
      expect(dispatched).toHaveLength(1);
    });
    const sentPayload = dispatched[0].payload as Record<string, unknown>;
    expect(sentPayload).toHaveProperty("comments");
    expect(sentPayload).not.toHaveProperty("draft_comments");
    expect(sentPayload.comments).toEqual([
      expect.objectContaining({ file: "src/dup.rs", side: "context", line: 4 }),
    ]);
  });
});

describe("MarkdownReviewView overview anchor and payload hygiene", () => {
  it("anchors overview comments separately from line 1 and avoids duplicating comments/draft_comments", async () => {
    const store = createLayeredStateStore({ draft_comments: [] });
    const dispatched: Array<Record<string, unknown>> = [];

    render(
      <TooltipProvider>
        <JSONUIProvider
          registry={starnessRegistry}
          store={store}
          handlers={{
            send_event: async (params: Record<string, unknown>) => {
              const fields = Array.isArray(params.fields) ? params.fields.map(String) : undefined;
              const omit = Array.isArray(params.omit_drafts)
                ? params.omit_drafts.map(String)
                : undefined;
              dispatched.push({
                event: params.event,
                payload: {
                  ...store.getDraftPayload(fields, omit),
                  ...(params.payload as Record<string, unknown>),
                },
              });
            },
          }}
        >
          <MarkdownReviewView
            props={{
              title: "Plan Review",
              markdown: "# Title\nBody line",
              agent_notes: [{ heading: "*", note: "Top-level summary note" }],
              comments_path: "/draft_comments",
              approve_event: "APPROVE",
              revise_event: "REVISE",
            }}
          />
        </JSONUIProvider>
      </TooltipProvider>,
    );

    const overviewSection = screen.getByTestId("markdown-overview-section");
    expect(overviewSection).toHaveTextContent("Top-level summary note");

    fireEvent.click(screen.getByRole("button", { name: /Overview comment/i }));
    fireEvent.change(screen.getByPlaceholderText("Write overview feedback..."), {
      target: { value: "Overall scope looks too wide" },
    });
    fireEvent.click(screen.getByRole("button", { name: "Save Overview" }));

    expect(overviewSection).toHaveTextContent("Overall scope looks too wide");
    // Clicking line 1 must not show the overview comment inline.
    fireEvent.click(screen.getByText("Title"));
    expect(screen.getAllByText("Overall scope looks too wide")).toHaveLength(1);

    fireEvent.click(screen.getByRole("button", { name: /Request Changes/i }));
    await waitFor(() => {
      expect(dispatched).toHaveLength(1);
    });
    const sentPayload = dispatched[0].payload as Record<string, unknown>;
    expect(sentPayload).toHaveProperty("comments");
    expect(sentPayload).not.toHaveProperty("draft_comments");
    expect(sentPayload.comments).toEqual([
      expect.objectContaining({
        anchor: { kind: "overview" },
        comment: "Overall scope looks too wide",
      }),
    ]);
  });
});

describe("Confirm, Button fields scoping, and Select defaults", () => {
  it("renders Confirm widget and dispatches confirm_event and cancel_event", async () => {
    const store = createLayeredStateStore({});
    const sendSpy = vi.fn().mockResolvedValue(undefined);
    const spec = {
      root: "gate",
      elements: {
        gate: {
          type: "Confirm",
          props: {
            title: "Deploy to prod?",
            message: "This updates live traffic.",
            confirm_event: "CONFIRM_DEPLOY",
            cancel_event: "CANCEL_DEPLOY",
            confirm_label: "Ship it",
            cancel_label: "Abort",
            variant: "danger",
          },
        },
      },
    };

    render(
      <TooltipProvider>
        <JSONUIProvider
          registry={starnessRegistry}
          store={store}
          handlers={{ send_event: sendSpy }}
        >
          <Renderer spec={spec} registry={starnessRegistry} />
        </JSONUIProvider>
      </TooltipProvider>,
    );

    expect(screen.getByText("Deploy to prod?")).toBeInTheDocument();
    expect(screen.getByText("This updates live traffic.")).toBeInTheDocument();
    fireEvent.click(screen.getByRole("button", { name: "Abort" }));
    fireEvent.click(screen.getByRole("button", { name: "Ship it" }));
    await waitFor(() => {
      expect(sendSpy).toHaveBeenCalledWith(expect.objectContaining({ event: "CANCEL_DEPLOY" }));
      expect(sendSpy).toHaveBeenCalledWith(expect.objectContaining({ event: "CONFIRM_DEPLOY" }));
    });
  });

  it("commits Select default value cleanly and honors Button fields scoping", async () => {
    const store = createLayeredStateStore({});
    const dispatched: Array<Record<string, unknown>> = [];
    const spec = {
      root: "root",
      elements: {
        root: { type: "Stack", props: {}, children: ["env", "extra", "go"] },
        env: {
          type: "Select",
          props: {
            label: "Environment",
            bind: "/env",
            options: ["staging", "prod"],
          },
        },
        extra: {
          type: "TextInput",
          props: {
            label: "Scratch",
            bind: "/scratch",
          },
        },
        go: {
          type: "Button",
          props: {
            label: "Submit Env",
            event: "SUBMIT",
            fields: ["/env"],
          },
        },
      },
    };

    render(
      <TooltipProvider>
        <JSONUIProvider
          registry={starnessRegistry}
          store={store}
          handlers={{
            send_event: async (params: Record<string, unknown>) => {
              const fields = Array.isArray(params.fields) ? params.fields.map(String) : undefined;
              dispatched.push({
                event: params.event,
                payload: store.getDraftPayload(fields),
              });
            },
          }}
        >
          <Renderer spec={spec} registry={starnessRegistry} />
        </JSONUIProvider>
      </TooltipProvider>,
    );

    // Mounting Select must NOT pollute clientDrafts before user interaction.
    expect(store.getDraftPayload()).toEqual({});

    fireEvent.change(screen.getByRole("combobox"), { target: { value: "prod" } });
    expect(store.getDraftPayload()).toEqual({ env: "prod" });

    act(() => {
      store.setDraft("/scratch", "ignored by fields");
    });

    fireEvent.click(screen.getByRole("button", { name: "Submit Env" }));
    await waitFor(() => {
      expect(dispatched).toEqual([{ event: "SUBMIT", payload: { env: "prod" } }]);
    });

    // Nested array edits and exact pointer-prefix filtering.
    const arrStore = createLayeredStateStore({
      items: [{ name: "a" }, { name: "b" }],
    });
    arrStore.setDraft("/items/0/name", "x");
    expect(arrStore.get("/items")).toEqual([{ name: "x" }, { name: "b" }]);
    arrStore.setDraft("/form/email", "a@b.co");
    arrStore.setDraft("/form/secret", "shh");
    expect(arrStore.getDraftPayload(["/form/email"])).toEqual({
      form: { email: "a@b.co" },
    });
    expect(arrStore.getDraftPayload(undefined, ["/form/secret"])).toEqual({
      items: [{ name: "x" }],
      form: { email: "a@b.co" },
    });

    // Ensure catalog exposes Confirm and validates tightened schemas
    expect(starnessCatalog.componentNames).toContain("Confirm");
  });
});
