import React, { useEffect, useState } from "react";
import type { JsonSchema, JsonSchemaProperty } from "../api";
import { formatSchemaType, humanizeField } from "../lib/format";

export interface TypedSchemaFormProps {
  schema?: JsonSchema | null;
  defaults?: Record<string, unknown>;
  submitLabel: string;
  submittingLabel?: string;
  submitting?: boolean;
  submitDisabled?: boolean;
  showInstanceIdField?: boolean;
  instanceId?: string;
  onInstanceIdChange?: (value: string) => void;
  extraContent?: React.ReactNode;
  secondaryActions?: React.ReactNode;
  onSubmit: (values: Record<string, unknown>) => void | Promise<void>;
}

function resolveBaseType(prop: JsonSchemaProperty): string {
  if (Array.isArray(prop.enum) && prop.enum.length > 0) return "enum";
  if (Array.isArray(prop.type)) {
    return prop.type.find((t) => t !== "null") ?? "string";
  }
  return prop.type ?? "string";
}

function initialValuesForSchema(
  schema: JsonSchema | null | undefined,
  defaults?: Record<string, unknown>,
): Record<string, unknown> {
  const out: Record<string, unknown> = {};
  const props = schema?.properties ?? {};
  for (const [key, prop] of Object.entries(props)) {
    if (defaults && key in defaults && defaults[key] !== undefined) {
      out[key] = defaults[key];
      continue;
    }
    if (prop.default !== undefined) {
      out[key] = prop.default;
      continue;
    }
    const base = resolveBaseType(prop);
    if (base === "boolean") out[key] = false;
    else if (base === "enum" && prop.enum && prop.enum.length > 0) out[key] = prop.enum[0];
    else if (base === "array" && Array.isArray(prop.items?.enum)) out[key] = [];
    else out[key] = "";
  }
  return out;
}

export function SpinnerIcon({ className = "h-3.5 w-3.5" }: { className?: string }) {
  return (
    <svg
      className={`animate-spin ${className}`}
      viewBox="0 0 24 24"
      fill="none"
      aria-hidden="true"
    >
      <circle
        cx="12"
        cy="12"
        r="9"
        stroke="currentColor"
        strokeWidth="2.5"
        strokeOpacity="0.25"
      />
      <path
        d="M12 3a9 9 0 0 1 9 9"
        stroke="currentColor"
        strokeWidth="2.5"
        strokeLinecap="round"
      />
    </svg>
  );
}

export function TypedSchemaForm({
  schema,
  defaults,
  submitLabel,
  submittingLabel = "Sending…",
  submitting = false,
  submitDisabled = false,
  showInstanceIdField = false,
  instanceId = "",
  onInstanceIdChange,
  extraContent,
  secondaryActions,
  onSubmit,
}: TypedSchemaFormProps) {
  const props = schema?.properties ?? {};
  const requiredSet = new Set(schema?.required ?? []);
  const entries = Object.entries(props);

  const [values, setValues] = useState<Record<string, unknown>>(() =>
    initialValuesForSchema(schema, defaults),
  );
  const [errors, setErrors] = useState<Record<string, string>>({});
  const [rawJson, setRawJson] = useState("");
  const [rawJsonError, setRawJsonError] = useState<string | null>(null);
  const isUntypedEvent = !showInstanceIdField && entries.length === 0;

  // Re-initialize when schema keys change
  const schemaKey = entries.map(([k]) => k).join(",");
  useEffect(() => {
    setValues(initialValuesForSchema(schema, defaults));
    setErrors({});
  }, [schemaKey]);

  const setField = (key: string, val: unknown) => {
    setValues((prev) => ({ ...prev, [key]: val }));
    setErrors((prev) => {
      if (!(key in prev)) return prev;
      const next = { ...prev };
      delete next[key];
      return next;
    });
  };

  const handleSubmit = (e: React.FormEvent) => {
    e.preventDefault();
    if (submitting || submitDisabled) return;
    if (isUntypedEvent) {
      const trimmed = rawJson.trim();
      if (!trimmed) {
        setRawJsonError(null);
        void onSubmit({});
        return;
      }
      try {
        const obj = JSON.parse(trimmed);
        if (!obj || typeof obj !== "object" || Array.isArray(obj)) {
          setRawJsonError("Payload must be a JSON object.");
          return;
        }
        setRawJsonError(null);
        void onSubmit(obj as Record<string, unknown>);
      } catch {
        setRawJsonError("Must be valid JSON (e.g. {\"text\": \"hello\"}).");
      }
      return;
    }

    const nextErrors: Record<string, string> = {};
    const parsed: Record<string, unknown> = {};

    for (const [key, prop] of entries) {
      const raw = values[key];
      const base = resolveBaseType(prop);
      const isReq = requiredSet.has(key);

      if (base === "boolean") {
        parsed[key] = Boolean(raw);
        continue;
      }

      if (raw === "" || raw === undefined || raw === null) {
        if (isReq) {
          nextErrors[key] = `${humanizeField(key)} is required.`;
        }
        continue;
      }

      if (base === "integer") {
        const num = Number(raw);
        if (!Number.isInteger(num)) {
          nextErrors[key] = "Must be a whole integer.";
        } else {
          parsed[key] = num;
        }
      } else if (base === "number") {
        const num = Number(raw);
        if (Number.isNaN(num)) {
          nextErrors[key] = "Must be a valid number.";
        } else {
          parsed[key] = num;
        }
      } else if (base === "array" || base === "object") {
        if (typeof raw === "string") {
          try {
            parsed[key] = JSON.parse(raw);
          } catch {
            nextErrors[key] = `Must be valid JSON ${base}.`;
          }
        } else {
          parsed[key] = raw;
        }
      } else {
        parsed[key] = raw;
      }
    }

    if (Object.keys(nextErrors).length > 0) {
      setErrors(nextErrors);
      return;
    }
    void onSubmit(parsed);
  };

  return (
    <form onSubmit={handleSubmit} className="flex flex-col gap-4" noValidate>
      {entries.map(([key, prop]) => {
        const base = resolveBaseType(prop);
        const isReq = requiredSet.has(key);
        const typeHint = formatSchemaType(prop);
        const err = errors[key];
        const fieldId = `field-${key}`;

        if (base === "boolean") {
          const checked = Boolean(values[key]);
          return (
            <div
              key={key}
              className={`flex min-h-[44px] items-center justify-between rounded-xl border bg-[#070d1c] px-3.5 py-2.5 transition-opacity ${
                submitting ? "pointer-events-none opacity-55" : "border-sky-300/15"
              }`}
            >
              <div className="flex flex-col gap-0.5">
                <label
                  htmlFor={fieldId}
                  className="text-sm font-medium text-slate-200 cursor-pointer"
                >
                  {humanizeField(key)}
                </label>
                <span className="font-mono text-[11px] text-slate-400">
                  {key}: {typeHint}
                </span>
              </div>
              <button
                id={fieldId}
                type="button"
                role="switch"
                aria-checked={checked}
                disabled={submitting}
                onClick={() => setField(key, !checked)}
                className={`starness-btn relative inline-flex h-6 w-11 shrink-0 cursor-pointer items-center rounded-full transition-colors ${
                  checked ? "bg-[#38bdf8]" : "bg-slate-700"
                }`}
              >
                <span
                  className={`inline-block h-4.5 w-4.5 rounded-full bg-[#030712] transition-transform ${
                    checked ? "translate-x-5.5" : "translate-x-1"
                  }`}
                />
              </button>
            </div>
          );
        }

        if (base === "enum" && Array.isArray(prop.enum)) {
          const current = values[key];
          return (
            <fieldset
              key={key}
              disabled={submitting}
              className={`flex flex-col gap-2 transition-opacity ${
                submitting ? "opacity-55" : ""
              }`}
            >
              <div className="flex items-center justify-between">
                <legend className="text-xs font-medium text-slate-200">
                  {humanizeField(key)}
                  {isReq ? " *" : ""}
                </legend>
                <span className="font-mono text-[11px] text-slate-400">
                  {key}: {typeHint}
                </span>
              </div>
              {prop.enum.length >= 6 ? (
                <select
                  id={fieldId}
                  aria-label={humanizeField(key)}
                  value={String(current ?? "")}
                  onChange={(e) => setField(key, e.target.value)}
                  className="starness-input min-h-[44px] w-full rounded-xl border border-sky-300/20 bg-[#070d1c] px-3 py-2 font-mono text-sm text-slate-100"
                >
                  {prop.enum.map((opt) => {
                    const optStr = String(opt);
                    return (
                      <option key={optStr} value={optStr}>
                        {optStr}
                      </option>
                    );
                  })}
                </select>
              ) : (
                <div className="grid grid-cols-2 gap-2 sm:flex sm:flex-wrap sm:gap-2">
                  {prop.enum.map((opt) => {
                    const optStr = String(opt);
                    const active = String(current) === optStr;
                    return (
                      <button
                        key={optStr}
                        type="button"
                        onClick={() => setField(key, opt)}
                        className={`starness-btn flex min-h-[44px] items-center justify-center rounded-xl border px-3.5 font-mono text-xs transition-colors sm:min-h-[38px] ${
                          active
                            ? "border-[#38bdf8] bg-sky-400/15 font-semibold text-slate-50"
                            : "border-sky-300/15 bg-[#070d1c] text-slate-400 hover:border-sky-300/30 hover:text-slate-200"
                        }`}
                      >
                        {optStr}
                      </button>
                    );
                  })}
                </div>
              )}
              {err && <p className="text-xs text-rose-300">{err}</p>}
            </fieldset>
          );
        }

        if (base === "array" && Array.isArray(prop.items?.enum) && prop.items.enum.length > 0) {
          const selected = Array.isArray(values[key]) ? (values[key] as unknown[]) : [];
          return (
            <fieldset
              key={key}
              disabled={submitting}
              className={`flex flex-col gap-2 transition-opacity ${
                submitting ? "opacity-55" : ""
              }`}
            >
              <div className="flex items-center justify-between">
                <legend className="text-xs font-medium text-slate-200">
                  {humanizeField(key)}
                  {isReq ? " *" : ""}
                </legend>
                <span className="font-mono text-[11px] text-slate-400">
                  {key}: {typeHint}
                </span>
              </div>
              <div className="flex flex-wrap gap-2">
                {prop.items.enum.map((opt) => {
                  const optStr = String(opt);
                  const checked = selected.some((v) => String(v) === optStr);
                  return (
                    <label
                      key={optStr}
                      className={`inline-flex min-h-[38px] cursor-pointer items-center gap-2 rounded-xl border px-3 font-mono text-xs transition-colors ${
                        checked
                          ? "border-[#38bdf8] bg-sky-400/15 text-slate-50"
                          : "border-sky-300/15 bg-[#070d1c] text-slate-300 hover:border-sky-300/30"
                      }`}
                    >
                      <input
                        type="checkbox"
                        checked={checked}
                        onChange={() => {
                          const next = checked
                            ? selected.filter((v) => String(v) !== optStr)
                            : [...selected, opt];
                          setField(key, next);
                        }}
                        className="accent-[#38bdf8]"
                      />
                      <span>{optStr}</span>
                    </label>
                  );
                })}
              </div>
              {err && <p className="text-xs text-rose-300">{err}</p>}
            </fieldset>
          );
        }

        const isMultiline =
          base === "array" ||
          base === "object" ||
          key.includes("feedback") ||
          key.includes("reason") ||
          key.includes("notes") ||
          key.includes("prompt") ||
          key.includes("body");

        const displayVal =
          typeof values[key] === "string"
            ? (values[key] as string)
            : values[key] === undefined || values[key] === null
              ? ""
              : base === "array" || base === "object"
                ? JSON.stringify(values[key], null, 2)
                : String(values[key]);

        return (
          <div
            key={key}
            className={`flex flex-col gap-1.5 transition-opacity ${
              submitting ? "opacity-55" : ""
            }`}
          >
            <div className="flex items-center justify-between">
              <label
                htmlFor={fieldId}
                className={`text-xs font-medium ${err ? "text-rose-300" : "text-slate-200"}`}
              >
                {humanizeField(key)}
                {isReq ? " *" : ""}
              </label>
              <span className="font-mono text-[11px] text-slate-400">
                {key}: {typeHint}
              </span>
            </div>
            {isMultiline ? (
              <textarea
                id={fieldId}
                rows={3}
                disabled={submitting}
                value={displayVal}
                placeholder={prop.description ?? ""}
                onChange={(e) => setField(key, e.target.value)}
                className={`starness-input w-full rounded-xl border bg-[#070d1c] px-3 py-2.5 font-mono text-sm text-slate-100 placeholder:text-slate-500 ${
                  err ? "border-rose-400 text-rose-100" : "border-sky-300/20"
                }`}
              />
            ) : (
              <input
                id={fieldId}
                type={base === "integer" || base === "number" ? "number" : "text"}
                step={base === "number" ? "any" : undefined}
                disabled={submitting}
                value={displayVal}
                placeholder={prop.description ?? ""}
                onChange={(e) => setField(key, e.target.value)}
                className={`starness-input min-h-[44px] w-full rounded-xl border bg-[#070d1c] px-3 py-2 font-mono text-sm text-slate-100 placeholder:text-slate-500 ${
                  err ? "border-rose-400 text-rose-100" : "border-sky-300/20"
                }`}
              />
            )}
            {err && <p className="text-xs text-rose-300">{err}</p>}
          </div>
        );
      })}

      {isUntypedEvent && (
        <div className="flex flex-col gap-1.5">
          <div className="flex items-center justify-between">
            <label htmlFor="field-raw-payload" className="text-xs font-medium text-slate-300">
              Event payload (optional JSON)
            </label>
            <span className="font-mono text-[11px] text-slate-400">untyped event</span>
          </div>
          <textarea
            id="field-raw-payload"
            rows={2}
            disabled={submitting}
            value={rawJson}
            placeholder='{"text": "Hello"}'
            onChange={(e) => {
              setRawJson(e.target.value);
              setRawJsonError(null);
            }}
            className={`starness-input w-full rounded-xl border bg-[#070d1c] px-3 py-2 font-mono text-sm text-slate-100 placeholder:text-slate-500 ${
              rawJsonError ? "border-rose-400 text-rose-100" : "border-sky-300/15"
            }`}
          />
          {rawJsonError && <p className="text-xs text-rose-300">{rawJsonError}</p>}
        </div>
      )}

      {showInstanceIdField && onInstanceIdChange && (
        <div
          className={`flex flex-col gap-1.5 transition-opacity ${
            submitting ? "opacity-55" : ""
          }`}
        >
          <div className="flex items-center justify-between">
            <label htmlFor="field-instance-id" className="text-xs font-medium text-slate-300">
              Instance ID (optional)
            </label>
            <span className="font-mono text-[11px] text-slate-400">id: str</span>
          </div>
          <input
            id="field-instance-id"
            type="text"
            disabled={submitting}
            value={instanceId}
            placeholder="Auto-generated if left blank"
            onChange={(e) => onInstanceIdChange(e.target.value)}
            className="starness-input min-h-[44px] w-full rounded-xl border border-sky-300/15 bg-[#070d1c] px-3 py-2 font-mono text-sm text-slate-100 placeholder:text-slate-400"
          />
        </div>
      )}

      {extraContent}

      <div className="flex flex-col-reverse gap-2.5 border-t border-sky-300/10 pt-3.5 sm:flex-row sm:items-center sm:justify-between">
        <div className="flex flex-wrap items-center gap-2">{secondaryActions}</div>
        <button
          type="submit"
          disabled={submitting || submitDisabled}
          className="starness-btn inline-flex min-h-[44px] w-full cursor-pointer items-center justify-center gap-2 rounded-xl bg-[#38bdf8] px-5 text-sm font-semibold text-[#030712] transition-opacity hover:bg-sky-300 disabled:cursor-not-allowed disabled:opacity-45 sm:min-h-[40px] sm:w-auto"
        >
          {submitting && <SpinnerIcon className="h-4 w-4 text-[#030712]" />}
          <span>{submitting ? submittingLabel : submitLabel}</span>
        </button>
      </div>
    </form>
  );
}
