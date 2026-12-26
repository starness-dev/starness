import type { JsonSchemaProperty } from "../api";

const ACRONYMS = new Set(["pr", "sql", "rag", "llm", "acp", "mcp", "api", "http", "id", "url"]);

/** Formats `release_approval` -> `Release Approval` */
export function humanizeTitle(raw: string): string {
  const leaf = raw.split(".").pop() ?? raw;
  return leaf
    .split(/[_-]+/)
    .filter(Boolean)
    .map((part) => {
      const lower = part.toLowerCase();
      if (ACRONYMS.has(lower)) return lower.toUpperCase();
      return lower.charAt(0).toUpperCase() + lower.slice(1);
    })
    .join(" ");
}

/** Formats `APPROVE_RELEASE` -> `Approve release` */
export function humanizeEvent(raw: string): string {
  const words = raw
    .split(/[_-]+/)
    .filter(Boolean)
    .map((w) => w.toLowerCase());
  if (words.length === 0) return raw;
  return words
    .map((w, idx) => {
      if (ACRONYMS.has(w)) return w.toUpperCase();
      return idx === 0 ? w.charAt(0).toUpperCase() + w.slice(1) : w;
    })
    .join(" ");
}

/** Formats `draft_summary` -> `Draft summary` */
export function humanizeField(raw: string): string {
  return humanizeEvent(raw);
}

/** Short Starlark-aligned type hint for a JSON Schema property */
export function formatSchemaType(prop: JsonSchemaProperty | undefined): string {
  if (!prop) return "any";
  if (Array.isArray(prop.enum) && prop.enum.length > 0) return "enum";
  if (Array.isArray(prop.type)) {
    const nonNull = prop.type.filter((t) => t !== "null");
    const base = mapJsonType(nonNull[0]);
    return prop.type.includes("null") ? `${base} | None` : base;
  }
  if (prop.type === "array") {
    const item = prop.items ? formatSchemaType(prop.items) : "any";
    return `list[${item}]`;
  }
  return mapJsonType(prop.type);
}

function mapJsonType(t: string | undefined): string {
  switch (t) {
    case "string":
      return "str";
    case "integer":
      return "int";
    case "number":
      return "float";
    case "boolean":
      return "bool";
    case "object":
      return "dict";
    case "array":
      return "list";
    default:
      return "any";
  }
}

export function formatDurationMs(ms: number | undefined | null): string {
  if (ms == null || Number.isNaN(ms) || ms < 0) return "";
  if (ms < 1000) return `${Math.round(ms)}ms`;
  if (ms < 60_000) return `${(ms / 1000).toFixed(ms < 10_000 ? 2 : 1)}s`;
  const mins = Math.floor(ms / 60_000);
  const secs = Math.round((ms % 60_000) / 1000);
  return `${mins}m ${secs}s`;
}

export function formatClockTime(epochMs: number | undefined): string {
  if (!epochMs) return "";
  try {
    return new Date(epochMs).toLocaleTimeString([], {
      hour12: false,
      hour: "2-digit",
      minute: "2-digit",
      second: "2-digit",
    });
  } catch {
    return "";
  }
}

export function isDangerEvent(eventName: string): boolean {
  const upper = eventName.toUpperCase();
  return (
    upper.includes("ABORT") ||
    upper.includes("CANCEL") ||
    upper.includes("DELETE") ||
    upper.includes("REJECT") ||
    upper.includes("KILL")
  );
}
