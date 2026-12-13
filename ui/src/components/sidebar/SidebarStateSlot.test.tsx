import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import { SidebarStateSlot } from "./SidebarStateSlot";

afterEach(cleanup);

describe("SidebarStateSlot", () => {
  it.each([
    ["macos", "laptop"], ["windows", "monitor"], ["linux", "terminal"],
    ["unknown", "server"], [null, "server"], [undefined, "server"],
  ] as const)("maps platform %s to the %s glyph", (platform, icon) => {
    render(<SidebarStateSlot state={null} host="omarchy" hostPlatform={platform} />);
    const glyph = screen.getByTestId("remote-machine-badge").querySelector("svg");
    expect(glyph).toHaveAttribute("data-platform", platform ?? "unknown");
    expect(glyph).toHaveClass(`lucide-${icon}`);
    expect(glyph).toHaveAttribute("aria-hidden", "true");
  });

  it.each(["waiting", "working"] as const)("keeps host identity beside a %s dot without activity prose", (state) => {
    render(<SidebarStateSlot state={state} host="omarchy" hostPlatform="linux" hideActivityProse data-testid="slot" />);
    const slot = screen.getByTestId("slot");
    expect(slot).toHaveAttribute("data-slot-state", state);
    expect(slot.querySelector(`[data-status-state="${state}"]`)).toBeInTheDocument();
    expect(screen.getByTestId("remote-machine-badge")).toHaveTextContent("omarchy");
    expect(slot.querySelector(":scope > span.truncate")).toBeNull();
    expect(slot.querySelector(".sr-only")).toHaveTextContent(state === "waiting" ? "needs input" : "running");
  });

  it("keeps local working prose and an explicit remote label", () => {
    const { rerender } = render(<SidebarStateSlot state="working" data-testid="slot" />);
    expect(screen.getByTestId("slot")).toHaveTextContent("running");
    rerender(<SidebarStateSlot state="working" host="omarchy" hideActivityProse label="Connecting" data-testid="slot" />);
    expect(screen.getByTestId("slot")).toHaveTextContent("Connecting");
  });

  it("labels waiting as needs input and working as running, each with a status dot", () => {
    const { container, rerender } = render(<SidebarStateSlot state="waiting" data-testid="slot" />);
    expect(screen.getByTestId("slot")).toHaveTextContent("needs input");
    expect(container.querySelector('[data-status-state="waiting"]')).toBeInTheDocument();

    rerender(<SidebarStateSlot state="working" label="3 running" data-testid="slot" />);
    expect(screen.getByTestId("slot")).toHaveTextContent("3 running");
    expect(container.querySelector('[data-status-state="working"]')).toBeInTheDocument();
  });

  it.each(["unread"] as const)("renders only a dot for %s", (state) => {
    const { container } = render(<SidebarStateSlot state={state} label="ignored" data-testid="slot" />);
    expect(screen.getByTestId("slot")).toHaveTextContent("");
    expect(container.querySelector(`[data-status-state="${state}"]`)).toBeInTheDocument();
  });

  it.each([
    { state: "done", text: "done", tone: "text-status-success" },
    { state: "failed", text: "failed", tone: "text-destructive" },
  ] as const)("labels $state with its dot and semantic tint", ({ state, text, tone }) => {
    const { container } = render(<SidebarStateSlot state={state} data-testid="slot" />);
    const slot = screen.getByTestId("slot");
    expect(slot).toHaveTextContent(new RegExp(`^${text}$`));
    expect(slot).toHaveAttribute("data-slot-state", state);
    expect(slot).toHaveClass(tone);
    expect(container.querySelector(`[data-status-state="${state === "failed" ? "failed" : "done"}"]`)).toBeInTheDocument();
  });

  it("draws stale as the muted offline ring with only a screen-reader label", () => {
    const { container } = render(<SidebarStateSlot state="stale" label="ignored" host="studio" data-testid="slot" />);
    const slot = screen.getByTestId("slot");
    expect(slot).toHaveAttribute("data-slot-state", "stale");
    expect(slot).toHaveClass("text-muted-foreground");
    expect(slot).not.toHaveClass("text-status-working");
    expect(slot.querySelector(".sr-only")).toHaveTextContent(/^stale$/);
    expect(slot.querySelector(":scope > span.truncate")).toBeNull();
    const dot = container.querySelector('[data-status-state="stale"]');
    expect(dot).toHaveClass("border-muted-foreground/70", "bg-transparent");
    expect(container.querySelector('[data-status-state="working"]')).toBeNull();
  });

  it("keeps the caller's label over the default and carries the outcome as data", () => {
    render(<SidebarStateSlot state="waiting" label="waiting on review" data-outcome="error" data-testid="slot" />);
    expect(screen.getByTestId("slot")).toHaveTextContent("waiting on review");
    expect(screen.getByTestId("slot")).toHaveAttribute("data-outcome", "error");
    expect(screen.getByTestId("slot")).toHaveClass("text-status-warning");
  });

  it("renders a truncated host with a server icon for a remote slot", () => {
    render(<SidebarStateSlot state={null} host="omarchy" data-testid="slot" />);
    const slot = screen.getByTestId("slot");
    expect(slot).toHaveTextContent("omarchy");
    expect(screen.getByText("omarchy")).toHaveClass("max-w-[88px]", "truncate");
    expect(slot.querySelector("svg")).toBeInTheDocument();
  });

  it("renders nothing when idle", () => {
    const { container } = render(<SidebarStateSlot state={null} />);
    expect(container).toBeEmptyDOMElement();
  });

  it("is a span without onActivate and a button with it", () => {
    const { rerender } = render(<SidebarStateSlot state={null} label="Connected" data-testid="slot" />);
    expect(screen.getByTestId("slot").tagName).toBe("SPAN");
    expect(screen.queryByRole("button")).not.toBeInTheDocument();

    const onActivate = vi.fn();
    rerender(<SidebarStateSlot state={null} label="Offline" ariaLabel="Open remote settings" onActivate={onActivate} data-testid="slot" />);
    fireEvent.click(screen.getByRole("button", { name: "Open remote settings" }));
    expect(onActivate).toHaveBeenCalledOnce();
  });
});
