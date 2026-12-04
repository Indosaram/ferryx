import { render, screen, fireEvent } from "@testing-library/react";
import { describe, it, expect, vi } from "vitest";
import { ContextMenu } from "../ContextMenu";
import { createMockEmail } from "../../../test/mocks";

describe("ContextMenu", () => {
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
