/** The task list pieces both Markdown variants draw. */
import type { ReactNode } from "react";

import { cn } from "../../lib/cn";

/** A GFM task marker: announced as a checkbox, never editable. */
export function TaskCheckbox({ checked }: { checked?: boolean }) {
  return (
    <input
      type="checkbox"
      checked={Boolean(checked)}
      disabled
      readOnly
      aria-label={checked ? "Completed task" : "Incomplete task"}
      className="mr-1.5 align-middle"
    />
  );
}

/** The checkbox replaces the bullet on a task item. */
export function TaskListItem({ className, children }: { className?: string; children?: ReactNode }) {
  return <li className={cn(className, className?.includes("task-list-item") && "list-none")}>{children}</li>;
}
