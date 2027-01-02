import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

vi.mock("../../../lib/browserTauri", async (importOriginal) => ({
  ...(await importOriginal<typeof import("../../../lib/browserTauri")>()),
  focusAppWebview: vi.fn(async () => {}),
}));

import {
  buildLassoContextPrompt,
  computeLassoToolbarPosition,
  MahoLassoOverlay,
  normalizeLassoRect,
} from "./MahoLassoOverlay";

afterEach(() => {
  cleanup();
});

describe("MahoLassoOverlay", () => {
  it("normalizes pointer drags in any direction", () => {
    expect(normalizeLassoRect(200, 150, 80, 50)).toEqual({
      x: 80,
      y: 50,
      width: 120,
      height: 100,
    });
  });

  it("formats structured <lasso> context prompts", () => {
    const prompt = buildLassoContextPrompt("summarize", {
      rect: { x: 10, y: 20, width: 300, height: 120 },
      selectedText: "Quarterly revenue grew 24% year over year.",
      pageUrl: "https://reports.example.com/q4",
      pageTitle: "Q4 Earnings",
      browserId: "tab-9",
    });
    expect(prompt).toContain('<lasso browser-id="tab-9" url="https://reports.example.com/q4" rect="10,20,300,120">');
    expect(prompt).toContain("Quarterly revenue grew 24% year over year.");
    expect(prompt).toContain("</lasso>");
    expect(prompt).toContain("Summarize");
  });

  it("renders nothing when closed and renders role=dialog when open for native surface occlusion", () => {
    const { rerender } = render(
      <MahoLassoOverlay open={false} onClose={vi.fn()} onAction={vi.fn()} />,
    );
    expect(screen.queryByRole("dialog", { name: "Lasso selection" })).toBeNull();

    rerender(<MahoLassoOverlay open onClose={vi.fn()} onAction={vi.fn()} />);
    expect(screen.getByRole("dialog", { name: "Lasso selection" })).toBeInTheDocument();
  });

  it("draws a selection rectangle on drag release and dispatches Summarize, Translate, Explain, Ask Maho, and Copy", () => {
    const onAction = vi.fn();
    const onClose = vi.fn();
    const onCopyText = vi.fn();

    render(
      <MahoLassoOverlay
        open
        browserId="tab-42"
        pageUrl="https://docs.example.com/spec"
        pageTitle="Architecture Spec"
        onClose={onClose}
        onAction={onAction}
        onCopyText={onCopyText}
      />,
    );

    const overlay = screen.getByTestId("maho-lasso-overlay");
    overlay.getBoundingClientRect = () =>
      ({ left: 0, top: 0, width: 1000, height: 800, right: 1000, bottom: 800, x: 0, y: 0, toJSON: () => ({}) }) as DOMRect;

    // Drag a free region from (100, 120) to (340, 260).
    fireEvent.pointerDown(overlay, { button: 0, clientX: 100, clientY: 120, pointerId: 1 });
    fireEvent.pointerMove(overlay, { clientX: 340, clientY: 260, pointerId: 1 });
    fireEvent.pointerUp(overlay, { clientX: 340, clientY: 260, pointerId: 1 });

    const rectEl = screen.getByTestId("maho-lasso-rect");
    expect(rectEl.style.left).toBe("100px");
    expect(rectEl.style.top).toBe("120px");
    expect(rectEl.style.width).toBe("240px");
    expect(rectEl.style.height).toBe("140px");

    expect(screen.getByTestId("maho-lasso-actions")).toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "Summarize" }));
    expect(onAction).toHaveBeenLastCalledWith(
      expect.objectContaining({
        action: "summarize",
        selection: expect.objectContaining({
          browserId: "tab-42",
          rect: { x: 100, y: 120, width: 240, height: 140 },
        }),
      }),
    );

    fireEvent.click(screen.getByRole("button", { name: "Translate" }));
    expect(onAction).toHaveBeenLastCalledWith(expect.objectContaining({ action: "translate" }));

    fireEvent.click(screen.getByRole("button", { name: "Explain" }));
    expect(onAction).toHaveBeenLastCalledWith(expect.objectContaining({ action: "explain" }));

    fireEvent.click(screen.getByRole("button", { name: "Ask Maho" }));
    expect(onAction).toHaveBeenLastCalledWith(
      expect.objectContaining({
        action: "ask",
        prompt: expect.stringContaining("<lasso "),
      }),
    );

    fireEvent.click(screen.getByRole("button", { name: "Copy" }));
    expect(onCopyText).toHaveBeenCalledTimes(1);
    expect(onAction).toHaveBeenLastCalledWith(expect.objectContaining({ action: "copy" }));

    // Escape cancels cleanly.
    fireEvent.keyDown(window, { key: "Escape" });
    expect(onClose).toHaveBeenCalledTimes(1);
  });

  it("shows quick actions immediately for pre-selected text and hands off cleanly to Pick Element", () => {
    const onClose = vi.fn();
    const onPickElement = vi.fn();

    render(
      <MahoLassoOverlay
        open
        initialSelectedText="Selected paragraph from page"
        onClose={onClose}
        onAction={vi.fn()}
        onPickElement={onPickElement}
      />,
    );

    expect(screen.getByTestId("maho-lasso-selected-text")).toHaveTextContent(
      "Selected paragraph from page",
    );
    expect(screen.getByTestId("maho-lasso-actions")).toBeInTheDocument();

    fireEvent.click(screen.getByTestId("maho-lasso-pick-element"));
    expect(onClose).toHaveBeenCalledTimes(1);
    expect(onPickElement).toHaveBeenCalledTimes(1);
  });

  it("resets drag state and releases pointer capture cleanly on pointerCancel mid-drag", () => {
    render(<MahoLassoOverlay open onClose={vi.fn()} onAction={vi.fn()} />);

    const overlay = screen.getByTestId("maho-lasso-overlay");
    overlay.getBoundingClientRect = () =>
      ({ left: 0, top: 0, width: 1000, height: 800, right: 1000, bottom: 800, x: 0, y: 0, toJSON: () => ({}) }) as DOMRect;
    const hasPointerCapture = vi.fn(() => true);
    const releasePointerCapture = vi.fn();
    overlay.hasPointerCapture = hasPointerCapture;
    overlay.releasePointerCapture = releasePointerCapture;

    fireEvent.pointerDown(overlay, { button: 0, clientX: 80, clientY: 90, pointerId: 7 });
    fireEvent.pointerMove(overlay, { clientX: 220, clientY: 210, pointerId: 7 });
    expect(screen.getByTestId("maho-lasso-rect")).toBeInTheDocument();

    // Pointer cancel (e.g. OS focus loss) must abort dragging and release capture.
    const cancelEvent = new MouseEvent("pointercancel", { bubbles: true, cancelable: true });
    Object.defineProperty(cancelEvent, "pointerId", { value: 7 });
    fireEvent(overlay, cancelEvent);
    expect(releasePointerCapture).toHaveBeenCalledWith(7);
    expect(screen.queryByTestId("maho-lasso-rect")).toBeNull();
    expect(screen.queryByTestId("maho-lasso-actions")).toBeNull();

    // Subsequent stray pointerMove must not resurrect a stuck drag rectangle.
    fireEvent.pointerMove(overlay, { clientX: 300, clientY: 320, pointerId: 7 });
    expect(screen.queryByTestId("maho-lasso-rect")).toBeNull();
  });

  it("clamps quick-actions toolbar within viewport bounds near bottom-right edges", () => {
    const pos = computeLassoToolbarPosition(
      { x: 920, y: 720, width: 120, height: 60 },
      1000,
      800,
      360,
      80,
    );
    expect(pos.left).toBeLessThanOrEqual(1000 - 360 - 12);
    expect(pos.left).toBeGreaterThanOrEqual(12);
    expect(pos.top + 80).toBeLessThanOrEqual(800 - 12);
    expect(pos.top).toBeGreaterThanOrEqual(64);
  });
});
