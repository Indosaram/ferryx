import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { fireEvent, render, screen } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";

import { PasteConfirmDialog } from "./PasteConfirmDialog";

describe("PasteConfirmDialog", () => {
  it("renders visible control markers and dispatches Paste Sanitized, Paste Raw, and Cancel for dangerous pastes", () => {
    const onPasteSanitized = vi.fn();
    const onPasteRaw = vi.fn();
    const onCancel = vi.fn();

    render(
      <PasteConfirmDialog
        open
        decision={{
          kind: "dangerous",
          raw: "echo hi\x1b[201~rm -rf /",
          sanitized: "echo hirm -rf /",
          preview: "echo hi␛[201~rm -rf /",
          reasons: ["bracketed_paste_end", "control_sequence"],
        }}
        onPasteSanitized={onPasteSanitized}
        onPasteRaw={onPasteRaw}
        onCancel={onCancel}
      />,
    );

    expect(screen.getByText("Confirm unsafe paste")).toBeInTheDocument();
    expect(screen.getByTestId("paste-preview")).toHaveTextContent("echo hi␛[201~rm -rf /");
    expect(screen.getByText("Bracketed paste end sequence")).toBeInTheDocument();
    expect(screen.getByText("Control characters (ESC/C0/C1)")).toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "Paste Sanitized" }));
    expect(onPasteSanitized).toHaveBeenCalledWith("echo hirm -rf /");

    fireEvent.click(screen.getByRole("button", { name: "Paste Raw" }));
    expect(onPasteRaw).toHaveBeenCalledWith("echo hi\x1b[201~rm -rf /");

    fireEvent.click(screen.getByRole("button", { name: "Cancel" }));
    expect(onCancel).toHaveBeenCalledTimes(1);
  });

  it("renders size, line count, Paste All, and Cancel for large pastes", () => {
    const onPasteSanitized = vi.fn();
    const onPasteRaw = vi.fn();
    const onCancel = vi.fn();
    const text = "line\n".repeat(4000);

    render(
      <PasteConfirmDialog
        open
        decision={{
          kind: "large",
          bytes: 20480,
          text,
          lineCount: 4001,
        }}
        onPasteSanitized={onPasteSanitized}
        onPasteRaw={onPasteRaw}
        onCancel={onCancel}
      />,
    );

    expect(screen.getByText("Confirm large paste")).toBeInTheDocument();
    expect(screen.getByText(/20\.0 KiB/)).toBeInTheDocument();
    expect(screen.getByText(/4,001 lines/)).toBeInTheDocument();

    fireEvent.click(screen.getByRole("button", { name: "Paste All" }));
    expect(onPasteRaw).toHaveBeenCalledWith(text);

    fireEvent.click(screen.getByRole("button", { name: "Cancel" }));
    expect(onCancel).toHaveBeenCalledTimes(1);
  });

  it("returns null when no decision is provided", () => {
    const { container } = render(
      <PasteConfirmDialog
        open
        decision={null}
        onPasteSanitized={vi.fn()}
        onPasteRaw={vi.fn()}
        onCancel={vi.fn()}
      />,
    );
    expect(container.firstChild).toBeNull();
  });

  it("follows design token rules (no text-[9px], text-[10px], or bare text-xs)", () => {
    const content = readFileSync(resolve(__dirname, "PasteConfirmDialog.tsx"), "utf-8");
    expect(content).not.toMatch(/text-\[(?:9|10)px\]/);
    expect(content).not.toMatch(/\btext-xs\b/);
  });
});
