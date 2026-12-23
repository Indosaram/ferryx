import React, { useCallback, useEffect, useId, useRef, useState } from "react";
import { createPortal } from "react-dom";
import { Check, ChevronDown } from "lucide-react";
import { cn } from "../../../lib/cn";
import { chatDensityClasses, useChatDensity } from "../ChatDensityContext";
import { MobileSheet } from "../MobileSheet";

export interface ComposerPillOption {
  readonly value: string;
  readonly label: string;
}

export type ComposerPillTone = "danger" | "warning" | null;

export interface ComposerPillSection {
  readonly testId: string;
  readonly label: string;
  readonly value: string | null;
  readonly options: readonly ComposerPillOption[];
  readonly onSelect: (value: string) => void;
  readonly inTrigger?: boolean;
  readonly muted?: boolean;
  readonly tone?: ComposerPillTone;
}

export interface ComposerControlPillProps {
  readonly testId: string;
  readonly label: string;
  readonly sections: readonly ComposerPillSection[];
  readonly icon?: React.ReactNode;
  readonly badge?: boolean;
  readonly align?: "start" | "end";
  readonly children?: React.ReactNode;
}

const TONE_CLASS: Record<Exclude<ComposerPillTone, null>, string> = {
  danger: "text-chat-danger",
  warning: "text-status-warning",
};

/**
 * One composer setting group as a pill. It stands in for the native selects the composer used to
 * draw: a select cannot take the chat styling, and on desktop its OS menu would paint over the
 * native terminal surface. The desktop popover is marked `data-native-terminal-yield="off"` so the
 * terminal under it keeps drawing; on mobile the same content opens in a bottom sheet, drawn at the
 * app root because the masked control row around the pill clips everything inside it, fixed or not.
 */
export function ComposerControlPill({
  testId,
  label,
  sections,
  icon,
  badge = false,
  align = "start",
  children,
}: ComposerControlPillProps) {
  const density = useChatDensity();
  const desktop = density === "desktop";
  const dc = chatDensityClasses(density);
  const [open, setOpen] = useState(false);
  const [sheetHost, setSheetHost] = useState<Element | null>(null);
  const rootRef = useRef<HTMLDivElement | null>(null);
  const panelRef = useRef<HTMLDivElement | null>(null);
  const triggerRef = useRef<HTMLButtonElement | null>(null);
  const panelId = `${useId()}-panel`;
  const shown = sections.filter((section) => section.inTrigger !== false && section.value !== null);
  const summary = shown
    .map((section) => section.options.find((option) => option.value === section.value)?.label ?? section.value)
    .join(" · ");

  const close = useCallback((refocus: boolean) => {
    setOpen(false);
    if (refocus) triggerRef.current?.focus();
  }, []);

  useEffect(() => {
    if (!open || !desktop) return;
    const onPointerDown = (event: PointerEvent) => {
      if (rootRef.current && !rootRef.current.contains(event.target as Node)) close(false);
    };
    document.addEventListener("pointerdown", onPointerDown);
    const target =
      panelRef.current?.querySelector<HTMLElement>('[role="option"][aria-selected="true"]') ??
      panelRef.current?.querySelector<HTMLElement>('[role="option"], button, input');
    target?.focus();
    return () => document.removeEventListener("pointerdown", onPointerDown);
  }, [close, desktop, open]);

  const onPanelKeyDown = (event: React.KeyboardEvent<HTMLDivElement>) => {
    if (event.key === "Escape") {
      event.preventDefault();
      event.stopPropagation();
      close(true);
      return;
    }
    if (event.key !== "ArrowDown" && event.key !== "ArrowUp") return;
    const items = Array.from(panelRef.current?.querySelectorAll<HTMLElement>('[role="option"]') ?? []);
    if (items.length === 0) return;
    event.preventDefault();
    const at = items.indexOf(document.activeElement as HTMLElement);
    const next = event.key === "ArrowDown" ? (at + 1) % items.length : (at - 1 + items.length) % items.length;
    items[next]?.focus();
  };

  const body = (
    <div ref={panelRef} onKeyDown={onPanelKeyDown} className="flex flex-col gap-2">
      {sections.map((section) => (
        <div
          key={section.testId}
          role="listbox"
          aria-label={section.label}
          data-testid={section.inTrigger === false ? section.testId : `${section.testId}-menu`}
          data-value={section.value ?? ""}
          className="flex flex-col"
        >
          {sections.length > 1 && (
            <span className="px-2.5 pb-1 pt-1.5 text-[11px] font-medium uppercase tracking-wide text-chat-foreground-tertiary">
              {section.label}
            </span>
          )}
          {section.options.map((option) => {
            const selected = option.value === section.value;
            return (
              <button
                key={option.value}
                type="button"
                role="option"
                aria-selected={selected}
                data-testid={`${section.testId}-option-${option.value}`}
                onClick={() => {
                  section.onSelect(option.value);
                  close(desktop);
                }}
                className={cn(
                  "flex items-center justify-between gap-3 rounded-lg px-2.5 text-left text-chat-foreground transition-colors hover:bg-chat-surface-hover focus-visible:bg-chat-surface-hover focus-visible:outline-none",
                  dc.optionRow,
                )}
              >
                <span className="truncate">{option.label}</span>
                {selected && <Check aria-hidden="true" className="size-3.5 shrink-0 text-chat-primary" />}
              </button>
            );
          })}
        </div>
      ))}
      {children}
    </div>
  );

  const sheet = desktop ? null : (
    <MobileSheet open={open} onOpenChange={setOpen} title={label} ariaLabel={label} testId={`${testId}-sheet`}>
      {open ? body : null}
    </MobileSheet>
  );

  return (
    <div ref={rootRef} className="relative flex min-w-0 shrink-0">
      <button
        ref={triggerRef}
        type="button"
        data-testid={testId}
        aria-haspopup={desktop ? "dialog" : "true"}
        aria-expanded={open}
        aria-controls={open && desktop ? panelId : undefined}
        aria-label={summary ? `${label}: ${summary}` : label}
        title={label}
        onClick={(event) => {
          setSheetHost(event.currentTarget.closest(".remote-app-root"));
          setOpen((prev) => !prev);
        }}
        className={cn(
          "relative flex min-w-0 items-center gap-1 whitespace-nowrap transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
          dc.pill,
          open && "bg-chat-surface-hover text-chat-foreground",
        )}
      >
        {icon}
        {shown.map((section, index) => (
          <React.Fragment key={section.testId}>
            {index > 0 && <span aria-hidden="true" className="text-chat-foreground-tertiary">·</span>}
            <span
              data-testid={section.testId}
              data-value={section.value ?? ""}
              className={cn(
                "min-w-0 truncate",
                section.muted && "text-chat-foreground-secondary",
                section.tone ? TONE_CLASS[section.tone] : null,
              )}
            >
              {section.options.find((option) => option.value === section.value)?.label ?? section.value}
            </span>
          </React.Fragment>
        ))}
        {shown.length === 0 && icon === undefined && <span className="text-chat-foreground-secondary">{label}</span>}
        <ChevronDown aria-hidden="true" className="size-3 shrink-0 text-chat-foreground-tertiary" />
        {badge && (
          <span
            data-testid={`${testId}-badge`}
            aria-hidden="true"
            className="absolute right-0.5 top-0.5 size-1.5 rounded-full bg-chat-primary"
          />
        )}
      </button>
      {desktop && open && (
        <div
          id={panelId}
          role="group"
          aria-label={label}
          data-testid={`${testId}-popover`}
          data-slot="popover-popup"
          data-native-terminal-yield="off"
          className={cn(
            "absolute bottom-full z-30 mb-1.5 flex max-h-80 min-w-48 flex-col overflow-y-auto rounded-xl border border-chat-border bg-chat-surface-raised p-1 shadow-lg scrollbar-sleek",
            align === "end" ? "right-0" : "left-0",
          )}
        >
          {body}
        </div>
      )}
      {sheetHost ? createPortal(sheet, sheetHost) : sheet}
    </div>
  );
}
