// What the orchestration panel and its Backlog and Deliveries sections share.
import { useEffect, useState, type ReactNode } from "react";

import { cn } from "../../lib/cn";
import type { OrchestrationOp } from "../../lib/unifiedSupervisor";

import { tr } from "../../mail/app/i18n/language";
export const FOCUS = "focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring";
export const HEADING = "text-xs font-medium uppercase tracking-wide text-muted-foreground";

export type Save = (operation: OrchestrationOp) => void;

/** The hub's refusal of a change, kept beside what it was about; `id` is null for a section setting. */
export type Refusal = { readonly section: "backlog" | "deliveries" | "modes"; readonly id: string | null; readonly message: string };

export function Disclosure({ title, touch, children }: { title: string; touch: boolean; children: ReactNode }) {
  return (
    <details className="rounded-xl border border-border bg-card px-3">
      <summary className={cn("cursor-pointer font-semibold text-foreground", FOCUS, touch ? "py-3" : "py-2")}>{title}</summary>
      <div className="flex flex-col gap-2 pb-3">{children}</div>
    </details>
  );
}

/** A positive whole number, or empty for no limit unless `required`. Saved on submit. */
export function NumberSetting({
  label,
  value,
  disabled,
  control,
  button,
  required = false,
  onSave,
}: {
  label: string;
  value: number | null;
  disabled: boolean;
  control: string;
  button: string;
  required?: boolean;
  onSave: (value: number | null) => void;
}) {
  const [draft, setDraft] = useState(value === null ? "" : String(value));
  useEffect(() => setDraft(value === null ? "" : String(value)), [value]);
  const next = draft.trim() === "" ? null : Number(draft);
  const valid = next === null ? !required : Number.isSafeInteger(next) && next > 0;
  return (
    <form
      className="flex flex-wrap items-center gap-2 text-foreground"
      onSubmit={(event) => {
        event.preventDefault();
        if (valid) onSave(next);
      }}
    >
      <label className="flex min-w-0 flex-1 flex-wrap items-center justify-between gap-2">
        <span className="break-words">{label}</span>
        <input
          className={cn(control, "w-28")}
          inputMode="numeric"
          placeholder={required ? undefined : tr("No limit", "제한 없음")}
          aria-invalid={!valid}
          value={draft}
          onChange={(event) => setDraft(event.target.value)}
        />
      </label>
      <button type="submit" aria-label={tr(`Save ${label}`, `${label} 저장`)} disabled={disabled || !valid || next === value} className={button}>
        {tr("Save", "저장")}
      </button>
    </form>
  );
}
