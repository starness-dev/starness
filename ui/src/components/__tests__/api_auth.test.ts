import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import {
  UnauthorizedError,
  clearAuthToken,
  downloadInstanceFile,
  getAuthToken,
  listMachines,
  setAuthToken,
  subscribeInstanceTrace,
} from "../../api";

describe("api auth token handling", () => {
  beforeEach(() => {
    sessionStorage.clear();
    vi.restoreAllMocks();
  });

  afterEach(() => {
    sessionStorage.clear();
  });

  it("persists token in sessionStorage and attaches Bearer header on fetch", async () => {
    expect(getAuthToken()).toBeNull();
    setAuthToken("  tok-abc-123  ");
    expect(getAuthToken()).toBe("tok-abc-123");

    const fetchSpy = vi.spyOn(globalThis, "fetch").mockResolvedValue(
      new Response(JSON.stringify({ machines: [] }), {
        status: 200,
        headers: { "content-type": "application/json" },
      }),
    );

    await listMachines();
    expect(fetchSpy).toHaveBeenCalledTimes(1);
    const [, init] = fetchSpy.mock.calls[0];
    const headers = new Headers(init?.headers);
    expect(headers.get("authorization")).toBe("Bearer tok-abc-123");

    clearAuthToken();
    expect(getAuthToken()).toBeNull();
  });

  it("throws UnauthorizedError on HTTP 401 responses", async () => {
    vi.spyOn(globalThis, "fetch").mockResolvedValue(
      new Response(JSON.stringify({ error: "missing Authorization header" }), {
        status: 401,
        statusText: "Unauthorized",
      }),
    );

    await expect(listMachines()).rejects.toBeInstanceOf(UnauthorizedError);
  });

  it("streams SSE via authenticated fetch when token is set without query strings", async () => {
    setAuthToken("sse-secret-tok");

    const encoder = new TextEncoder();
    const stream = new ReadableStream<Uint8Array>({
      start(controller) {
        controller.enqueue(encoder.encode('id: 1\ndata: {"seq":1,"kind":"started"}\n\n'));
        controller.enqueue(encoder.encode('id: 2\ndata: {"seq":2,"kind":"stopped"}\n'));
        controller.close();
      },
    });

    const fetchSpy = vi.spyOn(globalThis, "fetch").mockResolvedValue(
      new Response(stream, {
        status: 200,
        headers: { "content-type": "text/event-stream" },
      }),
    );

    const records: Array<{ seq: number; kind: string }> = [];
    const done = new Promise<void>((resolve) => {
      subscribeInstanceTrace("chat", "inst-1", (rec) => {
        records.push({ seq: rec.seq, kind: rec.kind });
        if (records.length === 2) resolve();
      });
    });

    await done;
    expect(records).toEqual([
      { seq: 1, kind: "started" },
      { seq: 2, kind: "stopped" },
    ]);

    const [url, init] = fetchSpy.mock.calls[0];
    expect(String(url)).not.toContain("sse-secret-tok");
    expect(String(url)).not.toContain("token=");
    const headers = new Headers(init?.headers);
    expect(headers.get("authorization")).toBe("Bearer sse-secret-tok");
  });

  it("invokes onUnauthorized when authenticated SSE stream returns 401", async () => {
    setAuthToken("bad-tok");
    vi.spyOn(globalThis, "fetch").mockResolvedValue(new Response("", { status: 401 }));

    const onUnauthorized = vi.fn();
    subscribeInstanceTrace("chat", "inst-1", () => {}, onUnauthorized);

    await vi.waitFor(() => {
      expect(onUnauthorized).toHaveBeenCalledTimes(1);
    });
  });

  it("downloads instance files with bearer auth and decodes RFC 5987 filename*", async () => {
    setAuthToken("dl-secret-tok");
    const fetchSpy = vi.spyOn(globalThis, "fetch").mockResolvedValue(
      new Response("hello world", {
        status: 200,
        headers: {
          "content-type": "text/plain",
          "content-disposition": `attachment; filename="fallback.txt"; filename*=UTF-8''report%20%231.txt`,
        },
      }),
    );

    const { blob, filename } = await downloadInstanceFile("docs", "i1", "b1");
    expect(filename).toBe("report #1.txt");
    expect(await blob.text()).toBe("hello world");

    const [, init] = fetchSpy.mock.calls[0];
    const headers = new Headers(init?.headers);
    expect(headers.get("authorization")).toBe("Bearer dl-secret-tok");
  });
});
