import * as PopoverPrimitive from "@radix-ui/react-popover";
import React, { useRef, useState } from "react";
import { createPortal } from "react-dom";
import { Check } from "lucide-react";
import { cn } from "../../../lib/cn";
import { chatDensityClasses, useChatDensity } from "../ChatDensityContext";
import { MobileSheet } from "../MobileSheet";

export interface ComposerPillOption {
  readonly value: string;
  readonly label: string;
  /** Said under the label in the menu. */
  readonly description?: string;
  /** Leads the menu row, and stands for the label in the trigger. */
  readonly icon?: React.ReactNode;
}

export interface ComposerPillSection {
  readonly testId: string;
  readonly label: string;
  readonly value: string | null;
  readonly options: readonly ComposerPillOption[];
  readonly onSelect: (value: string) => void;
  readonly inTrigger?: boolean;
  /** Drawn in place of the option list. */
  readonly content?: (close: () => void) => React.ReactNode;
  /** Its content needs no more than a menu's width. */
  readonly narrow?: boolean;
}

export interface ComposerControlPillProps {
  readonly testId: string;
  readonly label: string;
  readonly sections: readonly ComposerPillSection[];
  readonly icon?: React.ReactNode;
  /** The icon stands for the values too, which are then only said aloud. */
  readonly shrinks?: boolean;
  /** Said in the trigger while nothing is chosen; the label when absent. */
  readonly placeholder?: string;
  readonly badge?: boolean;
  /** Said aloud after the label when the trigger shows no value. */
  readonly valueText?: string;
  readonly disabled?: boolean;
  /** Given with `onOpenChange`, the owner opens and closes the menu. */
  readonly open?: boolean;
  readonly onOpenChange?: (open: boolean) => void;
  readonly align?: "start" | "end";
  readonly children?: React.ReactNode;
}

/**
 * One composer setting group as a pill. It stands in for the native selects the composer used to
 * draw: a select cannot take the chat styling, and on desktop its OS menu would paint over the
 * native terminal surface. The desktop popover is drawn at the document root, since the composer's
 * footer scrolls and would cut it off, and is marked `data-native-terminal-yield="off"` so the
 * terminal under it keeps drawing; on mobile the same content opens in a bottom sheet, drawn at the
 * app root because the masked control row around the pill clips everything inside it, fixed or not.
 */
export function ComposerControlPill({
  testId,
  label,
  sections,
  icon,
  badge = false,
  shrinks = false,
  placeholder,
  valueText,
  disabled = false,
  align = "start",
  open: controlledOpen,
  onOpenChange,
  children,
}: ComposerControlPillProps) {
  const density = useChatDensity();
  const desktop = density === "desktop";
  const dc = chatDensityClasses(density);
  const [ownOpen, setOwnOpen] = useState(false);
  const open = controlledOpen ?? ownOpen;
  const setOpen = onOpenChange ?? setOwnOpen;
  const [sheetHost, setSheetHost] = useState<Element | null>(null);
  const panelRef = useRef<HTMLDivElement | null>(null);
  const triggerRef = useRef<HTMLButtonElement | null>(null);
  const shown = sections.filter((section) => section.inTrigger !== false && section.value !== null);
  const summary =
    valueText ??
    shown
      .map((section) => section.options.find((option) => option.value === section.value)?.label ?? section.value)
      .join(" · ");

  const focusPanel = () => {
    const panel = panelRef.current;
    const target =
      panel?.querySelector<HTMLElement>('[data-model-row][aria-pressed="true"], [role="option"][aria-selected="true"]') ??
      panel?.querySelector<HTMLElement>("input") ??
      panel?.querySelector<HTMLElement>('[role="slider"]') ??
      panel?.querySelector<HTMLElement>('[role="option"], button');
    target?.focus();
  };

  const onPanelKeyDown = (event: React.KeyboardEvent<HTMLDivElement>) => {
    if (event.defaultPrevented) return;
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
          role={section.content ? "group" : "listbox"}
          aria-label={section.label}
          data-testid={section.inTrigger === false ? section.testId : `${section.testId}-menu`}
          data-value={section.value ?? ""}
          className="flex flex-col"
        >
          {section.content?.(() => setOpen(false))}
          {sections.length > 1 && !section.content && (
            <span className="px-2.5 pb-1 pt-1.5 text-[11px] font-medium uppercase tracking-wide text-chat-foreground-tertiary">
              {section.label}
            </span>
          )}
          {!section.content && section.options.map((option) => {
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
                  setOpen(false);
                }}
                className={cn(
                  "flex items-center justify-between gap-3 rounded-xl px-2.5 text-left text-chat-foreground aria-selected:bg-chat-foreground/10 transition-colors hover:bg-chat-surface-hover focus-visible:bg-chat-surface-hover focus-visible:outline-none",
                  dc.optionRow,
                )}
              >
                {option.icon}
                {option.description ? (
                  <span className="min-w-0 flex-1 py-2">
                    <span className="block font-medium">{option.label}</span>
                    <span className="block text-xs text-chat-foreground-secondary">{option.description}</span>
                  </span>
                ) : (
                  <span className="min-w-0 flex-1 truncate">{option.label}</span>
                )}
                {selected && <Check aria-hidden="true" className="size-4 shrink-0" />}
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

  const trigger = (
    <button
      ref={triggerRef}
      type="button"
      data-testid={testId}
      aria-haspopup="dialog"
      aria-expanded={open}
      aria-label={summary ? `${label}: ${summary}` : label}
      title={label}
      disabled={disabled}
      onClick={(event) => {
        if (desktop) return;
        setSheetHost(event.currentTarget.closest(".remote-app-root"));
        setOpen(!open);
      }}
      className={cn(
        "relative flex min-w-0 items-center gap-1 whitespace-nowrap transition-colors disabled:cursor-not-allowed disabled:opacity-50 focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
        dc.pill,
        open && "bg-chat-surface-hover text-chat-foreground",
      )}
    >
      {icon}
      {shown.map((section, index) => {
        const chosen = section.options.find((option) => option.value === section.value);
        return (
        <React.Fragment key={section.testId}>
          {index > 0 && <span aria-hidden="true" className="text-chat-foreground-tertiary">·</span>}
          <span
            data-testid={section.testId}
            data-value={section.value ?? ""}
            className={cn("min-w-0 truncate", !chosen?.icon && "text-chat-foreground")}
          >
            {chosen?.icon ?? chosen?.label ?? section.value}
          </span>
        </React.Fragment>
        );
      })}
      {shown.length === 0 && (icon === undefined || placeholder !== undefined) && <span className="min-w-0 truncate text-chat-foreground">{placeholder ?? label}</span>}
      {badge && (
        <span
          data-testid={`${testId}-badge`}
          aria-hidden="true"
          className="absolute right-0.5 top-0.5 size-1.5 rounded-full bg-chat-primary"
        />
      )}
    </button>
  );

  if (!desktop) {
    return (
      <div className={cn("relative flex min-w-0", !shrinks && "shrink-0")}>
        {trigger}
        {sheetHost ? createPortal(sheet, sheetHost) : sheet}
      </div>
    );
  }
  return (
    <PopoverPrimitive.Root open={open} onOpenChange={setOpen} modal={false}>
      <div className={cn("relative flex min-w-0", !shrinks && "shrink-0")}>
        <PopoverPrimitive.Trigger asChild>{trigger}</PopoverPrimitive.Trigger>
      </div>
      <PopoverPrimitive.Portal>
        <PopoverPrimitive.Content
          aria-label={label}
          side="top"
          align={align}
          sideOffset={6}
          collisionPadding={8}
          collisionBoundary={triggerRef.current?.closest('[data-testid="mobile-chat-workspace"]') ?? undefined}
          onOpenAutoFocus={(event) => {
            event.preventDefault();
            focusPanel();
          }}
          data-testid={`${testId}-popover`}
          data-slot="popover-popup"
          data-native-terminal-yield="off"
          className={cn(
            "z-50 flex max-h-[min(30rem,var(--radix-popover-content-available-height))] flex-col overflow-y-auto rounded-2xl border border-chat-border bg-chat-surface-raised p-1 shadow-lg scrollbar-sleek focus:outline-none",
            sections.some((section) => section.content && !section.narrow)
              ? "w-[min(27rem,var(--radix-popover-content-available-width))]"
              : "min-w-48 max-w-[min(24rem,var(--radix-popover-content-available-width))]",
          )}
        >
          {body}
        </PopoverPrimitive.Content>
      </PopoverPrimitive.Portal>
    </PopoverPrimitive.Root>
  );
}
