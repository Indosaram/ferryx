import "@testing-library/jest-dom/vitest";
import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import {
  sanitizeRichBlockMultiline,
  sanitizeRichBlockText,
  TerminalRichBlockCard,
  type TerminalRichBlock,
} from "./TerminalRichBlockCard";

const mermaidMock = vi.hoisted(() => ({
  initialize: vi.fn(),
  render: vi.fn(async () => ({ svg: "<svg><g>flowchart</g></svg>" })),
}));

vi.mock("mermaid", () => ({ default: mermaidMock }));

afterEach(() => {
  cleanup();
});

describe("TerminalRichBlockCard", () => {
  it("renders markdown blocks safely through MarkdownDocument and strips script/javascript payloads", () => {
    const block: TerminalRichBlock = {
      id: "md-1",
      kind: "markdown",
      title: "Build\u202E Notes",
      body: "**Passed** 12 tests.\n\n[safe](https://example.com) and [evil](javascript:alert(1))\n\n<script>window.__xss = 1</script>",
    };

    const { container } = render(<TerminalRichBlockCard block={block} />);
    const card = screen.getByTestId("terminal-rich-block-card");
    expect(card).toHaveAttribute("data-block-kind", "markdown");
    expect(card).toHaveTextContent("Build Notes");
    expect(card.textContent).not.toContain("\u202E");
    expect(container.querySelector("strong")).toHaveTextContent("Passed");
    expect(container.querySelector("script")).toBeNull();
    expect(container.innerHTML.toLowerCase()).not.toContain("javascript:");
    expect((window as unknown as { __xss?: number }).__xss).toBeUndefined();
  });

  it("renders mermaid blocks via Ferryx MermaidCodeBlock", async () => {
    const block: TerminalRichBlock = {
      id: "mm-1",
      kind: "mermaid",
      title: "Architecture",
      diagram: "graph TD\nA-->B",
    };

    const { container } = render(<TerminalRichBlockCard block={block} />);
    await waitFor(() =>
      expect(screen.getByTestId("mermaid-diagram")).toHaveAttribute("data-state", "rendered"),
    );
    expect(container.querySelector(".mermaid-diagram-svg svg")).not.toBeNull();
  });

  it("renders table blocks with columns and sanitized rows", () => {
    const block: TerminalRichBlock = {
      id: "tb-1",
      kind: "table",
      title: "Suites",
      columns: ["Crate", "Tests", "Status"],
      rows: [
        ["ferryx-foundation", "42", "pass"],
        ["ferryx-terminal", "99", "pass<script>bad()</script>"],
      ],
    };

    render(<TerminalRichBlockCard block={block} />);
    const table = screen.getByRole("table");
    expect(table).toHaveTextContent("ferryx-foundation");
    expect(table).toHaveTextContent("pass");
    expect(table.innerHTML.toLowerCase()).not.toContain("<script");
  });

  it("renders determinate and indeterminate progress blocks", () => {
    const determinate: TerminalRichBlock = {
      id: "pr-1",
      kind: "progress",
      title: "Compile",
      value: 75,
      label: "Building crates",
      status: "running",
    };
    const { rerender } = render(<TerminalRichBlockCard block={determinate} />);
    const bar = screen.getByRole("progressbar");
    expect(bar).toHaveAttribute("aria-valuenow", "75");
    expect(screen.getByTestId("rich-block-progress")).toHaveTextContent("75%");
    expect(screen.getByTestId("rich-block-progress")).toHaveTextContent("Building crates");

    const indeterminate: TerminalRichBlock = {
      id: "pr-1",
      kind: "progress",
      title: "Compile",
      value: null,
      status: "done",
    };
    rerender(<TerminalRichBlockCard block={indeterminate} />);
    expect(screen.getByRole("progressbar")).not.toHaveAttribute("aria-valuenow");
    expect(screen.getByTestId("rich-block-progress")).toHaveTextContent("Done");
  });

  it("renders status_card blocks with fields and supports dismissal", () => {
    const onDismiss = vi.fn();
    const block: TerminalRichBlock = {
      id: "sc-1",
      kind: "status_card",
      title: "Release Gate",
      status: "success",
      summary: "All checks green",
      fields: [
        { label: "Commit", value: "abc1234" },
        { label: "Duration", value: "14s" },
      ],
    };

    render(<TerminalRichBlockCard block={block} onDismiss={onDismiss} />);
    const statusCard = screen.getByTestId("rich-block-status-card");
    expect(statusCard).toHaveAttribute("data-status", "success");
    expect(statusCard).toHaveTextContent("All checks green");
    expect(statusCard).toHaveTextContent("abc1234");

    fireEvent.click(screen.getByTestId("terminal-rich-block-dismiss"));
    expect(onDismiss).toHaveBeenCalledWith("sc-1");
  });

  it("sanitizes bidi overrides, control chars, nested script tags, and obfuscated javascript urls", () => {
    expect(sanitizeRichBlockText("a\u202Eb\u0007c<script>x</script>")).toBe("abc");
    expect(sanitizeRichBlockMultiline("line1\r\n<scr<script></script>ipt>pwn</script>ja\tvascript:alert(1)")).toBe(
      "line1\nalert(1)",
    );
  });
});
