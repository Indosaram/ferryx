import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import { resetShortcutOverrides, saveShortcutOverrides } from "../lib/shortcutOverrides";
import { isMacShortcutPlatform, shortcutLabel } from "../lib/shortcuts";
import { EmptyWorkspaceView } from "./EmptyWorkspaceView";

afterEach(() => {
  cleanup();
  resetShortcutOverrides();
  window.localStorage.clear();
});

describe("EmptyWorkspaceView", () => {
  it("renders empty workspace message and hint", () => {
    render(<EmptyWorkspaceView onNewTerminal={vi.fn()} onNewBrowserTab={vi.fn()} />);

    expect(screen.getByTestId("empty-workspace-view")).toBeInTheDocument();
    expect(screen.getByText("No open tabs")).toBeInTheDocument();
    expect(screen.getByText("Open a terminal or browser tab to get started.")).toBeInTheDocument();
    expect(screen.getByRole("button", { name: /new terminal/i })).toBeInTheDocument();
    expect(screen.getByRole("button", { name: /new browser tab/i })).toBeInTheDocument();
  });

  it("calls onNewTerminal when New Terminal button is clicked", () => {
    const onNewTerminal = vi.fn();
    render(<EmptyWorkspaceView onNewTerminal={onNewTerminal} onNewBrowserTab={vi.fn()} />);

    fireEvent.click(screen.getByRole("button", { name: /new terminal/i }));
    expect(onNewTerminal).toHaveBeenCalledTimes(1);
  });

  it("calls onNewBrowserTab when New Browser Tab button is clicked", () => {
    const onNewBrowserTab = vi.fn();
    render(<EmptyWorkspaceView onNewTerminal={vi.fn()} onNewBrowserTab={onNewBrowserTab} />);

    fireEvent.click(screen.getByRole("button", { name: /new browser tab/i }));
    expect(onNewBrowserTab).toHaveBeenCalledTimes(1);
    // The click event must not reach the handler, whose first argument is the URL to open.
    expect(onNewBrowserTab).toHaveBeenCalledWith();
  });

  it("styles New Terminal as semantic primary CTA and renders live kbd shortcut badges", () => {
    const isMac = isMacShortcutPlatform();
    render(
      <EmptyWorkspaceView
        onNewTerminal={vi.fn()}
        onNewBrowserTab={vi.fn()}
        onOpenCommandPalette={vi.fn()}
      />,
    );

    const terminalBtn = screen.getByRole("button", { name: /new terminal/i });
    const browserBtn = screen.getByRole("button", { name: /new browser tab/i });
    const paletteBtn = screen.getByTestId("empty-workspace-command-palette");

    expect(terminalBtn).toHaveClass("bg-primary", "text-primary-foreground");
    expect(terminalBtn).toHaveAttribute("data-shortcut", "tab.newTerminal");
    expect(browserBtn).toHaveAttribute("data-shortcut", "tab.newBrowser");

    const terminalKbd = terminalBtn.querySelector("kbd");
    const browserKbd = browserBtn.querySelector("kbd");
    const paletteKbd = paletteBtn.querySelector("kbd");

    expect(terminalKbd).toHaveAttribute("aria-hidden", "true");
    expect(terminalKbd).toHaveTextContent(shortcutLabel("tab.newTerminal", isMac));
    expect(browserKbd).toHaveAttribute("aria-hidden", "true");
    expect(browserKbd).toHaveTextContent(shortcutLabel("tab.newBrowser", isMac));
    expect(paletteKbd).toHaveAttribute("aria-hidden", "true");
    expect(paletteKbd).toHaveTextContent(shortcutLabel("commandPalette.open", isMac));

    expect(terminalBtn.querySelector("svg")).toHaveAttribute("aria-hidden", "true");
    expect(browserBtn.querySelector("svg")).toHaveAttribute("aria-hidden", "true");
    expect(paletteBtn.querySelector("svg")).toHaveAttribute("aria-hidden", "true");
  });

  it("omits empty kbd chips when shortcuts are unbound via overrides", () => {
    saveShortcutOverrides({
      "tab.newTerminal": null,
      "tab.newBrowser": null,
      "commandPalette.open": null,
    });

    render(
      <EmptyWorkspaceView
        onNewTerminal={vi.fn()}
        onNewBrowserTab={vi.fn()}
        onOpenCommandPalette={vi.fn()}
      />,
    );

    expect(screen.getByRole("button", { name: /new terminal/i }).querySelector("kbd")).toBeNull();
    expect(screen.getByRole("button", { name: /new browser tab/i }).querySelector("kbd")).toBeNull();
    expect(screen.getByTestId("empty-workspace-command-palette").querySelector("kbd")).toBeNull();
  });

  it("calls onOpenCommandPalette when command palette button is clicked", () => {
    const onOpenCommandPalette = vi.fn();
    render(
      <EmptyWorkspaceView
        onNewTerminal={vi.fn()}
        onNewBrowserTab={vi.fn()}
        onOpenCommandPalette={onOpenCommandPalette}
      />,
    );

    const paletteBtn = screen.getByTestId("empty-workspace-command-palette");
    expect(paletteBtn).toHaveTextContent(/Search commands & worktrees/);
    fireEvent.click(paletteBtn);
    expect(onOpenCommandPalette).toHaveBeenCalledTimes(1);
  });

  it("does not render command palette button when onOpenCommandPalette is omitted", () => {
    render(<EmptyWorkspaceView onNewTerminal={vi.fn()} onNewBrowserTab={vi.fn()} />);

    expect(screen.queryByTestId("empty-workspace-command-palette")).toBeNull();
  });
});
