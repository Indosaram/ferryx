import { act, cleanup, fireEvent, render, screen, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import { EMPTY_SNAPSHOT, setSupervisorSnapshotForTest } from "../../lib/supervisor";
import {
  createSupervisorChatClient,
  SUPERVISOR_STANDBY,
  type ChatResult,
  type DiscoveredHarness,
  type HarnessDiscovery,
  type HarnessView,
  type SupervisorChatTransport,
} from "../../lib/supervisorChat";
import { RECONNECT_RETRY_MS } from "../../lib/supervisorConnection";
import { createFakeChatTransport } from "../../lib/supervisorChatFake";
import { KEYS_STAY_LOCAL } from "./HarnessSetup";
import { SupervisorStep } from "./SupervisorStep";

const ipc = vi.hoisted(() => ({ invoke: vi.fn() }));
vi.mock("@tauri-apps/api/core", async (importOriginal) => ({
  ...(await importOriginal<typeof import("@tauri-apps/api/core")>()),
  invoke: ipc.invoke,
}));

const setup = (nextAction: string) => ({
  core: { harness: "codex", available: true, reason: null, fallback: null },
  owner: null,
  projects: 0,
  intake: { unifiedOpen: false, legacy: "open", origin: "upgrade", legacyHistory: true },
  autoCutover: true,
  memoryImport: { enabled: false, sessions: 0, turns: 0, lastAt: null },
  adoptable: 0,
  nextAction,
});

function daemon(nextAction: string, hub: Record<string, unknown> = { role: "holder" }) {
  const status = setup(nextAction);
  ipc.invoke.mockImplementation(async (command: string) => {
    switch (command) {
      case "cmd_supervisor_setup_status":
      case "cmd_supervisor_setup_run":
        return status;
      case "cmd_supervisor_snapshot":
        return { hub: { available: true, running: true, ...hub }, lanes: [], watched: [], actions: [], setup: status };
      default:
        throw { code: "UNKNOWN_COMMAND", message: command, details: null };
    }
  });
}

const claude: DiscoveredHarness = {
  kind: "claude_code",
  suggestedId: "claude",
  displayName: "Claude Code",
  command: "claude",
  available: true,
  resolvedPath: "/usr/local/bin/claude",
  defaultArgs: ["-p"],
  byok: { provider: "anthropic", envVar: "ANTHROPIC_API_KEY", configured: true },
};
const codex: DiscoveredHarness = {
  kind: "codex",
  suggestedId: "codex",
  displayName: "Codex",
  command: "codex",
  available: true,
  resolvedPath: "/usr/local/bin/codex",
  defaultArgs: [],
  byok: { provider: "openai", envVar: "OPENAI_API_KEY", configured: false },
};
const opencode: DiscoveredHarness = {
  kind: "opencode",
  suggestedId: "opencode",
  displayName: "OpenCode",
  command: "opencode",
  available: false,
  resolvedPath: null,
  defaultArgs: [],
  byok: null,
};

const registeredClaude: HarnessView = {
  id: "claude",
  name: "Claude Code",
  kind: "claude_code",
  command: "claude",
  args: ["-p"],
  defaultModel: null,
  byok: { provider: "anthropic", envVar: "ANTHROPIC_API_KEY", configured: true },
  permissionMode: "supervised",
  enabled: true,
  available: true,
  createdAt: "2026-12-16T00:00:00Z",
  updatedAt: "2026-12-16T00:00:00Z",
};

/** The fake chat transport, answering discovery with `discover` (the hub's own fake lists none). */
function chatWith(discover: ChatResult<HarnessDiscovery>, harnesses: HarnessView[] = []) {
  const fake = createFakeChatTransport({ machineId: "m-holder" });
  fake.state.harnesses = harnesses;
  const run: SupervisorChatTransport["run"] = async (op) => (op.op === "discoverHarnesses" ? (discover as never) : fake.run(op));
  return { fake, client: createSupervisorChatClient({ ...fake, run }) };
}

const found = (candidates: DiscoveredHarness[]): ChatResult<HarnessDiscovery> => ({ ok: true, value: { candidates, machineId: "m-holder" } });

async function renderStep(props: Partial<Parameters<typeof SupervisorStep>[0]> & Pick<Parameters<typeof SupervisorStep>[0], "chat">) {
  const onReady = vi.fn();
  let view!: ReturnType<typeof render>;
  await act(async () => {
    view = render(<SupervisorStep projects={[{ name: "ferryx", path: "/code/ferryx" }]} onReady={onReady} {...props} />);
  });
  await screen.findByTestId("onboarding-supervisor");
  return { ...view, onReady };
}

afterEach(() => {
  cleanup();
  ipc.invoke.mockReset();
  setSupervisorSnapshotForTest(EMPTY_SNAPSHOT);
});

describe("SupervisorStep harness discovery", () => {
  it("lists discovered CLIs with logos and key readiness, and registers one in a click", async () => {
    daemon("create_owner");
    const { fake, client } = chatWith(found([claude, codex, opencode]));
    const { onReady } = await renderStep({ chat: client });

    const claudeRow = await screen.findByTestId("onboarding-harness-claude");
    expect(within(claudeRow).getByTestId("onboarding-harness-logo")).toBeInTheDocument();
    expect(claudeRow).toHaveTextContent("Installed");
    const opencodeRow = screen.getByTestId("onboarding-harness-opencode");
    expect(opencodeRow).toHaveTextContent("Not found");
    expect(within(opencodeRow).queryByRole("button")).toBeNull();

    expect(screen.getByTestId("onboarding-harness-keys")).toHaveTextContent(KEYS_STAY_LOCAL);
    expect(screen.getByTestId("onboarding-harness-key-claude")).toHaveTextContent("ANTHROPIC_API_KEY");
    expect(screen.getByTestId("onboarding-harness-key-claude")).toHaveTextContent("Configured");
    expect(screen.getByTestId("onboarding-harness-key-codex")).toHaveTextContent("OPENAI_API_KEY");
    expect(screen.getByTestId("onboarding-harness-key-codex")).toHaveTextContent("Set it in your shell");
    expect(screen.queryByTestId("onboarding-harness-key-opencode")).toBeNull();

    expect(screen.queryByTestId("onboarding-harness-lease")).toBeNull();
    expect(screen.getByTestId("setup-checklist-harness")).toHaveAttribute("data-state", "pending");
    expect(screen.getByTestId("onboarding-supervisor-run")).toBeInTheDocument();
    expect(onReady).not.toHaveBeenCalled();

    await act(async () => {
      fireEvent.click(screen.getByTestId("onboarding-harness-register-claude"));
    });

    expect(fake.calls.filter((op) => op.op === "upsertHarness")).toEqual([
      {
        op: "upsertHarness",
        input: {
          id: "claude",
          name: "Claude Code",
          kind: "claude_code",
          command: "claude",
          args: ["-p"],
          byokProvider: "anthropic",
          byokEnvVar: "ANTHROPIC_API_KEY",
        },
      },
    ]);
    expect(screen.getByTestId("onboarding-harness-claude")).toHaveTextContent("Registered");
    expect(screen.queryByTestId("onboarding-harness-register-claude")).toBeNull();
    expect(screen.queryByTestId("setup-checklist-harness")).toBeNull();
    expect(onReady).toHaveBeenCalledTimes(1);
    // The legacy setup path stays while the daemon still reports its steps.
    expect(screen.getByTestId("onboarding-supervisor-run")).toBeInTheDocument();
  });

  it("never asks for a key: no password field and no input labelled for a key, token or secret", async () => {
    daemon("create_owner");
    const { client } = chatWith(found([opencode]));
    const { container } = await renderStep({ chat: client });
    await screen.findByTestId("onboarding-harness-none");

    const inputs = [...container.querySelectorAll("input")];
    expect(inputs.length).toBeGreaterThan(0);
    expect(container.querySelectorAll('input[type="password"]')).toHaveLength(0);
    for (const input of inputs) {
      expect(["checkbox", "text"]).toContain(input.type);
      const label = input.closest("label")?.textContent ?? input.getAttribute("aria-label") ?? "";
      expect(label).not.toMatch(/key|token|secret|password/i);
      expect(input.getAttribute("autocomplete") ?? "").not.toMatch(/password/i);
    }
  });

  it("offers install hints and a custom command when no CLI is found", async () => {
    daemon("create_owner");
    const { fake, client } = chatWith(found([{ ...claude, available: false, resolvedPath: null }, opencode]));
    const { onReady } = await renderStep({ chat: client });

    const none = await screen.findByTestId("onboarding-harness-none");
    expect(none).toHaveTextContent("No agent CLI was found");
    expect(none).toHaveTextContent("claude.ai/install");
    expect(screen.queryByTestId("onboarding-harness-register-claude")).toBeNull();

    fireEvent.change(screen.getByLabelText("Name"), { target: { value: "My agent" } });
    fireEvent.change(screen.getByLabelText("Command"), { target: { value: " my-agent " } });
    await act(async () => {
      fireEvent.click(screen.getByRole("button", { name: "Register command" }));
    });

    expect(fake.calls.filter((op) => op.op === "upsertHarness")).toEqual([
      { op: "upsertHarness", input: { name: "My agent", kind: "custom", command: "my-agent" } },
    ]);
    expect(onReady).toHaveBeenCalledTimes(1);
  });

  it("omits lease wording even on a standby machine", async () => {
    daemon("none", { role: "standby", holderMachineId: "m-holder", holderLabel: "Studio" });
    const { client } = chatWith(found([claude]), [registeredClaude]);
    const { onReady } = await renderStep({ chat: client });

    await screen.findByTestId("onboarding-harness-claude");
    expect(screen.getByTestId("onboarding-harness")).toHaveTextContent("Agent CLI the supervisor runs");
    expect(screen.getByTestId("onboarding-harness")).not.toHaveTextContent(/lease|found on Studio/i);
    expect(screen.queryByTestId("onboarding-harness-lease")).toBeNull();
    expect(screen.queryByTestId("onboarding-harness-takeover")).toBeNull();
    expect(onReady).toHaveBeenCalledTimes(1);
  });

  it("fires onReady once when legacy setup finishes and no harness is registered", async () => {
    daemon("none");
    const { client } = chatWith(found([claude]));
    const { onReady } = await renderStep({ chat: client });
    await screen.findByTestId("onboarding-harness-claude");
    expect(onReady).toHaveBeenCalledTimes(1);

    await act(async () => {
      fireEvent.click(screen.getByTestId("onboarding-harness-register-claude"));
    });
    expect(onReady).toHaveBeenCalledTimes(1);
  });

  it("shows only a spinner when discovery cannot reach the holder, and keeps the setup step", async () => {
    daemon("create_owner", { role: "standby", holderLabel: "Studio" });
    const refused: ChatResult<HarnessDiscovery> = {
      ok: false,
      error: { code: SUPERVISOR_STANDBY, message: "held elsewhere", status: null, holderMachineId: "m-holder", holderLabel: "Studio" },
    };
    const { client } = chatWith(refused);
    await renderStep({ chat: client });

    expect(await screen.findByTestId("supervisor-reconnecting")).toBeInTheDocument();
    expect(screen.queryByTestId("onboarding-harness-unavailable")).toBeNull();
    expect(screen.getByTestId("onboarding-supervisor-run")).toBeInTheDocument();
  });

  it("shows only a spinner when a registration cannot reach the holder, and does not report ready", async () => {
    daemon("create_owner");
    const { fake, client } = chatWith(found([claude]));
    const { onReady } = await renderStep({ chat: client });
    await screen.findByTestId("onboarding-harness-claude");
    fake.failNext("upsertHarness", { code: SUPERVISOR_STANDBY, message: "held elsewhere", holderLabel: "Studio" });

    await act(async () => {
      fireEvent.click(screen.getByTestId("onboarding-harness-register-claude"));
    });

    expect(screen.getByTestId("supervisor-reconnecting")).toBeInTheDocument();
    expect(screen.queryByTestId("onboarding-harness-error")).toBeNull();
    expect(onReady).not.toHaveBeenCalled();
  });

  it("shows a reconnecting spinner and retries setup status on connection errors", async () => {
    vi.useFakeTimers();
    try {
      let calls = 0;
      const readyStatus = setup("create_owner");
      ipc.invoke.mockImplementation(async (command: string) => {
        if (command === "cmd_supervisor_setup_status") {
          calls += 1;
          if (calls === 1) throw { code: "DAEMON_UNAVAILABLE", message: "socket gone", details: null };
          return readyStatus;
        }
        return { hub: { available: true, running: true }, lanes: [], watched: [], actions: [] };
      });
      const { client } = chatWith(found([claude]));
      await act(async () => {
        render(<SupervisorStep projects={[{ name: "ferryx", path: "/code/ferryx" }]} onReady={vi.fn()} chat={client} />);
      });

      const unknown = screen.getByTestId("onboarding-supervisor-unknown");
      expect(within(unknown).getByTestId("supervisor-reconnecting")).toBeInTheDocument();
      expect(unknown).not.toHaveTextContent(/DAEMON_UNAVAILABLE|socket gone/);

      await act(async () => {
        await vi.advanceTimersByTimeAsync(RECONNECT_RETRY_MS);
      });

      expect(screen.getByTestId("onboarding-supervisor")).toBeInTheDocument();
      expect(calls).toBe(2);
    } finally {
      vi.useRealTimers();
    }
  });

  it("hides raw load errors when setup status is unsupported", async () => {
    ipc.invoke.mockImplementation(async (command: string) => {
      if (command === "cmd_supervisor_setup_status") {
        throw { code: "UNKNOWN_COMMAND", message: "no such command", details: null };
      }
      return { hub: { available: true, running: true }, lanes: [], watched: [], actions: [] };
    });
    const { client } = chatWith(found([claude]));
    await act(async () => {
      render(<SupervisorStep projects={[{ name: "ferryx", path: "/code/ferryx" }]} onReady={vi.fn()} chat={client} />);
    });

    const unknown = screen.getByTestId("onboarding-supervisor-unknown");
    expect(unknown).toHaveTextContent("This version of the background service does not report supervisor setup yet.");
    expect(unknown).not.toHaveTextContent(/UNKNOWN_COMMAND|no such command/);
  });
});
