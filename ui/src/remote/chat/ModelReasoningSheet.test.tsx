import "@testing-library/jest-dom/vitest";
import { cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import type { StructuredModelInfo } from "../../lib/structuredChatTypes";
import { ModelReasoningSheet } from "./ModelReasoningSheet";

beforeEach(() => {
  cleanup();
  localStorage.clear();
});
afterEach(cleanup);

function makeModels(count: number): StructuredModelInfo[] {
  return Array.from({ length: count }, (_, i) => ({
    id: `provider/model-${String(i).padStart(4, "0")}`,
    label: `provider/model-${String(i).padStart(4, "0")}`,
    efforts: [],
  }));
}

describe("ModelReasoningSheet", () => {
  it("tells the user the computer returned no list when a session of that harness is already open", () => {
    render(
      <ModelReasoningSheet
        open
        onClose={vi.fn()}
        selectedHarness="maho"
        selectedModelId={null}
        selectedEffort="standard"
        selectedPermissionMode="supervised"
        liveModels={[]}
        liveHarnessId="maho"
        onSelectHarness={vi.fn()}
        onSelectModel={vi.fn()}
        onSelectEffort={vi.fn()}
        onSelectPermissionMode={vi.fn()}
      />,
    );

    const empty = screen.getByTestId("model-sheet-live-empty");
    expect(empty).toHaveTextContent("The computer did not return a model list.");
    expect(empty.textContent).not.toContain("Open a");
  });

  it("prompts to open a session when viewing a harness with no open session", () => {
    render(
      <ModelReasoningSheet
        open
        onClose={vi.fn()}
        selectedHarness="codex"
        selectedModelId={null}
        selectedEffort="standard"
        selectedPermissionMode="supervised"
        liveModels={[]}
        liveHarnessId="maho"
        onSelectHarness={vi.fn()}
        onSelectModel={vi.fn()}
        onSelectEffort={vi.fn()}
        onSelectPermissionMode={vi.fn()}
      />,
    );

    expect(screen.getByTestId("model-sheet-live-empty")).toHaveTextContent(
      "Open a Codex session to load live models from the host.",
    );
  });

  it("windows 2200+ model rows and searches across the full list", () => {
    const models = makeModels(2200);
    render(
      <ModelReasoningSheet
        open
        onClose={vi.fn()}
        selectedHarness="maho"
        selectedModelId={null}
        selectedEffort="standard"
        selectedPermissionMode="supervised"
        liveModels={models}
        liveHarnessId="maho"
        onSelectHarness={vi.fn()}
        onSelectModel={vi.fn()}
        onSelectEffort={vi.fn()}
        onSelectPermissionMode={vi.fn()}
      />,
    );

    const list = screen.getByTestId("model-sheet-list");
    expect(list.dataset.windowed).toBe("true");
    const renderedButtons = list.querySelectorAll("button[aria-label^='Favorite'], button[aria-label^='Unfavorite']");
    expect(renderedButtons.length).toBeGreaterThan(0);
    expect(renderedButtons.length).toBeLessThan(200);

    const search = screen.getByLabelText("Search mhc models");
    fireEvent.change(search, { target: { value: "model-2199" } });
    expect(screen.getByText("provider/model-2199")).toBeInTheDocument();
  });
});
