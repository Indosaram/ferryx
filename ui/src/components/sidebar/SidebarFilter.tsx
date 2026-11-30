import { Search } from "lucide-react";
import { cn } from "../../lib/cn";
import { Input } from "../ui/input";
import type { SidebarDensity } from "./SidebarWorktreeRow";

export type SidebarFilterProps = {
  readonly value: string;
  readonly onChange: (value: string) => void;
  readonly density?: SidebarDensity;
};

/** Session-only filter box; Escape clears a non-empty query without leaking the key further. */
export function SidebarFilter({ value, onChange, density = "compact" }: SidebarFilterProps) {
  if (density === "touch") {
    return (
      <div className="shrink-0 px-4 pb-2 pt-0.5">
        <div className="flex h-9 items-center gap-2 rounded-[10px] bg-chat-surface-raised px-2.5 text-chat-foreground-tertiary focus-within:ring-1 focus-within:ring-ring">
          <Search aria-hidden="true" className="size-4 shrink-0" />
          <input
            type="search"
            value={value}
            placeholder="Filter worktrees"
            aria-label="Filter worktrees"
            className="h-full min-w-0 flex-1 bg-transparent text-[15px] text-chat-foreground placeholder:text-chat-foreground-tertiary focus:outline-none"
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
  return (
    <div className="shrink-0 px-2 pt-1">
      <Input
        type="search"
        value={value}
        placeholder="Filter worktrees"
        aria-label="Filter worktrees"
        className={cn("h-7 text-[12px] md:text-[12px]")}
        onChange={(event) => onChange(event.target.value)}
        onKeyDown={(event) => {
          if (event.key !== "Escape" || value === "") return;
          event.preventDefault();
          event.stopPropagation();
          onChange("");
        }}
      />
    </div>
  );
}
