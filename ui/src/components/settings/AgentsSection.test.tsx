import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { loadAgentSettings } from "../../lib/agentsSettings";
import { AgentsSection } from "./AgentsSection";

const native = vi.hoisted(() => ({
  detectAgents: vi.fn(),
  getAgentIntegration: vi.fn(),
  setAgentIntegration: vi.fn(),
  removeLocalAgentIntegration: vi.fn(),
  getAgentGuard: vi.fn(),
  setAgentGuard: vi.fn(),
}));

vi.mock("../../lib/tauri", () => ({
  detectAgents: native.detectAgents,
  getAgentIntegration: native.getAgentIntegration,
  setAgentIntegration: native.setAgentIntegration,
  removeLocalAgentIntegration: native.removeLocalAgentIntegration,
  getAgentGuard: native.getAgentGuard,
  setAgentGuard: native.setAgentGuard,
}));

describe("AgentsSection", () => {
  beforeEach(() => {
    vi.clearAllMocks();
    localStorage.clear();
    native.detectAgents.mockResolvedValue([]);
    native.getAgentIntegration.mockResolvedValue({ enabled: true });
    native.setAgentIntegration.mockResolvedValue(undefined);
    native.getAgentGuard.mockResolvedValue({ mode: "enforce", opaqueShell: "ask" });
    native.setAgentGuard.mockImplementation(async (settings: unknown) => settings);
    native.removeLocalAgentIntegration.mockResolvedValue({
      removed: [],
      keptModified: [],
      failed: [],
    });
  });

  afterEach(() => {
    cleanup();
  });

  it("surfaces agent detection failure with an alert message", async () => {
    native.detectAgents.mockRejectedValue(new Error("detect boom"));

    render(<AgentsSection />);

    const alert = await screen.findByRole("alert");
    expect(alert.querySelector("span")).toHaveTextContent("Couldn't check installed agents.");
    expect(alert.querySelector("span")).not.toHaveTextContent("detect boom");
    expect(within(alert).getByTestId("error-detail")).toHaveTextContent("detect boom");
  });

  it("probes every built-in candidate command on mount, including omo", async () => {
    render(<AgentsSection />);

    await waitFor(() => expect(native.detectAgents).toHaveBeenCalled());
    expect(native.detectAgents.mock.calls[0][0]).toContain("claude");
    expect(native.detectAgents.mock.calls[0][0]).toContain("codex");
    expect(native.detectAgents.mock.calls[0][0]).toContain("omo");
  });

  it("lists omo as a configurable agent row", async () => {
    render(<AgentsSection />);

    expect(
      await screen.findByRole("button", { name: "Toggle Omo configuration" }),
    ).toBeInTheDocument();
  });

  it("renders the real bundled brand logo for agents that have one", async () => {
    render(<AgentsSection />);

    await waitFor(() => expect(native.detectAgents).toHaveBeenCalled());

    const branded = screen.getAllByTestId("settings-agent-icon");
    const brandedNames = branded.map((el) => el.getAttribute("data-agent-name"));
    expect(brandedNames).toEqual(
      expect.arrayContaining(["claude", "codex", "agy", "opencode", "omo", "cursor-agent"]),
    );
    for (const el of branded) {
      expect(el.getAttribute("src")).toBeTruthy();
    }
  });

  it("renders a real logo for every probed agent, with no terminal fallback", async () => {
    render(<AgentsSection />);

    await waitFor(() => expect(native.detectAgents).toHaveBeenCalled());

    const brandedNames = screen
      .getAllByTestId("settings-agent-icon")
      .map((el) => el.getAttribute("data-agent-name"));
    expect(brandedNames).toEqual(expect.arrayContaining(["aider", "droid", "crush"]));
    expect(screen.queryAllByTestId("settings-agent-terminal-icon")).toHaveLength(0);
  });

  it("falls back to the terminal icon for a custom agent with no bundled logo", async () => {
    render(<AgentsSection />);
    await waitFor(() => expect(native.detectAgents).toHaveBeenCalled());

    fireEvent.click(screen.getByRole("button", { name: "Add custom agent" }));
    fireEvent.change(screen.getByLabelText("Custom agent name"), {
      target: { value: "my-agent" },
    });
    fireEvent.change(screen.getByLabelText("Custom agent command"), {
      target: { value: "my-agent-cli" },
    });
    fireEvent.click(screen.getByRole("button", { name: "Add Agent" }));

    await waitFor(() => expect(loadAgentSettings().custom).toHaveLength(1));

    const fallbackNames = screen
      .getAllByTestId("settings-agent-terminal-icon")
      .map((el) => el.getAttribute("data-agent-name"));
    expect(fallbackNames).toEqual(["my-agent-cli"]);
  });

  it("selects the default agent through a dropdown and persists it", async () => {
    native.detectAgents.mockResolvedValue([{ name: "claude", available: true }]);

    render(<AgentsSection />);
    await waitFor(() => expect(native.detectAgents).toHaveBeenCalled());

    const trigger = await screen.findByRole("combobox", { name: "Default Agent" });
    expect(trigger).toHaveTextContent("Auto");

    fireEvent.pointerDown(trigger, { pointerId: 1, button: 0 });
    fireEvent.click(trigger);
    fireEvent.click(await screen.findByRole("option", { name: "Claude" }));

    await waitFor(() => expect(loadAgentSettings().defaultAgentId).toBe("claude"));
    expect(trigger).toHaveTextContent("Claude");
  });

  it("only offers detected agents as default agent options", async () => {
    native.detectAgents.mockResolvedValue([{ name: "claude", available: true }]);

    render(<AgentsSection />);
    await waitFor(() => expect(native.detectAgents).toHaveBeenCalled());

    const trigger = await screen.findByRole("combobox", { name: "Default Agent" });
    fireEvent.pointerDown(trigger, { pointerId: 1, button: 0 });
    fireEvent.click(trigger);

    expect(await screen.findByRole("option", { name: "Auto" })).toBeInTheDocument();
    expect(screen.getByRole("option", { name: "None" })).toBeInTheDocument();
    expect(screen.getByRole("option", { name: "Claude" })).toBeInTheDocument();
    expect(screen.queryByRole("option", { name: "Codex" })).not.toBeInTheDocument();
  });

  it("marks a detected agent and counts it", async () => {
    native.detectAgents.mockResolvedValue([{ name: "claude", available: true }]);

    render(<AgentsSection />);

    expect(await screen.findByText("1 detected")).toBeInTheDocument();
    expect(screen.getAllByText("Detected")).toHaveLength(1);
  });

  it("registers a custom agent, persists it, and re-probes its command", async () => {
    render(<AgentsSection />);
    await waitFor(() => expect(native.detectAgents).toHaveBeenCalled());

    fireEvent.click(screen.getByRole("button", { name: "Add custom agent" }));
    fireEvent.change(screen.getByLabelText("Custom agent name"), {
      target: { value: "My Agent" },
    });
    fireEvent.change(screen.getByLabelText("Custom agent command"), {
      target: { value: "my-agent-cli" },
    });
    fireEvent.change(screen.getByLabelText("Custom agent arguments"), {
      target: { value: "--resume" },
    });
    fireEvent.click(screen.getByRole("button", { name: "Add Agent" }));

    await waitFor(() =>
      expect(loadAgentSettings().custom).toEqual([
        { name: "my-agent", command: "my-agent-cli", args: "--resume" },
      ]),
    );

    expect(screen.getByText("1 registered")).toBeInTheDocument();
    expect(screen.getByText("my-agent-cli --resume")).toBeInTheDocument();

    await waitFor(() => {
      const probed = native.detectAgents.mock.calls.at(-1)?.[0] as string[];
      expect(probed).toContain("my-agent-cli");
    });
  });

  it("blocks a custom agent that collides with a built-in name", async () => {
    render(<AgentsSection />);
    await waitFor(() => expect(native.detectAgents).toHaveBeenCalled());

    fireEvent.click(screen.getByRole("button", { name: "Add custom agent" }));
    fireEvent.change(screen.getByLabelText("Custom agent name"), {
      target: { value: "Claude" },
    });
    fireEvent.change(screen.getByLabelText("Custom agent command"), {
      target: { value: "claude" },
    });
    fireEvent.click(screen.getByRole("button", { name: "Add Agent" }));

    expect(await screen.findByRole("alert")).toHaveTextContent(
      "That name is reserved for a built-in agent.",
    );
    expect(loadAgentSettings().custom).toEqual([]);
  });

  it("removes a registered custom agent", async () => {
    render(<AgentsSection />);
    await waitFor(() => expect(native.detectAgents).toHaveBeenCalled());

    fireEvent.click(screen.getByRole("button", { name: "Add custom agent" }));
    fireEvent.change(screen.getByLabelText("Custom agent name"), {
      target: { value: "my-agent" },
    });
    fireEvent.change(screen.getByLabelText("Custom agent command"), {
      target: { value: "my-agent-cli" },
    });
    fireEvent.click(screen.getByRole("button", { name: "Add Agent" }));

    await waitFor(() => expect(loadAgentSettings().custom).toHaveLength(1));

    fireEvent.click(screen.getByRole("button", { name: "Remove My-agent" }));

    await waitFor(() => expect(loadAgentSettings().custom).toEqual([]));
    expect(screen.getByText("No custom agents registered yet.")).toBeInTheDocument();
  });

  it("toggle off persists via IPC and hides Prepare", async () => {
    native.getAgentIntegration.mockResolvedValue({ enabled: true });

    render(<AgentsSection />);

    const toggle = await screen.findByRole("switch", { name: "Agent state integration" });
    await waitFor(() => expect(toggle).toBeChecked());

    fireEvent.click(toggle);

    await waitFor(() => expect(native.setAgentIntegration).toHaveBeenCalledWith(false));
    // Turning the integration off must never remove installed files.
    expect(native.removeLocalAgentIntegration).not.toHaveBeenCalled();
  });

  it("older daemon shows takes-effect-after-restart note", async () => {
    native.setAgentIntegration.mockRejectedValue({
      code: "DAEMON_UPGRADE_REQUIRED",
      message: "daemon too old",
    });

    render(<AgentsSection />);

    const toggle = await screen.findByRole("switch", { name: "Agent state integration" });
    await waitFor(() => expect(toggle).toBeChecked());
    expect(screen.queryByText("Takes effect after Ferryx restarts")).toBeNull();

    fireEvent.click(toggle);

    expect(await screen.findByText("Takes effect after Ferryx restarts")).toBeInTheDocument();
    expect(native.setAgentIntegration).toHaveBeenCalledWith(false);
    // Turning the integration off must never remove installed files.
    expect(native.removeLocalAgentIntegration).not.toHaveBeenCalled();
  });

  it("saves each guard choice with the other one kept", async () => {
    render(<AgentsSection />);
    const opaque = await screen.findByRole("combobox", { name: "Commands the guard cannot read" });
    await waitFor(() => expect(opaque).toBeEnabled());
    fireEvent.pointerDown(opaque, { pointerId: 1, button: 0 });
    fireEvent.click(opaque);
    fireEvent.click(await screen.findByRole("option", { name: "Allow" }));
    await waitFor(() =>
      expect(native.setAgentGuard).toHaveBeenLastCalledWith({ mode: "enforce", opaqueShell: "allow" }),
    );

    const mode = screen.getByRole("combobox", { name: "Command guard" });
    await waitFor(() => expect(mode).toBeEnabled());
    fireEvent.pointerDown(mode, { pointerId: 1, button: 0 });
    fireEvent.click(mode);
    fireEvent.click(await screen.findByRole("option", { name: "Off" }));
    await waitFor(() =>
      expect(native.setAgentGuard).toHaveBeenLastCalledWith({ mode: "off", opaqueShell: "allow" }),
    );
    await waitFor(() => expect(mode).toBeEnabled());
    expect(opaque).toBeDisabled();
  });

  it("restores the guard choice when saving fails and locks it while the integration is off", async () => {
    native.setAgentGuard.mockRejectedValue({ code: "INTERNAL_ERROR", message: "rules file damaged" });
    render(<AgentsSection />);
    const mode = await screen.findByRole("combobox", { name: "Command guard" });
    await waitFor(() => expect(mode).toBeEnabled());
    fireEvent.pointerDown(mode, { pointerId: 1, button: 0 });
    fireEvent.click(mode);
    fireEvent.click(await screen.findByRole("option", { name: "Warn only" }));
    const alert = await screen.findByRole("alert");
    expect(alert.querySelector("span")).toHaveTextContent("Couldn't update the command guard settings.");
    expect(alert.querySelector("span")).not.toHaveTextContent("rules file damaged");
    expect(within(alert).getByTestId("error-detail")).toHaveTextContent("rules file damaged");
    expect(mode).toHaveTextContent("Enforce");

    fireEvent.click(screen.getByRole("switch", { name: "Agent state integration" }));
    await waitFor(() => expect(mode).toBeDisabled());
  });

  it("remove local shows removed and kept counts", async () => {
    native.removeLocalAgentIntegration.mockResolvedValue({
      removed: ["/home/u/.claude/settings.json", "/home/u/.codex/hooks.json"],
      keptModified: ["/home/u/.omp/hooks.json"],
      failed: [],
    });

    render(<AgentsSection />);
    await waitFor(() => expect(native.getAgentIntegration).toHaveBeenCalled());

    fireEvent.click(screen.getByRole("button", { name: "Remove from this computer" }));
    const dialog = await screen.findByRole("dialog", { name: "Remove agent integration" });
    expect(native.removeLocalAgentIntegration).not.toHaveBeenCalled();

    fireEvent.click(within(dialog).getByRole("button", { name: "Remove" }));

    expect(await screen.findByText("Removed 2, kept 1 modified")).toBeInTheDocument();
    expect(native.removeLocalAgentIntegration).toHaveBeenCalledTimes(1);
    expect(screen.queryByRole("dialog", { name: "Remove agent integration" })).toBeNull();
  });
});
