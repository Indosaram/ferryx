import { render, screen, fireEvent } from "@testing-library/react";
import { describe, it, expect, vi } from "vitest";
import { ContextMenu } from "../ContextMenu";
import { createMockEmail } from "../../../test/mocks";

describe("ContextMenu", () => {
  it("opens beside the row when the menu key sends no pointer position", () => {
    const email = createMockEmail();

    render(
      <ContextMenu email={email} onArchive={vi.fn()}>
        <div role="row" data-testid="row">mail row</div>
      </ContextMenu>,
    );
    const row = screen.getByTestId("row");
    vi.spyOn(row, "getBoundingClientRect").mockReturnValue({
      x: 100, y: 200, left: 100, top: 200, width: 300, height: 40, right: 400, bottom: 240, toJSON: () => ({}),
    } as DOMRect);

    // The menu key / Shift+F10 fire contextmenu at (0,0).
    fireEvent.contextMenu(screen.getByText("mail row"), { clientX: 0, clientY: 0 });

    const menu = screen.getByRole("menu");
    expect(menu.style.left).toBe("148px");
    expect(menu.style.top).toBe("232px");
  });

  it("opens on right click and shows matching actions", () => {
    const email = createMockEmail({ is_read: false, is_starred: false });

    render(
      <ContextMenu
        email={email}
        onMarkRead={vi.fn()}
        onToggleStar={vi.fn()}
        onPin={vi.fn()}
        onSnooze={vi.fn()}
        onArchive={vi.fn()}
        onDelete={vi.fn()}
        onReply={vi.fn()}
        onForward={vi.fn()}
      >
        <div>mail row</div>
      </ContextMenu>,
    );

    fireEvent.contextMenu(screen.getByText("mail row"), { clientX: 24, clientY: 32 });

    expect(screen.getByRole("menu")).toBeInTheDocument();
    expect(screen.getByRole("menuitem", { name: "Reply" })).toBeInTheDocument();
    expect(screen.getByRole("menuitem", { name: "Mark as read" })).toBeInTheDocument();
    expect(screen.getByRole("menuitem", { name: "Star" })).toBeInTheDocument();
    expect(screen.getByRole("menuitem", { name: "Pin" })).toBeInTheDocument();
    expect(screen.getByRole("menuitem", { name: "Delete" })).toBeInTheDocument();
  });

  it("invokes the selected callback and closes the menu", () => {
    const onMarkRead = vi.fn();
    const email = createMockEmail({ is_read: false });

    render(
      <ContextMenu email={email} onMarkRead={onMarkRead}>
        <div>mail row</div>
      </ContextMenu>,
    );

    fireEvent.contextMenu(screen.getByText("mail row"), { clientX: 20, clientY: 20 });
    fireEvent.click(screen.getByRole("menuitem", { name: "Mark as read" }));

    expect(onMarkRead).toHaveBeenCalledWith(email.id);
    expect(screen.queryByRole("menu")).not.toBeInTheDocument();
  });

  it.each([
    ["Star", { is_read: false, is_starred: false }],
    ["Pin", { is_read: false }],
    ["Mark as read", { is_read: false }],
    ["Mark as unread", { is_read: true }],
  ])("returns focus to the row after %s", (name, overrides) => {
    render(
      <ContextMenu
        email={createMockEmail(overrides)}
        onMarkRead={vi.fn()}
        onMarkUnread={vi.fn()}
        onToggleStar={vi.fn()}
        onPin={vi.fn()}
      >
        <div role="row" tabIndex={0}>mail row</div>
      </ContextMenu>,
    );
    const row = screen.getByRole("row");
    row.focus();
    fireEvent.contextMenu(row, { clientX: 0, clientY: 0 });
    const item = screen.getByRole("menuitem", { name });
    item.focus();
    fireEvent.click(item);

    expect(screen.queryByRole("menu")).toBeNull();
    expect(row).toHaveFocus();
  });

  it("leaves focus where Reply puts it", () => {
    render(
      <>
        <textarea aria-label="Compose" />
        <ContextMenu email={createMockEmail()} onReply={() => screen.getByLabelText("Compose").focus()}>
          <div role="row" tabIndex={0}>mail row</div>
        </ContextMenu>
      </>,
    );
    const row = screen.getByRole("row");
    row.focus();
    fireEvent.contextMenu(row, { clientX: 0, clientY: 0 });
    fireEvent.click(screen.getByRole("menuitem", { name: "Reply" }));
    expect(screen.getByLabelText("Compose")).toHaveFocus();
  });

  it("closes when Escape is pressed", () => {
    const email = createMockEmail();

    render(
      <ContextMenu email={email} onArchive={vi.fn()}>
        <div>mail row</div>
      </ContextMenu>,
    );

    fireEvent.contextMenu(screen.getByText("mail row"), { clientX: 20, clientY: 20 });
    fireEvent.keyDown(screen.getByRole("menu"), { key: "Escape" });

    expect(screen.queryByRole("menu")).not.toBeInTheDocument();
  });

  it("opens from a button at a point, renders above the page and returns focus when it closes", () => {
    const email = createMockEmail({ is_read: true });
    const onOpenChange = vi.fn();
    const { rerender } = render(
      <ContextMenu email={email} onReply={vi.fn()} onOpenChange={onOpenChange} openAt={null}>
        <button type="button">More actions</button>
      </ContextMenu>,
    );
    const trigger = screen.getByRole("button", { name: "More actions" });
    trigger.focus();
    rerender(
      <ContextMenu email={email} onReply={vi.fn()} onOpenChange={onOpenChange} openAt={{ x: 10, y: 20 }}>
        <button type="button">More actions</button>
      </ContextMenu>,
    );
    const menu = screen.getByRole("menu");
    expect(menu.closest(".mail-portal")?.parentElement).toBe(document.body);
    expect(onOpenChange).toHaveBeenLastCalledWith(true);
    fireEvent.keyDown(menu, { key: "Escape" });
    expect(screen.queryByRole("menu")).toBeNull();
    expect(onOpenChange).toHaveBeenLastCalledWith(false);
    expect(document.activeElement).toBe(trigger);
  });

  it("closes when focus would Tab out of the menu", () => {
    render(
      <ContextMenu email={createMockEmail()} onReply={vi.fn()}>
        <div>mail row</div>
      </ContextMenu>,
    );
    fireEvent.contextMenu(screen.getByText("mail row"), { clientX: 24, clientY: 32 });
    fireEvent.keyDown(screen.getByRole("menu"), { key: "Tab" });
    expect(screen.queryByRole("menu")).toBeNull();
  });
});
