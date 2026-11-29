import { cleanup, render, screen } from "@testing-library/react";
import { DndContext } from "@dnd-kit/core";
import { SortableContext, horizontalListSortingStrategy } from "@dnd-kit/sortable";
import { afterEach, describe, expect, it, vi } from "vitest";

import type { WorkspaceTab } from "../../lib/types";
import { SortableTab, type TabConnectionState } from "./SortableTab";

afterEach(() => {
  cleanup();
});

function renderTab(connectionState?: TabConnectionState) {
  const tab: WorkspaceTab = { id: "tab-1", label: "remote", sessionId: "session-1" };
  return render(
    <DndContext>
      <SortableContext items={[tab.id]} strategy={horizontalListSortingStrategy}>
        <SortableTab
          tab={tab}
          groupId="group-1"
          index={0}
          active={false}
          unread={false}
          connectionState={connectionState}
          isRenaming={false}
          renameValue=""
          onRenameValueChange={vi.fn()}
          onCommitRename={vi.fn()}
          onCancelRename={vi.fn()}
          onActivate={vi.fn()}
          onClose={vi.fn()}
          onContextMenu={vi.fn()}
        />
      </SortableContext>
    </DndContext>,
  );
}

describe("SortableTab connection indicator", () => {
  it("renders nothing when connected", () => {
    renderTab(undefined);
    expect(screen.queryByTestId("tab-connection-indicator")).toBeNull();
  });

  it.each(["reconnecting", "disconnected", "blocked"] as const)("renders %s indicator on inactive tabs", (state) => {
    renderTab(state);
    expect(screen.getByTestId("tab-connection-indicator")).toHaveAttribute("data-connection-state", state);
  });
});
