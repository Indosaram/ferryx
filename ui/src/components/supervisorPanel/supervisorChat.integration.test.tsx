// The real SupervisorChatSurface inside the desktop workspace on the fake chat transport: a send
// answered by the holder, and on a standby whose holder is unreachable, a send that queues in
// this machine's outbox while the holder banner counts it.
import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import { EMPTY_SNAPSHOT, resetLastUnifiedSupervisorForTest, setSupervisorSnapshotForTest } from "../../lib/supervisor";
import { createSupervisorChatClient } from "../../lib/supervisorChat";
import { createFakeChatTransport, type FakeChatTransport } from "../../lib/supervisorChatFake";
import type { ChatOp, SupervisorChatTransport, SupervisorThread } from "../../lib/supervisorChatTypes";
import type { SupervisorHubState } from "../../lib/supervisorModel";
import type { PanelActions } from "../../lib/supervisorPanel/actions";
import type { PanelSnapshot } from "../../lib/supervisorPanel/contract";
import { panelSnapshotFixture } from "../../lib/supervisorPanel/fixtures";
import { revokeDrafts } from "../../remote/chat/composer/draftStorage";
import { DesktopSupervisorWorkspace } from "./DesktopSupervisorWorkspace";
import { outboxCountText } from "./HolderBanner";
import { SupervisorPanelHost } from "./SupervisorPanelHost";

const NOW = Date.UTC(2026, 11, 16, 9, 30, 0);
const AT = "2026-12-16T00:00:00Z";

afterEach(() => {
  cleanup();
  revokeDrafts(window.localStorage);
  resetLastUnifiedSupervisorForTest();
  act(() => setSupervisorSnapshotForTest(EMPTY_SNAPSHOT));
});

function actionsMock(): PanelActions {
  return {
    answer: vi.fn(async () => ({ ok: true }) as const),
    setPaused: vi.fn(async () => ({ ok: true }) as const),
    setLanePaused: vi.fn(async () => ({ ok: true }) as const),
    converse: vi.fn(async () => ({ ok: true }) as const),
    stop: vi.fn(async () => ({ ok: true }) as const),
    undo: vi.fn(async () => ({ ok: true }) as const),
    turnOn: vi.fn(async () => ({ ok: true }) as const),
    openSession: vi.fn(),
  };
}

function thread(threadId: string, title: string, hostId: string): SupervisorThread {
  return {
    threadId,
    parentThreadId: null,
    title,
    projectBinding: null,
    workspacePath: null,
    hostId,
    harnessId: "mhc",
    modelOverride: null,
    permissionMode: "supervised",
    status: "active",
    childCount: 0,
    createdAt: AT,
    updatedAt: AT,
  };
}

/** The fake as a standby's daemon answers while the holder is unreachable: a send is queued in
 * this machine's outbox (`202 queued`) and the outbox announces the new count. */
function holderAwayTransport(fake: FakeChatTransport): SupervisorChatTransport {
  const run = async (op: ChatOp) => {
    if (op.op !== "sendTurn") return fake.run(op);
    fake.calls.push(op);
    const requestId = op.input.requestId ?? "req-queued";
    fake.state.outbox = [
      ...fake.state.outbox,
      { requestId, threadId: op.threadId, prompt: op.input.prompt, originMachineId: fake.state.machineId, createdAt: AT, state: "queued" },
    ];
    fake.emit({ kind: "outboxChanged", machineId: fake.state.machineId, queued: fake.state.outbox.length, failed: 0 });
    return { ok: true, value: { status: "queued", requestId, reason: "holder unreachable" } };
  };
  return { ...fake, run: run as unknown as SupervisorChatTransport["run"] };
}

async function sendInThread(threadId: string, prompt: string) {
  const rows = await screen.findAllByTestId("chat-thread-row");
  const row = rows.find((entry) => entry.getAttribute("data-thread-id") === threadId);
  expect(row).toHaveTextContent("Release notes");
  fireEvent.click(row as HTMLElement);
  fireEvent.change(screen.getByRole("textbox", { name: "Message Supervisor" }), { target: { value: prompt } });
  await act(async () => {
    fireEvent.click(screen.getByTestId("chat-send"));
  });
}

describe("supervisor chat in the desktop workspace (real surface, fake transport)", () => {
  it("lists the holder's threads, sends a turn and shows the holder's reply in the feed", async () => {
    const fake = createFakeChatTransport({ machineId: "mach-holder" });
    fake.state.threads = [thread("thr-1", "Release notes", "mach-holder")];
    render(
      <DesktopSupervisorWorkspace
        snapshot={panelSnapshotFixture}
        actions={actionsMock()}
        nowMs={NOW}
        chat={{ client: createSupervisorChatClient(fake) }}
      />,
    );
    const section = screen.getByTestId("supervisor-chat-surface");
    expect(within(section).getByTestId("chat-thread-sidebar")).toBeInTheDocument();

    await sendInThread("thr-1", "summarise the release");

    const feed = await within(section).findByRole("log", { name: "Turn feed" });
    await waitFor(() => expect(within(feed).getAllByTestId("chat-turn")).toHaveLength(2));
    const [user, reply] = within(feed).getAllByTestId("chat-turn");
    expect(user).toHaveAttribute("data-role", "user");
    expect(user).toHaveTextContent("summarise the release");
    expect(reply).toHaveAttribute("data-role", "assistant");
    expect(reply).toHaveTextContent("echo: summarise the release");
    const sends = fake.calls.filter((op) => op.op === "sendTurn");
    expect(sends).toHaveLength(1);
    expect(sends[0]?.op === "sendTurn" && sends[0].input.requestId).toMatch(/^req-/);
    expect(screen.queryByTestId("chat-queued-turn")).toBeNull();
  });

  it("carries the composer's effort and an attached image to the holder with the send", async () => {
    Object.assign(URL, { createObjectURL: vi.fn((file: File) => `blob:${file.name}`), revokeObjectURL: vi.fn() });
    const fake = createFakeChatTransport({ machineId: "mach-holder" });
    fake.state.harnesses = [
      {
        id: "codex",
        name: "Codex",
        kind: "codex",
        command: "codex",
        args: ["exec", "-"],
        defaultModel: "gpt-6-luna",
        models: [
          {
            id: "gpt-6-luna",
            name: "GPT-6-Luna",
            contextTokens: 272_000,
            images: true,
            efforts: ["low", "medium", "high", "xhigh", "max"],
            defaultEffort: "medium",
          },
        ],
        byok: { provider: null, envVar: null, configured: false },
        permissionMode: "supervised",
        enabled: true,
        available: true,
        createdAt: AT,
        updatedAt: AT,
      },
    ];
    fake.state.threads = [{ ...thread("thr-1", "Release notes", "mach-holder"), harnessId: "codex" }];
    render(
      <DesktopSupervisorWorkspace
        snapshot={panelSnapshotFixture}
        actions={actionsMock()}
        nowMs={NOW}
        chat={{ client: createSupervisorChatClient(fake) }}
      />,
    );
    const rows = await screen.findAllByTestId("chat-thread-row");
    fireEvent.click(rows.find((row) => row.getAttribute("data-thread-id") === "thr-1") as HTMLElement);
    await waitFor(() => expect(screen.getByTestId("chat-attach")).toBeEnabled());
    const diagram = new File(["GIF89a"], "diagram.gif", { type: "image/gif" });
    fireEvent.change(screen.getByTestId("chat-composer-file-input"), { target: { files: [diagram] } });

    await sendInThread("thr-1", "explain the diagram");

    await screen.findByText("echo: explain the diagram");
    const send = fake.calls.find((op): op is Extract<ChatOp, { op: "sendTurn" }> => op.op === "sendTurn");
    expect(send?.input.effortOverride).toBe("medium");
    expect(send?.input.attachments).toEqual([{ name: "diagram.gif", mime: "image/gif", data: btoa("GIF89a") }]);
    await waitFor(() => expect(screen.queryByTestId("chat-composer-attachment")).toBeNull());
  });

  it("queues a send on a standby with the holder unreachable and the banner counts it beside the queued turn", async () => {
    const hub: SupervisorHubState = {
      available: true,
      running: false,
      role: "standby",
      holderMachineId: "pro",
      holderLabel: "MacBook Pro",
      holderPaired: true,
      holderPairing: "paired",
      holderView: { reachedAtMs: NOW - 300_000, error: { code: "SUPERVISOR_UNAVAILABLE", message: "" } },
      adoptable: [],
    };
    act(() => setSupervisorSnapshotForTest({ ...EMPTY_SNAPSHOT, hub }));
    const fake = createFakeChatTransport({ machineId: "mach-standby" });
    fake.state.threads = [thread("thr-1", "Release notes", "pro")];
    const holderPanel: PanelSnapshot = { ...panelSnapshotFixture };
    render(
      <SupervisorPanelHost
        onFocusSession={vi.fn()}
        load={vi.fn(() => Promise.resolve(holderPanel))}
        subscribe={() => Promise.resolve(() => undefined)}
        actionsFor={({ openSession }) => ({ ...actionsMock(), openSession })}
        now={() => NOW}
        loadTranscript={async (cursor) => ({ messages: [], nextCursor: cursor, hasMore: false })}
        loadPrs={async () => ({ prs: [], outage: null, refreshedAtMs: NOW })}
        refreshHub={vi.fn(async () => undefined)}
        adoptArchived={vi.fn(async () => ({ kind: "ok" as const, value: {} }))}
        layout="workspace"
        chatClient={createSupervisorChatClient(holderAwayTransport(fake))}
      />,
    );
    const banner = await screen.findByTestId("supervisor-holder-banner");
    expect(within(banner).queryByTestId("supervisor-holder-outbox")).toBeNull();

    await sendInThread("thr-1", "ship it when you're back");

    const queued = await screen.findAllByTestId("chat-queued-turn");
    expect(queued.some((row) => row.textContent?.includes("ship it when you're back"))).toBe(true);
    expect(queued[0]).toHaveTextContent("Queued, will be delivered automatically");
    const count = await within(screen.getByTestId("supervisor-holder-banner")).findByTestId("supervisor-holder-outbox");
    expect(count).toHaveAttribute("data-count", "1");
    expect(count).toHaveTextContent(outboxCountText(1));
    expect(screen.queryAllByTestId("chat-turn")).toHaveLength(0);
  });
});
