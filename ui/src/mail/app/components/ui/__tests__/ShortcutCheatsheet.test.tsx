import { render, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, it, expect, vi } from "vitest";
import { ShortcutCheatsheet } from "../ShortcutCheatsheet";

const ENTRIES = [
  { keys: "c", description: "Compose new email" },
  { keys: "j", description: "Next email" },
  { keys: "Ctrl+Enter", description: "Send email" },
  { keys: "Ctrl+Shift+K", description: "Command palette" },
];

describe("ShortcutCheatsheet", () => {
  it("does not render content when isOpen is false", () => {
    render(<ShortcutCheatsheet isOpen={false} onClose={vi.fn()} entries={ENTRIES} />);
    expect(screen.queryByText("Keyboard Shortcuts")).not.toBeInTheDocument();
  });

  it("renders shortcut list when isOpen is true", () => {
    render(<ShortcutCheatsheet isOpen={true} onClose={vi.fn()} entries={ENTRIES} />);
    expect(screen.getByText("Keyboard Shortcuts")).toBeInTheDocument();
  });

  it("calls onClose when close button is clicked", async () => {
    const user = userEvent.setup();
    const onClose = vi.fn();
    render(<ShortcutCheatsheet isOpen={true} onClose={onClose} entries={ENTRIES} />);
    await user.click(screen.getByRole("button", { name: "Close" }));
    expect(onClose).toHaveBeenCalled();
  });

  it("shows exactly the bindings it is given", () => {
    render(<ShortcutCheatsheet isOpen={true} onClose={vi.fn()} entries={ENTRIES} />);
    for (const entry of ENTRIES) {
      expect(screen.getByText(entry.keys)).toBeInTheDocument();
      expect(screen.getByText(entry.description)).toBeInTheDocument();
    }
    expect(screen.queryByText("Escape")).not.toBeInTheDocument();
  });
});
