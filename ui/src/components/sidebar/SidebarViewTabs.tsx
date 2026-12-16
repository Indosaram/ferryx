import { cn } from "../../lib/cn";
import { SegmentedControl } from "../ui/SegmentedControl";

export type SidebarViewId = "supervisor" | "worktrees";

export type SidebarViewTabsProps = {
  readonly view: SidebarViewId;
  readonly onViewChange: (view: SidebarViewId) => void;
  readonly padTop?: boolean;
};

/** Supervisor / Worktrees switch at the top of the sidebar: the panel first, the project tree second. */
export function SidebarViewTabs({ view, onViewChange, padTop = false }: SidebarViewTabsProps) {
  return (
    <div className={cn("shrink-0 px-2 pb-1", padTop && "pt-2")}>
      <SegmentedControl
        label="Sidebar view"
        value={view}
        onChange={onViewChange}
        options={[
          { value: "supervisor", label: "Supervisor" },
          { value: "worktrees", label: "Worktrees" },
        ]}
      />
    </div>
  );
}
