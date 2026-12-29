import "@testing-library/jest-dom/vitest";
import { act, cleanup, fireEvent, render, screen } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import {
  buildSessionAgentLaunchStartup,
  LAUNCHABLE_CHAT_AGENTS,
  type ChatModelInfo,
} from "../../lib/chatLaunchTypes";
import { HARNESS_CATALOG, ModelReasoningSheet } from "./ModelReasoningSheet";

beforeEach(() => {
  cleanup();
  localStorage.clear();
});
afterEach(cleanup);

function makeModels(count: number): ChatModelInfo[] {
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
      "Models appear once Codex is running on your computer.",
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
    expect(screen.getByText("model-2199")).toBeInTheDocument();
  });

  it("hides permission mode for agents without confirmed launch permission flags", () => {
    for (const harness of ["omo", "maho", "copilot"] as const) {
      cleanup();
      render(
        <ModelReasoningSheet
          open
          onClose={vi.fn()}
          selectedHarness={harness}
          selectedModelId={null}
          selectedEffort="standard"
          selectedPermissionMode="full-access"
          onSelectHarness={vi.fn()}
          onSelectModel={vi.fn()}
          onSelectEffort={vi.fn()}
          onSelectPermissionMode={vi.fn()}
        />,
      );
      expect(screen.queryByTestId("model-sheet-permission-button")).not.toBeInTheDocument();
    }
  });

  it("restricts permission mode choices to confirmed launch flags per agent", () => {
    const { rerender } = render(
      <ModelReasoningSheet
        open
        onClose={vi.fn()}
        selectedHarness="codex"
        selectedModelId={null}
        selectedEffort="standard"
        selectedPermissionMode="auto"
        onSelectHarness={vi.fn()}
        onSelectModel={vi.fn()}
        onSelectEffort={vi.fn()}
        onSelectPermissionMode={vi.fn()}
      />,
    );

    const codexPermBtn = screen.getByTestId("model-sheet-permission-button");
    expect(codexPermBtn).toHaveTextContent("Supervised");
    fireEvent.click(codexPermBtn);
    const codexOptions = screen.getAllByRole("menuitemradio").map((el) => el.textContent);
    expect(codexOptions).toEqual(["Full access", "Supervised"]);

    rerender(
      <ModelReasoningSheet
        open
        onClose={vi.fn()}
        selectedHarness="claude"
        selectedModelId={null}
        selectedEffort="standard"
        selectedPermissionMode="auto"
        onSelectHarness={vi.fn()}
        onSelectModel={vi.fn()}
        onSelectEffort={vi.fn()}
        onSelectPermissionMode={vi.fn()}
      />,
    );
    const claudePermBtn = screen.getByTestId("model-sheet-permission-button");
    expect(claudePermBtn).toHaveTextContent("Auto");
    const claudeOptions = screen.getAllByRole("menuitemradio").map((el) => el.textContent);
    expect(claudeOptions).toEqual(["Full access", "Auto", "Auto-accept edits", "Supervised"]);
  });

  it("says a permission choice waits for the next chat only when the running agent cannot take it", () => {
    const sheet = (nextChat: boolean) => (
      <ModelReasoningSheet
        open
        onClose={vi.fn()}
        selectedHarness="antigravity"
        selectedModelId={null}
        selectedEffort="standard"
        selectedPermissionMode="full-access"
        permissionAppliesToNextChat={nextChat}
        onSelectHarness={vi.fn()}
        onSelectModel={vi.fn()}
        onSelectEffort={vi.fn()}
        onSelectPermissionMode={vi.fn()}
      />
    );
    const { rerender } = render(sheet(true));
    expect(screen.getByText("For your next chat")).toBeInTheDocument();
    rerender(sheet(false));
    expect(screen.queryByText("For your next chat")).not.toBeInTheDocument();
  });

  it("hides reasoning effort slider for agents without confirmed effort flags", () => {
    render(
      <ModelReasoningSheet
        open
        onClose={vi.fn()}
        selectedHarness="opencode"
        selectedModelId={null}
        selectedEffort="high"
        selectedPermissionMode="supervised"
        onSelectHarness={vi.fn()}
        onSelectModel={vi.fn()}
        onSelectEffort={vi.fn()}
        onSelectPermissionMode={vi.fn()}
      />,
    );
    expect(screen.queryByLabelText("Reasoning effort")).not.toBeInTheDocument();
    expect(screen.getByTestId("model-sheet-permission-button")).toBeInTheDocument();
  });

  it("excludes agents without explicit idle rules and strips unconfirmed launch options", () => {
    expect(LAUNCHABLE_CHAT_AGENTS.has("droid")).toBe(false);
    expect(LAUNCHABLE_CHAT_AGENTS.has("claude")).toBe(true);
    expect(LAUNCHABLE_CHAT_AGENTS.has("codex")).toBe(true);
    expect(LAUNCHABLE_CHAT_AGENTS.has("omo")).toBe(true);
    expect(LAUNCHABLE_CHAT_AGENTS.has("maho")).toBe(true);
    expect(buildSessionAgentLaunchStartup({ agentType: "droid" })).toBeNull();

    expect(
      buildSessionAgentLaunchStartup({
        agentType: "omo",
        model: "gpt-5",
        effort: "high",
        permissionMode: "full-access",
      }),
    ).toEqual({
      kind: "agentLaunch",
      agentType: "omo",
      model: "gpt-5",
      effort: "high",
    });

    expect(
      buildSessionAgentLaunchStartup({
        agentType: "codex",
        model: "o3",
        effort: "max",
        permissionMode: "auto",
      }),
    ).toEqual({
      kind: "agentLaunch",
      agentType: "codex",
      model: "o3",
      effort: "xhigh",
      // What the sheet shows for Codex with this saved mode, so the approval flag reaches the host.
      permissionMode: "supervised",
    });
    expect(buildSessionAgentLaunchStartup({ agentType: "codex" })).toEqual({
      kind: "agentLaunch",
      agentType: "codex",
    });

    expect(
      buildSessionAgentLaunchStartup({
        agentType: "opencode",
        model: "claude-sonnet",
        effort: "high",
        permissionMode: "full-access",
      }),
    ).toEqual({
      kind: "agentLaunch",
      agentType: "opencode",
      model: "claude-sonnet",
      permissionMode: "full-access",
    });

    expect(
      buildSessionAgentLaunchStartup({
        agentType: "claude",
        effort: "standard",
        permissionMode: "auto-accept-edits",
      }),
    ).toEqual({
      kind: "agentLaunch",
      agentType: "claude",
      permissionMode: "auto-accept-edits",
    });
  });

  it("exposes all 16 launchable agents including the 6 bare launchable agents and respects availableHarnesses", () => {
    expect(HARNESS_CATALOG).toHaveLength(16);
    const onSelectHarness = vi.fn();
    const { rerender } = render(
      <ModelReasoningSheet
        open
        onClose={vi.fn()}
        selectedHarness="pi"
        selectedModelId={null}
        selectedEffort="standard"
        selectedPermissionMode="supervised"
        onSelectHarness={onSelectHarness}
        onSelectModel={vi.fn()}
        onSelectEffort={vi.fn()}
        onSelectPermissionMode={vi.fn()}
      />,
    );

    for (const bare of ["aider", "crush", "gjc", "grok", "omp", "pi"] as const) {
      expect(screen.getByTestId(`harness-tab-${bare}`)).toBeInTheDocument();
    }
    expect(screen.queryByLabelText("Reasoning effort")).not.toBeInTheDocument();
    expect(screen.queryByTestId("model-sheet-permission-button")).not.toBeInTheDocument();
    expect(screen.getByTestId("model-sheet-live-empty")).toHaveTextContent(
      "pi starts with its configured default model.",
    );

    rerender(
      <ModelReasoningSheet
        open
        onClose={vi.fn()}
        availableHarnesses={["claude", "pi"]}
        selectedHarness="claude"
        selectedModelId={null}
        selectedEffort="standard"
        selectedPermissionMode="supervised"
        onSelectHarness={onSelectHarness}
        onSelectModel={vi.fn()}
        onSelectEffort={vi.fn()}
        onSelectPermissionMode={vi.fn()}
      />,
    );
    expect(screen.getByTestId("harness-tab-claude")).toBeInTheDocument();
    expect(screen.getByTestId("harness-tab-pi")).toBeInTheDocument();
    expect(screen.queryByTestId("harness-tab-codex")).not.toBeInTheDocument();
  });

  it("closes the permission menu, then the sheet, and never the screen underneath on back", async () => {
    const goBack = () =>
      act(async () => {
        const popped = new Promise((resolve) => window.addEventListener("popstate", resolve, { once: true }));
        window.history.back();
        await popped;
      });
    window.history.pushState({ screen: "chat" }, "");
    const onClose = vi.fn();
    render(
      <ModelReasoningSheet
        open
        onClose={onClose}
        selectedHarness="claude"
        selectedModelId={null}
        selectedEffort="standard"
        selectedPermissionMode="supervised"
        onSelectHarness={vi.fn()}
        onSelectModel={vi.fn()}
        onSelectEffort={vi.fn()}
        onSelectPermissionMode={vi.fn()}
      />,
    );
    fireEvent.click(screen.getByTestId("model-sheet-permission-button"));
    expect(screen.getByRole("menu")).toBeInTheDocument();

    await goBack();
    expect(screen.queryByRole("menu")).not.toBeInTheDocument();
    expect(onClose).not.toHaveBeenCalled();

    await goBack();
    expect(onClose).toHaveBeenCalledTimes(1);
    expect(window.history.state).toMatchObject({ screen: "chat" });
  });

  it("renders on the shared MobileSheet primitive with drag handle, backdrop close, and background isolation", () => {
    const onClose = vi.fn();
    render(
      <div>
        <div data-testid="background-sibling">behind</div>
        <ModelReasoningSheet
          open
          onClose={onClose}
          selectedHarness="claude"
          selectedModelId={null}
          selectedEffort="standard"
          selectedPermissionMode="supervised"
          onSelectHarness={vi.fn()}
          onSelectModel={vi.fn()}
          onSelectEffort={vi.fn()}
          onSelectPermissionMode={vi.fn()}
        />
      </div>,
    );

    expect(screen.getByTestId("model-reasoning-sheet")).toBeInTheDocument();
    expect(screen.getByTestId("model-reasoning-sheet-handle")).toBeInTheDocument();
    expect(screen.getByTestId("background-sibling")).toHaveAttribute("inert");
    expect(document.body.style.overflow).toBe("hidden");

    fireEvent.click(screen.getByTestId("model-reasoning-sheet-backdrop"));
    expect(onClose).toHaveBeenCalledTimes(1);
  });
});
