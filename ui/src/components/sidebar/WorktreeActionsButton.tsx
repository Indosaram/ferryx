import { MoreHorizontal } from "lucide-react";

import type { NativeMenuPoint } from "../../lib/contextMenu";
import { IconButton } from "../ui/IconButton";

/** The row's visible way into its context menu, the same on the desktop and the remote. */
export function WorktreeActionsButton({ onOpen }: { readonly onOpen: (position: NativeMenuPoint) => void }) {
  return (
    <IconButton
      label="Worktree actions"
      size="sm"
      className="size-5"
      onClick={(event) => {
        event.stopPropagation();
        const rect = event.currentTarget.getBoundingClientRect();
        onOpen({ x: rect.left, y: rect.bottom + 4 });
      }}
      onPointerDown={(event) => event.stopPropagation()}
    >
      <MoreHorizontal className="size-3" />
    </IconButton>
  );
}
