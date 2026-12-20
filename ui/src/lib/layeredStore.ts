import {
  type StateModel,
  type StateStore,
  getByPath,
} from "@json-render/core";

function normalizePointer(path: string): string {
  const trimmed = path.trim();
  if (!trimmed || trimmed === "/") return "/";
  return trimmed.startsWith("/") ? trimmed : `/${trimmed}`;
}

function parsePointerSegments(path: string): string[] {
  const norm = normalizePointer(path);
  if (norm === "/") return [];
  return norm
    .slice(1)
    .split("/")
    .map((s) => s.replace(/~1/g, "/").replace(/~0/g, "~"));
}

function pointerRootKey(path: string): string {
  return parsePointerSegments(path)[0] ?? "";
}

function isSafeKey(key: string): boolean {
  return key !== "__proto__" && key !== "constructor" && key !== "prototype";
}

function immutableSetPointer(
  root: Record<string, unknown>,
  pointer: string,
  value: unknown,
): Record<string, unknown> {
  const segments = parsePointerSegments(pointer);
  if (segments.length === 0 || segments.some((s) => !isSafeKey(s))) {
    return root;
  }
  const cloneAt = (node: unknown, idx: number): unknown => {
    const key = segments[idx];
    const base =
      node && typeof node === "object" && !Array.isArray(node)
        ? { ...(node as Record<string, unknown>) }
        : {};
    if (idx === segments.length - 1) {
      base[key] = value;
      return base;
    }
    base[key] = cloneAt(base[key], idx + 1);
    return base;
  };
  return cloneAt(root, 0) as Record<string, unknown>;
}

function mergeDrafts(
  serverContext: StateModel,
  drafts: Map<string, unknown>,
): StateModel {
  let next: StateModel = { ...serverContext };
  for (const [ptr, val] of drafts.entries()) {
    if (ptr === "/") continue;
    next = immutableSetPointer(next, ptr, val) as StateModel;
  }
  return next;
}

export interface LayeredStateStore extends StateStore {
  /** Replaces read-only server context wholesale (pruning any keys deleted server-side). */
  setServerContext: (next: StateModel | null | undefined) => void;
  /** Writes an explicit client draft value at a JSON Pointer path. */
  setDraft: (path: string, value: unknown) => void;
  /** Clears all client drafts while keeping the current server context intact. */
  clearDrafts: () => void;
  /** Replaces server context and clears all client drafts (e.g. on instance switch). */
  reset: (nextServerContext: StateModel | null | undefined) => void;
  /** Returns the current read-only server context snapshot. */
  getServerContext: () => StateModel;
  /** Returns a copy of the explicit client draft pointer map. */
  getDraftPointers: () => Record<string, unknown>;
  /**
   * Builds a payload strictly from explicit client drafts (never diffing against serverContext).
   * - If `fields` is provided, includes only matching field names / JSON pointers.
   * - If `omitPaths` is provided, skips drafts matching those pointers or root keys.
   */
  getDraftPayload: (fields?: string[], omitPaths?: string[]) => Record<string, unknown>;
}

/**
 * Creates a `StateStore` that separates read-only `serverContext` from explicit `clientDrafts`.
 */
export function createLayeredStateStore(
  initialServerContext: StateModel = {},
): LayeredStateStore {
  let serverContext: StateModel = { ...initialServerContext };
  const draftPointers = new Map<string, unknown>();
  let mergedSnapshot: StateModel = { ...serverContext };
  const listeners = new Set<() => void>();

  const emit = () => {
    mergedSnapshot =
      draftPointers.size === 0 ? { ...serverContext } : mergeDrafts(serverContext, draftPointers);
    for (const listener of listeners) {
      listener();
    }
  };

  const setDraft = (path: string, value: unknown) => {
    const ptr = normalizePointer(path);
    if (ptr === "/") return;
    if (draftPointers.has(ptr) && draftPointers.get(ptr) === value) {
      return;
    }
    draftPointers.set(ptr, value);
    emit();
  };

  return {
    get: (path: string) => getByPath(mergedSnapshot, normalizePointer(path)),
    set: setDraft,
    setDraft,
    update: (updates: Record<string, unknown>) => {
      let changed = false;
      for (const [rawPath, val] of Object.entries(updates)) {
        const ptr = normalizePointer(rawPath);
        if (ptr === "/") continue;
        if (!draftPointers.has(ptr) || draftPointers.get(ptr) !== val) {
          draftPointers.set(ptr, val);
          changed = true;
        }
      }
      if (changed) {
        emit();
      }
    },
    setServerContext: (next: StateModel | null | undefined) => {
      serverContext = { ...(next ?? {}) };
      emit();
    },
    clearDrafts: () => {
      if (draftPointers.size === 0) return;
      draftPointers.clear();
      emit();
    },
    reset: (nextServerContext: StateModel | null | undefined) => {
      serverContext = { ...(nextServerContext ?? {}) };
      draftPointers.clear();
      emit();
    },
    getServerContext: () => serverContext,
    getDraftPointers: () => Object.fromEntries(draftPointers.entries()),
    getDraftPayload: (fields?: string[], omitPaths?: string[]) => {
      const omitNorm = new Set((omitPaths ?? []).map(normalizePointer));
      const omitRoots = new Set((omitPaths ?? []).map(pointerRootKey));
      const fieldFilter = Array.isArray(fields)
        ? new Set(fields.map(normalizePointer))
        : null;
      const fieldRoots = Array.isArray(fields)
        ? new Set(fields.map(pointerRootKey))
        : null;

      let out: Record<string, unknown> = {};
      for (const [ptr, val] of draftPointers.entries()) {
        const root = pointerRootKey(ptr);
        if (omitNorm.has(ptr) || omitRoots.has(root)) {
          continue;
        }
        if (fieldFilter !== null && fieldRoots !== null) {
          if (!fieldFilter.has(ptr) && !fieldRoots.has(root)) {
            continue;
          }
        }
        out = immutableSetPointer(out, ptr, val);
      }
      return out;
    },
    getSnapshot: () => mergedSnapshot,
    subscribe: (listener: () => void) => {
      listeners.add(listener);
      return () => {
        listeners.delete(listener);
      };
    },
  };
}
