import * as PopoverPrimitive from "@radix-ui/react-popover";
import { Search, X } from "lucide-react";
import { useRef, useState } from "react";
import { cn } from "../../lib/cn";
import { floatingSurface } from "../../lib/surface";
import type { SidebarDensity } from "./SidebarWorktreeRow";

export type SidebarFilterProps = {
  readonly value: string;
  readonly onChange: (value: string) => void;
  readonly density?: SidebarDensity;
  readonly className?: string;
};

/** Session-only filter control; touch renders an inline bar, compact renders a magnifier trigger with a popover. */
export function SidebarFilter({ value, onChange, density = "compact", className }: SidebarFilterProps) {
  const [open, setOpen] = useState(false);
  const inputRef = useRef<HTMLInputElement | null>(null);

  if (density === "touch") {
    return (
      <div className={cn("shrink-0 px-4 pb-2 pt-0.5", className)}>
        <div className="flex h-11 items-center gap-2 rounded-lg bg-chat-surface-raised px-2.5 text-chat-foreground-tertiary focus-within:ring-1 focus-within:ring-ring">
          <Search aria-hidden="true" className="size-4 shrink-0" />
          <input
            type="search"
            value={value}
            placeholder="Filter worktrees"
            aria-label="Filter worktrees"
            className="h-full min-w-0 flex-1 bg-transparent text-base text-chat-foreground placeholder:text-chat-foreground-tertiary focus:outline-none"
            onChange={(event) => onChange(event.target.value)}
            onKeyDown={(event) => {
              if (event.key !== "Escape" || value === "") return;
              event.preventDefault();
              event.stopPropagation();
              onChange("");
            }}
          />
        </div>
      </div>
    );
  }

  const hasQuery = value.trim() !== "";
  return (
    <PopoverPrimitive.Root open={open} onOpenChange={setOpen} modal={false}>
      <PopoverPrimitive.Trigger asChild>
        <button
          type="button"
          data-testid="sidebar-filter-trigger"
          aria-label="Filter worktrees"
          title="Filter worktrees"
          className={cn(
            "no-drag relative inline-flex size-6 shrink-0 items-center justify-center rounded-md text-muted-foreground transition-colors",
            "hover:bg-accent hover:text-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
            (open || hasQuery) && "bg-accent text-foreground",
            className,
          )}
        >
          <Search aria-hidden="true" className="size-3.5" />
          {hasQuery ? (
            <span
              data-testid="sidebar-filter-active-dot"
              aria-hidden="true"
              className="absolute right-0.5 top-0.5 size-1.5 rounded-full bg-primary"
            />
          ) : null}
        </button>
      </PopoverPrimitive.Trigger>
      <PopoverPrimitive.Portal>
        <PopoverPrimitive.Content
          data-testid="sidebar-filter-popover"
          side="bottom"
          align="end"
          sideOffset={6}
          collisionPadding={8}
          onOpenAutoFocus={(event) => {
            event.preventDefault();
            inputRef.current?.focus();
            inputRef.current?.select();
          }}
          onEscapeKeyDown={(event) => {
            if (value !== "") {
              event.preventDefault();
              if (event.target !== inputRef.current) onChange("");
            }
          }}
          className={floatingSurface(
            "z-50 w-56 max-w-[calc(100vw-1rem)] rounded-lg p-1.5 focus-visible:outline-none",
          )}
        >
          <div className="flex h-7 items-center gap-1.5 rounded-md border border-input bg-background/60 px-2 focus-within:ring-1 focus-within:ring-ring">
            <Search aria-hidden="true" className="size-3.5 shrink-0 text-muted-foreground" />
            <input
              ref={inputRef}
              type="search"
              value={value}
              placeholder="Filter worktrees"
              aria-label="Filter worktrees"
              className="h-full min-w-0 flex-1 bg-transparent text-[12px] text-foreground placeholder:text-muted-foreground focus:outline-none [&::-webkit-search-cancel-button]:hidden"
              onChange={(event) => onChange(event.target.value)}
              onKeyDown={(event) => {
                if (event.key !== "Escape" || value === "") return;
                event.preventDefault();
                event.stopPropagation();
                onChange("");
              }}
            />
            {value !== "" ? (
              <button
                type="button"
                aria-label="Clear filter"
                title="Clear filter"
                onClick={() => {
                  onChange("");
                  inputRef.current?.focus();
                }}
                className="inline-flex size-4 shrink-0 items-center justify-center rounded text-muted-foreground transition-colors hover:bg-accent hover:text-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
              >
                <X aria-hidden="true" className="size-3" />
              </button>
            ) : null}
          </div>
        </PopoverPrimitive.Content>
      </PopoverPrimitive.Portal>
    </PopoverPrimitive.Root>
  );
}
