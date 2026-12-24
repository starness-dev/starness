import type { Spec } from "@json-render/core";

export type InstanceStatus = "active" | "waiting" | "completed" | "failed" | "cancelled";

export interface MachineSummary {
  id: string;
  description: string | null;
  initial: string;
  completable: boolean;
  default_context: Record<string, unknown>;
  instance_counts: Record<string, number>;
  states_with_ui?: string[];
  initial_ui?: Spec | null;
  initial_allowed_events?: string[];
}

export interface InstanceSnapshot {
  machine: string;
  id: string;
  status: InstanceStatus;
  done: boolean;
  active_states: string[];
  history: Record<string, string>;
  context: Record<string, unknown>;
  output: unknown;
  error: string | null;
  created_at_ms: number;
  updated_at_ms: number;
  allowed_events?: string[];
  ui?: Spec | null;
}

export interface TraceRecord {
  seq: number;
  timestamp_ms?: number;
  kind: string;
  [key: string]: unknown;
}

export interface UploadedFile {
  blob_id: string;
  sha256: string;
  name: string;
  mime: string;
  size: number;
  path?: string;
}

const AUTH_TOKEN_STORAGE_KEY = "starness_serve_token";

export class UnauthorizedError extends Error {
  readonly status = 401;
  constructor(message = "Authentication required") {
    super(message);
    this.name = "UnauthorizedError";
  }
}

export function getAuthToken(): string | null {
  try {
    const raw = sessionStorage.getItem(AUTH_TOKEN_STORAGE_KEY);
    return raw && raw.trim() ? raw.trim() : null;
  } catch {
    return null;
  }
}

export function setAuthToken(token: string): void {
  const trimmed = token.trim();
  try {
    if (trimmed) {
      sessionStorage.setItem(AUTH_TOKEN_STORAGE_KEY, trimmed);
    } else {
      sessionStorage.removeItem(AUTH_TOKEN_STORAGE_KEY);
    }
  } catch {
    // Ignore storage unavailability in restricted browsing contexts
  }
}

export function clearAuthToken(): void {
  try {
    sessionStorage.removeItem(AUTH_TOKEN_STORAGE_KEY);
  } catch {
    // Ignore storage unavailability
  }
}

function withAuthHeaders(headers?: HeadersInit): Headers {
  const merged = new Headers(headers);
  const token = getAuthToken();
  if (token && !merged.has("authorization")) {
    merged.set("Authorization", `Bearer ${token}`);
  }
  return merged;
}

async function authFetch(url: string, init?: RequestInit): Promise<Response> {
  const res = await fetch(url, {
    ...init,
    headers: withAuthHeaders(init?.headers),
  });
  if (res.status === 401) {
    const text = await res.text().catch(() => "");
    throw new UnauthorizedError(text || "401 Unauthorized");
  }
  return res;
}

async function fetchJson<T>(url: string, init?: RequestInit): Promise<T> {
  const res = await authFetch(url, init);
  const text = await res.text();
  if (!res.ok) {
    throw new Error(`${res.status} ${res.statusText}: ${text}`);
  }
  return text ? (JSON.parse(text) as T) : ({} as T);
}

export async function listMachines(): Promise<MachineSummary[]> {
  const data = await fetchJson<{ statecharts?: MachineSummary[]; machines?: MachineSummary[] }>(
    "/statecharts",
  );
  return data.statecharts ?? data.machines ?? [];
}

export async function getDiagram(machineId: string): Promise<string> {
  const res = await authFetch(`/statecharts/${encodeURIComponent(machineId)}/diagram`);
  if (!res.ok) return "";
  return res.text();
}

export async function listInstances(machineId: string): Promise<InstanceSnapshot[]> {
  const data = await fetchJson<{ instances: InstanceSnapshot[] }>(
    `/statecharts/${encodeURIComponent(machineId)}/instances`,
  );
  return data.instances ?? [];
}

export async function createInstance(
  machineId: string,
  context?: Record<string, unknown>,
): Promise<InstanceSnapshot> {
  return fetchJson<InstanceSnapshot>(
    `/statecharts/${encodeURIComponent(machineId)}/instances`,
    {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify(context ? { context } : {}),
    },
  );
}

export async function getInstance(
  machineId: string,
  instanceId: string,
): Promise<InstanceSnapshot> {
  return fetchJson<InstanceSnapshot>(
    `/statecharts/${encodeURIComponent(machineId)}/instances/${encodeURIComponent(instanceId)}`,
  );
}

export async function sendEvent(
  machineId: string,
  instanceId: string,
  eventType: string,
  payload?: Record<string, unknown>,
): Promise<InstanceSnapshot> {
  const body = { type: eventType, ...(payload ?? {}) };
  return fetchJson<InstanceSnapshot>(
    `/statecharts/${encodeURIComponent(machineId)}/instances/${encodeURIComponent(instanceId)}/events`,
    {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify(body),
    },
  );
}

export async function cancelInstance(
  machineId: string,
  instanceId: string,
): Promise<void> {
  await fetchJson(
    `/statecharts/${encodeURIComponent(machineId)}/instances/${encodeURIComponent(instanceId)}`,
    { method: "DELETE" },
  );
}

export async function uploadInstanceFile(
  machineId: string,
  instanceId: string,
  file: Blob,
  filename: string,
  mime?: string,
): Promise<UploadedFile> {
  const headers: Record<string, string> = {
    "x-filename": encodeURIComponent(filename || "upload.bin"),
  };
  const ct = mime || file.type;
  if (ct) {
    headers["content-type"] = ct;
  }
  return fetchJson<UploadedFile>(
    `/statecharts/${encodeURIComponent(machineId)}/instances/${encodeURIComponent(instanceId)}/files`,
    {
      method: "POST",
      headers,
      body: file,
    },
  );
}

/** Downloads a stored instance attachment using bearer auth and returns a temporary Blob URL. */
export async function downloadInstanceFile(
  machineId: string,
  instanceId: string,
  blobId: string,
): Promise<{ blob: Blob; filename: string | null }> {
  const res = await authFetch(
    `/statecharts/${encodeURIComponent(machineId)}/instances/${encodeURIComponent(instanceId)}/files/${encodeURIComponent(blobId)}`,
  );
  if (res.status === 401) {
    throw new UnauthorizedError();
  }
  if (!res.ok) {
    const body = await res.text();
    throw new Error(`${res.status} ${res.statusText}: ${body}`);
  }
  const cd = res.headers.get("content-disposition") ?? "";
  const extMatch = /filename\*=UTF-8''([^;]+)/i.exec(cd);
  const basicMatch = /filename="([^"]+)"/i.exec(cd);
  let filename: string | null = null;
  if (extMatch) {
    try {
      filename = decodeURIComponent(extMatch[1]);
    } catch {
      filename = extMatch[1];
    }
  } else if (basicMatch) {
    filename = basicMatch[1];
  }
  return { blob: await res.blob(), filename };
}

export function subscribeInstanceTrace(
  machineId: string,
  instanceId: string,
  onRecord: (rec: TraceRecord) => void,
  onUnauthorized?: () => void,
): () => void {
  const url = `/statecharts/${encodeURIComponent(machineId)}/instances/${encodeURIComponent(instanceId)}/trace`;
  const token = getAuthToken();

  if (!token) {
    const es = new EventSource(url);
    es.onmessage = (ev) => {
      try {
        const parsed = JSON.parse(ev.data) as TraceRecord;
        onRecord(parsed);
      } catch {
        // Ignore malformed SSE frames
      }
    };
    return () => es.close();
  }

  const controller = new AbortController();
  void (async () => {
    let lastEventId = "";
    let attempt = 0;
    const maxAttempts = 5;
    while (!controller.signal.aborted) {
      try {
        const headers: Record<string, string> = {
          Accept: "text/event-stream",
          Authorization: `Bearer ${token}`,
        };
        if (lastEventId) {
          headers["Last-Event-ID"] = lastEventId;
        }
        const res = await fetch(url, {
          headers,
          signal: controller.signal,
        });
        if (res.status === 401) {
          onUnauthorized?.();
          return;
        }
        if (!res.ok || !res.body) {
          return;
        }
        attempt = 0;
        const reader = res.body.getReader();
        const decoder = new TextDecoder();
        let buffer = "";
        const processLine = (line: string) => {
          if (line.startsWith("id:")) {
            const idVal = line.slice(3).trim();
            if (idVal) lastEventId = idVal;
          } else if (line.startsWith("data:")) {
            const raw = line.slice(5).trimStart();
            if (!raw) return;
            try {
              onRecord(JSON.parse(raw) as TraceRecord);
            } catch {
              // Ignore malformed SSE frames
            }
          }
        };
        while (true) {
          const { done, value } = await reader.read();
          if (done) break;
          buffer += decoder.decode(value, { stream: true });
          let newlineIdx: number;
          while ((newlineIdx = buffer.indexOf("\n")) !== -1) {
            const line = buffer.slice(0, newlineIdx).replace(/\r$/, "");
            buffer = buffer.slice(newlineIdx + 1);
            processLine(line);
          }
        }
        buffer += decoder.decode();
        if (buffer.trim().length > 0) {
          for (const tail of buffer.split(/\r?\n/)) {
            processLine(tail);
          }
        }
        if (controller.signal.aborted) return;
        return;
      } catch {
        if (controller.signal.aborted) return;
        attempt += 1;
        if (attempt >= maxAttempts) return;
        await new Promise((resolve) => setTimeout(resolve, Math.min(2000, 150 * 2 ** attempt)));
      }
    }
  })();

  return () => controller.abort();
}
