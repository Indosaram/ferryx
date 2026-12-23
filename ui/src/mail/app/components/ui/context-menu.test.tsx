import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { MailPortalContainerContext } from "../../pane_scope";
import { MailFloatingContextMenu } from "./context-menu";

afterEach(cleanup);

describe("MailFloatingContextMenu", () => {
  it("portals into MailPortalContainer and clamps coordinates relative to the split pane", () => {
    const portal = document.createElement("div");
    portal.dataset.testid = "mail-split-portal";
    portal.getBoundingClientRect = () => ({
      left: 400,
      top: 80,
      right: 720,
      bottom: 320,
      width: 320,
      height: 240,
      x: 400,
      y: 80,
      toJSON: () => ({}),
    });
    Object.defineProperty(portal, "clientWidth", { value: 320, configurable: true });
    Object.defineProperty(portal, "clientHeight", { value: 240, configurable: true });
    document.body.appendChild(portal);

    try {
      const onClose = vi.fn();
      render(
        <MailPortalContainerContext.Provider value={portal}>
          <MailFloatingContextMenu
            x={700}
            y={300}
            fallbackWidth={180}
            fallbackHeight={120}
            ariaLabel="Email actions"
            onClose={onClose}
          >
            <button type="button" role="menuitem">Reply</button>
            <button type="button" role="menuitem">Delete</button>
          </MailFloatingContextMenu>
        </MailPortalContainerContext.Provider>,
      );

      const menu = screen.getByRole("menu", { name: "Email actions" });
      expect(portal.contains(menu)).toBe(true);
      // 700 - 400 = 300 -> clamped to 320 - 180 - 8 = 132
      expect(menu.style.left).toBe("132px");
      // 300 - 80 = 220 -> clamped to 240 - 120 - 8 = 112
      expect(menu.style.top).toBe("112px");
    } finally {
      portal.remove();
    }
  });

  it("supports Arrow/Home/End navigation, closes on Escape, and restores previous focus", () => {
    const trigger = document.createElement("button");
    trigger.textContent = "Row";
    document.body.appendChild(trigger);
    trigger.focus();

    try {
      const onClose = vi.fn();
      const { unmount } = render(
        <MailFloatingContextMenu x={40} y={40} ariaLabel="Folder actions" onClose={onClose}>
          <button type="button" role="menuitem">First</button>
          <button type="button" role="menuitem">Second</button>
          <button type="button" role="menuitem">Third</button>
        </MailFloatingContextMenu>,
      );

      const items = screen.getAllByRole("menuitem");
      expect(document.activeElement).toBe(items[0]);

      fireEvent.keyDown(screen.getByRole("menu"), { key: "ArrowDown" });
      expect(document.activeElement).toBe(items[1]);

      fireEvent.keyDown(screen.getByRole("menu"), { key: "End" });
      expect(document.activeElement).toBe(items[2]);

      fireEvent.keyDown(screen.getByRole("menu"), { key: "Home" });
      expect(document.activeElement).toBe(items[0]);

      fireEvent.keyDown(screen.getByRole("menu"), { key: "ArrowUp" });
      expect(document.activeElement).toBe(items[2]);

      fireEvent.keyDown(screen.getByRole("menu"), { key: "Escape" });
      expect(onClose).toHaveBeenCalledTimes(1);

      unmount();
      expect(document.activeElement).toBe(trigger);
    } finally {
      trigger.remove();
    }
  });
});
