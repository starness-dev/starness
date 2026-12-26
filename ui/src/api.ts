import type { Spec } from "@json-render/core";

export type InstanceStatus = "active" | "waiting" | "completed" | "failed" | "cancelled";

export interface JsonSchemaProperty {
  type?: string | string[];
  enum?: unknown[];
  description?: string;
  default?: unknown;
  items?: JsonSchemaProperty;
  properties?: Record<string, JsonSchemaProperty>;
  required?: string[];
  anyOf?: JsonSchemaProperty[];
  additionalProperties?: boolean | JsonSchemaProperty;
}

export interface JsonSchema {
  type?: string;
  properties?: Record<string, JsonSchemaProperty>;
  required?: string[];
  description?: string;
}

export interface AcceptedEventSchema {
  name: string;
  payload_schema?: JsonSchema;
  description?: string;
}

export type DiagramNodeKind =
  | "acp"
  | "llm"
  | "decide"
  | "exec"
  | "http"
  | "mcp"
  | "human"
  | "outcome"
  | "stopped"
  | "step";

export interface SimplifiedNode {
  id: string;
  label: string;
  kind: DiagramNodeKind;
  role_label: string;
  description?: string | null;
  parallel_group?: string | null;
  parallel_label?: string | null;
  is_initial: boolean;
  is_final: boolean;
  rank: number;
  lane: number;
}

export interface SimplifiedEdge {
  from: string;
  to: string;
  label?: string | null;
  is_loop_back: boolean;
  is_human: boolean;
}

export interface ParallelGroupBox {
  id: string;
  label: string;
  member_ids: string[];
  rank: number;
  min_lane: number;
  max_lane: number;
}

export interface DiagramStats {
  raw_nodes: number;
  raw_edges: number;
  simplified_nodes: number;
  simplified_edges: number;
}

export interface SimplifiedGraph {
  workflow_id: string;
  title: string;
  description?: string | null;
  nodes: SimplifiedNode[];
  edges: SimplifiedEdge[];
  parallel_groups: ParallelGroupBox[];
  stats: DiagramStats;
}

export interface MachineSecretStatus {
  name: string;
  optional: boolean;
  configured: boolean;
}

export interface MachineSummary {
  id: string;
  description: string | null;
  initial: string;
  completable: boolean;
  default_context: Record<string, unknown>;
  input_schema?: JsonSchema | null;
  context_schema?: JsonSchema | null;
  secrets?: MachineSecretStatus[];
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
  active_state_descriptions?: Record<string, string>;
  next_wake_at_epoch_ms?: number | null;
  history: Record<string, string>;
  context: Record<string, unknown>;
  output: unknown;
  error: string | null;
  created_at_ms: number;
  updated_at_ms: number;
  allowed_events?: string[];
  accepted_events?: AcceptedEventSchema[];
  has_ui_view?: boolean;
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

export class ApiError extends Error {
  readonly status: number;
  readonly body: unknown;
  constructor(status: number, message: string, body?: unknown) {
    super(message);
    this.name = "ApiError";
    this.status = status;
    this.body = body;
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
    let parsed: unknown = undefined;
    let message = `${res.status} ${res.statusText}`;
    if (text) {
      try {
        parsed = JSON.parse(text);
        if (parsed && typeof parsed === "object" && "error" in parsed && typeof (parsed as Record<string, unknown>).error === "string") {
          message = (parsed as Record<string, string>).error;
        } else {
          message = `${res.status} ${res.statusText}: ${text}`;
        }
      } catch {
        message = `${res.status} ${res.statusText}: ${text}`;
      }
    }
    throw new ApiError(res.status, message, parsed);
  }
  return text ? (JSON.parse(text) as T) : ({} as T);
}

export async function listMachines(): Promise<MachineSummary[]> {
  const data = await fetchJson<{ statecharts?: MachineSummary[]; machines?: MachineSummary[] }>(
    "/statecharts",
  );
  return data.statecharts ?? data.machines ?? [];
}

export async function setMachineSecret(
  machineId: string,
  name: string,
  value: string,
): Promise<MachineSecretStatus[]> {
  const data = await fetchJson<{ ok: boolean; secrets: MachineSecretStatus[] }>(
    `/statecharts/${encodeURIComponent(machineId)}/secrets`,
    {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ name, value }),
    },
  );
  return data.secrets ?? [];
}

export async function getDiagram(machineId: string): Promise<string> {
  const res = await authFetch(`/statecharts/${encodeURIComponent(machineId)}/diagram`);
  if (!res.ok) return "";
  return res.text();
}

export async function getDiagramGraph(machineId: string): Promise<SimplifiedGraph | null> {
  const res = await authFetch(`/statecharts/${encodeURIComponent(machineId)}/diagram?format=graph`);
  if (!res.ok) return null;
  return (await res.json()) as SimplifiedGraph;
}

export async function listInstances(machineId: string): Promise<InstanceSnapshot[]> {
  const data = await fetchJson<{ instances: InstanceSnapshot[] }>(
    `/statecharts/${encodeURIComponent(machineId)}/instances`,
  );
  return data.instances ?? [];
}

export interface CreateInstanceOptions {
  id?: string;
  input?: Record<string, unknown>;
  context?: Record<string, unknown>;
}

export async function createInstance(
  machineId: string,
  options?: CreateInstanceOptions | Record<string, unknown>,
): Promise<InstanceSnapshot> {
  let body: Record<string, unknown> = {};
  if (options) {
    if ("id" in options || "input" in options || "context" in options) {
      const opts = options as CreateInstanceOptions;
      if (opts.id && opts.id.trim()) body.id = opts.id.trim();
      if (opts.input && Object.keys(opts.input).length > 0) body.input = opts.input;
      if (opts.context && Object.keys(opts.context).length > 0) body.context = opts.context;
    } else {
      body = { context: options };
    }
  }
  return fetchJson<InstanceSnapshot>(
    `/statecharts/${encodeURIComponent(machineId)}/instances`,
    {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify(body),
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
