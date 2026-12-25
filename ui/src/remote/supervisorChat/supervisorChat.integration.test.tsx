// The real SupervisorChatSurface on the phone surfaces (PhoneSupervisorHome, WidePanel) over each
// machine's device routes answered by the fake chat transport; the chat deep-link chain RemoteApp
// uses (useDecisionDeepLink -> chatThreadId -> panel -> open thread); and the Session screen's
// strip naming the panel's thread and queue.
import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { createFakeChatTransport, type FakeChatTransport } from "../../lib/supervisorChatFake";
import type { ChatOp, MemoryScope, SupervisorThread, SupervisorTurn } from "../../lib/supervisorChatTypes";
import type { PanelActions } from "../../lib/supervisorPanel/actions";
import { panelSnapshotFixture } from "../../lib/supervisorPanel/fixtures";
import type { VoiceCallPort } from "../../lib/voiceCall";
import { revokeDrafts } from "../chat/composer/draftStorage";
import { NATIVE_OPEN_URL_EVENT, useDecisionDeepLink } from "../decisionDeepLink";
import { SupervisorSessionStrip } from "../home/SupervisorSessionStrip";
import type { SupervisorFetch, SupervisorHttpResponse } from "../remoteSupervisor";
import { PhoneSupervisorHome } from "../supervisorPanel/PhoneSupervisorHome";
import { WidePanel } from "../supervisorPanel/WidePanel";
import type { PhoneChatInputs } from "./PhoneChatPanel";
import { publishPhoneChatPresence, usePhoneChatPresence } from "./phoneChatPresence";

const NOW = Date.UTC(2026, 11, 16, 9, 30, 0);
const AT = "2026-12-16T00:00:00Z";
const BASE = "/api/v1/supervisor";
const CHAT_LINK = "/?panel=chat&thread=thr-123";

type Machine = { readonly machineId: string; readonly label: string; readonly fake: FakeChatTransport; up: boolean; readonly queues: boolean };

function machine(machineId: string, label: string, options: { queues?: boolean } = {}): Machine {
  return { machineId, label, fake: createFakeChatTransport({ kind: "phone", machineId }), up: true, queues: options.queues ?? false };
}

const json = (status: number, value: unknown): SupervisorHttpResponse => ({ status, body: JSON.stringify(value) });

/** The device op a request names: the inverse of `phoneChatRoute` for the routes the panel uses. */
function opFor(method: string, path: string, body: unknown): ChatOp | null {
  const url = new URL(path, "https://device.test");
  const rest = url.pathname.startsWith(BASE) ? url.pathname.slice(BASE.length) : null;
  if (rest === null) return null;
  const q = url.searchParams;
  const parts = rest.split("/").filter(Boolean).map(decodeURIComponent);
  const key = `${method} ${parts.map((part, at) => (at > 0 && ["threads", "memories", "outbox"].includes(parts[at - 1] ?? "") ? ":id" : part)).join("/")}`;
  const input = body as never;
  switch (key) {
    case "GET chat/threads":
      return { op: "listThreads", query: { topLevelOnly: q.get("topLevelOnly") === "true" || undefined, parentThreadId: q.get("parentThreadId") ?? undefined } };
    case "POST chat/threads":
      return { op: "createThread", input };
    case "GET chat/threads/:id":
      return { op: "threadDetail", threadId: parts[2] ?? "" };
    case "GET chat/threads/:id/events":
      return { op: "threadEvents", threadId: parts[2] ?? "" };
    case "POST chat/threads/:id/turns":
      return { op: "sendTurn", threadId: parts[2] ?? "", input };
    case "GET harnesses":
      return { op: "listHarnesses" };
    case "GET runtime-stamps":
      return { op: "runtimeStamps" };
    case "GET memories":
      return { op: "queryMemories", query: { q: q.get("q") ?? undefined, scope: (q.get("scope") as MemoryScope | null) ?? undefined } };
    case "POST memories":
      return { op: "putMemory", input };
    case "DELETE memories/:id":
      return { op: "forgetMemory", memoryId: parts[1] ?? "" };
    case "GET chat/outbox":
      return { op: "outboxList" };
    case "DELETE chat/outbox/:id":
      return { op: "outboxDiscard", requestId: parts[2] ?? "" };
    default:
      return null;
  }
}

/** One machine's authenticated device fetch, answered by its fake. A machine that is down throws
 * like a closed tunnel; a queueing standby answers a send with `202 queued` into its outbox. */
function deviceFetch(target: Machine): SupervisorFetch {
  return async (path, init) => {
    if (!target.up) throw new Error("tunnel closed");
    const method = init?.method ?? "GET";
    const op = opFor(method, path, init?.body ? JSON.parse(init.body) : undefined);
    if (!op) return json(404, { error: { code: "NOT_FOUND", message: `${method} ${path}` } });
    if (op.op === "sendTurn" && target.queues) {
      const requestId = op.input.requestId ?? "req-queued";
      const { fake } = target;
      fake.state.outbox = [
        ...fake.state.outbox,
        { requestId, threadId: op.threadId, prompt: op.input.prompt, originMachineId: target.machineId, createdAt: AT, state: "queued" },
      ];
      return json(202, { status: "queued", requestId, reason: "holder unreachable" });
    }
    const result = await target.fake.run(op);
    if (result.ok) return json(200, result.value);
    const status = result.error.code === "NOT_FOUND" ? 404 : 409;
    return json(status, { error: { code: result.error.code, message: result.error.message } });
  };
}

function inputs(machines: readonly Machine[], holderMachineId: string): PhoneChatInputs {
  const fetchers = new Map(machines.map((entry) => [entry.machineId, deviceFetch(entry)]));
  return {
    machines: machines.map((entry) => ({ machineId: entry.machineId, label: entry.label, state: "ok", snapshot: null, error: null })),
    holderMachineId,
    fetchFor: (machineId) => fetchers.get(machineId) ?? null,
    bus: { subscribe: vi.fn(() => () => {}) },
  };
}

function seedThread(fake: FakeChatTransport, threadId: string, title: string) {
  const thread: SupervisorThread = {
    threadId,
    parentThreadId: null,
    title,
    projectBinding: null,
    workspacePath: null,
    hostId: fake.state.machineId,
    harnessId: "mhc",
    modelOverride: null,
    permissionMode: "supervised",
    status: "active",
    childCount: 0,
    createdAt: AT,
    updatedAt: AT,
  };
  const turn = (turnId: string, role: SupervisorTurn["role"], content: string): SupervisorTurn => ({
    turnId,
    threadId,
    role,
    content,
    status: "completed",
    stampId: null,
    stamp: null,
    recalledMemoryIds: [],
    durationMs: null,
    error: null,
    createdAt: AT,
  });
  fake.state.threads = [...fake.state.threads, thread];
  fake.state.turns = [...fake.state.turns, turn(`${threadId}-u`, "user", "draft the notes"), turn(`${threadId}-a`, "assistant", "Drafted three sections.")];
}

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

/** The Session screen's strip as RemoteApp wires it: its chat line from the panel's presence. */
function SessionStrip() {
  const chat = usePhoneChatPresence();
  return <SupervisorSessionStrip state={{ kind: "watching" }} now={NOW} onSetPaused={vi.fn()} onFocusInput={vi.fn()} chat={chat} />;
}

/** RemoteApp's deep-link chain: the link becomes a focus, a chat focus becomes the panel's thread. */
function DeepLinkedWidePanel({ chat }: { readonly chat: PhoneChatInputs }) {
  const focus = useDecisionDeepLink().focus;
  const chatThreadId = focus?.panel === "chat" ? (focus.threadId ?? null) : null;
  return (
    <WidePanel state={{ kind: "ready", snapshot: panelSnapshotFixture }} now={NOW} actions={actionsMock()} chat={chat} chatThreadId={chatThreadId} />
  );
}

const feed = () => screen.findByRole("log", { name: "Turn feed" });

async function send(prompt: string) {
  fireEvent.change(screen.getByRole("textbox", { name: "Message Supervisor" }), { target: { value: prompt } });
  await act(async () => {
    fireEvent.click(screen.getByTestId("chat-send"));
  });
}

beforeEach(() => {
  window.history.replaceState(null, "", "/");
});

afterEach(() => {
  cleanup();
  revokeDrafts(window.localStorage);
  window.history.replaceState(null, "", "/");
  act(() => publishPhoneChatPresence(null));
});

describe("supervisor chat on the phone surfaces (real surface, fake device routes)", () => {
  it("opens the linked thread on the phone home, runs a turn on the holder and names it in the session strip", async () => {
    const holder = machine("mach-studio", "Mac Studio");
    const standby = machine("mach-mini", "Mac mini", { queues: true });
    seedThread(holder.fake, "thr-123", "Release notes");
    render(
      <>
        <PhoneSupervisorHome
          state={{ kind: "ready", snapshot: panelSnapshotFixture }}
          now={NOW}
          actions={actionsMock()}
          onRefresh={vi.fn()}
          chat={inputs([holder, standby], holder.machineId)}
          chatThreadId="thr-123"
        />
        <SessionStrip />
      </>,
    );
    const panel = screen.getByTestId("phone-chat-panel");
    expect(panel).toHaveAttribute("data-variant", "phone");
    expect(within(panel).getByTestId("supervisor-chat-surface")).toBeInTheDocument();
    // Active thread hides PhoneHomeHeader so there is only one top bar; pending decisions live in DockedDecisionShelf.
    expect(screen.queryByTestId("phone-home-header")).toBeNull();
    const shelf = screen.getByTestId("decision-shelf");
    expect((await feed()).contains(shelf)).toBe(false);
    expect(within(shelf).getByTestId("decision-shelf-pager")).toHaveTextContent("1 of 2");
    // The phone screen is only the chat: a reachable holder needs no route chip.
    expect(within(panel).queryByTestId("phone-chat-route")).toBeNull();
    await waitFor(async () => expect(within(await feed()).getAllByTestId("chat-turn")).toHaveLength(2));
    expect(within(await feed()).getAllByTestId("chat-turn")[1]).toHaveTextContent("Drafted three sections.");
    await waitFor(() => expect(screen.getByTestId("supervisor-strip-chat")).toHaveTextContent("Chat: Release notes"));

    await send("add the upgrade note");

    await waitFor(async () => expect(within(await feed()).getAllByTestId("chat-turn")).toHaveLength(4));
    expect(within(await feed()).getAllByTestId("chat-turn")[3]).toHaveTextContent("echo: add the upgrade note");
    expect(holder.fake.calls.filter((op) => op.op === "sendTurn")).toHaveLength(1);
    expect(standby.fake.calls.filter((op) => op.op === "sendTurn")).toHaveLength(0);
    expect(screen.queryByTestId("chat-queued-turn")).toBeNull();
    expect(screen.getByTestId("supervisor-strip-chat")).not.toHaveTextContent("queued");

    // Navigating back to the thread list restores PhoneHomeHeader cleanly.
    fireEvent.click(screen.getByTestId("chat-back-to-threads"));
    expect(await screen.findByTestId("phone-home-header")).toBeInTheDocument();
  });

  it("delivers lease news and an unreachable holder as supervisor messages in the chat, with nothing above it", async () => {
    const holder = machine("mach-studio", "Mac Studio");
    const standby = machine("mach-mini", "Mac mini", { queues: true });
    seedThread(holder.fake, "thr-123", "Release notes");
    holder.up = false;
    render(
      <PhoneSupervisorHome
        state={{ kind: "ready", snapshot: panelSnapshotFixture }}
        now={NOW}
        actions={actionsMock()}
        onRefresh={vi.fn()}
        chat={inputs([holder, standby], holder.machineId)}
        chatThreadId="thr-123"
        notices={[{ key: "unreachable-hosts:mach-studio", tone: "warning", body: <p>The supervisor cannot reach Mac mini.</p> }]}
      />,
    );
    const panel = screen.getByTestId("phone-chat-panel");
    const events = async () => within(await feed()).getAllByTestId("chat-feed-event");
    await waitFor(async () => expect((await events()).some((event) => event.textContent?.includes("The supervisor cannot reach Mac mini."))).toBe(true));
    const lease = (await events()).find((event) => event.textContent?.includes("The supervisor cannot reach Mac mini."))!;
    expect(within(lease).getByTestId("supervisor-notice")).toHaveAttribute("data-notice", "unreachable-hosts:mach-studio");
    await waitFor(async () => expect(within(await feed()).getByTestId("phone-chat-route")).toHaveTextContent("I can't reach Mac Studio right now."));
    // Nothing but the chat: no route chip, no banner strip above the conversation.
    expect(within(panel).getAllByTestId("phone-chat-route")).toHaveLength(1);
    expect(screen.queryByTestId("supervisor-lease")).toBeNull();
  });

  it("queues a send on the standby once the holder is unreachable, and the pill, the turn and the strip name the queue", async () => {
    const holder = machine("mach-studio", "Mac Studio");
    const standby = machine("mach-mini", "Mac mini", { queues: true });
    seedThread(holder.fake, "thr-123", "Release notes");
    render(
      <>
        <WidePanel
          state={{ kind: "ready", snapshot: panelSnapshotFixture }}
          now={NOW}
          actions={actionsMock()}
          chat={inputs([holder, standby], holder.machineId)}
          chatThreadId="thr-123"
        />
        <SessionStrip />
      </>,
    );
    expect(screen.getByTestId("phone-chat-panel")).toHaveAttribute("data-variant", "wide");
    expect(screen.getByTestId("mobile-chat-workspace")).toHaveAttribute("data-chat-density", "desktop");
    expect(screen.queryByTestId("supervisor-panel-surface")).toBeNull();
    expect(screen.queryByTestId("phone-chat-open-memory")).toBeNull();
    expect(screen.getAllByTestId("chat-memory-button")).toHaveLength(1);
    const wideShelf = screen.getByTestId("decision-shelf");
    expect((await feed()).contains(wideShelf)).toBe(false);
    await waitFor(async () => expect(within(await feed()).getAllByTestId("chat-turn")).toHaveLength(2));

    holder.up = false;
    await send("ship it when you're back");

    const route = screen.getByTestId("phone-chat-route");
    await waitFor(() => expect(route).toHaveTextContent("Mac Studio unreachable · 1 queued on Mac mini"));
    expect(route).toHaveAttribute("data-reachable", "false");
    const queued = await screen.findAllByTestId("chat-queued-turn");
    const row = queued.find((entry) => entry.textContent?.includes("ship it when you're back"));
    expect(row).toBeDefined();
    expect(row).toHaveTextContent("Queued, will be delivered automatically");
    expect(row).toHaveTextContent("Mac mini");
    expect(standby.fake.state.outbox).toHaveLength(1);
    expect(holder.fake.state.turns).toHaveLength(2);
    await waitFor(() => expect(screen.getByTestId("supervisor-strip-chat")).toHaveTextContent("Chat: Release notes · 1 queued on Mac mini"));
  });

  // RemoteApp keys the panel by the bot and the computer that serves it: none does while the link is down.
  it("keeps the thread and the message being written while the link to the holder is down, and queues it", async () => {
    const holder = machine("mach-studio", "Mac Studio");
    const standby = machine("mach-mini", "Mac mini", { queues: true });
    seedThread(holder.fake, "thr-latest", "Latest thread");
    seedThread(holder.fake, "thr-older", "Older thread");
    const chat = { ...inputs([holder, standby], holder.machineId), botId: "work" };
    const panel = (servingId: string) => (
      <WidePanel key={`work@${servingId}`} state={{ kind: "ready", snapshot: panelSnapshotFixture }} now={NOW} actions={actionsMock()} chat={chat} />
    );
    const picker = () => screen.getByTestId("chat-thread-picker");
    const composer = () => screen.getByRole("textbox", { name: "Message Supervisor" });
    const view = render(panel(holder.machineId));
    await waitFor(() => expect(picker()).toHaveTextContent("Latest thread"));
    fireEvent.click(picker());
    fireEvent.click(within(screen.getByTestId("chat-thread-picker-menu")).getByText("Older thread"));
    await waitFor(() => expect(picker()).toHaveTextContent("Older thread"));
    fireEvent.change(composer(), { target: { value: "half a message" } });

    holder.up = false;
    view.rerender(panel(""));
    expect(composer()).toHaveValue("half a message");
    await send("the whole message");
    await waitFor(() => expect(standby.fake.state.outbox.map((entry) => [entry.threadId, entry.prompt])).toEqual([["thr-older", "the whole message"]]));
    fireEvent.change(composer(), { target: { value: "one more thing" } });

    holder.up = true;
    view.rerender(panel(holder.machineId));
    await waitFor(() => expect(picker()).toHaveTextContent("Older thread"));
    expect(composer()).toHaveValue("one more thing");
  });

  // The panel has nothing to show until the computer now serving the bot answers.
  describe.each(["wide", "phone"] as const)("with a loading panel in between (%s)", (surface) => {
    async function readOlder() {
      const holder = machine("mach-studio", "Mac Studio");
      seedThread(holder.fake, "thr-latest", "Latest thread");
      seedThread(holder.fake, "thr-older", "Older thread");
      const base = { ...inputs([holder], holder.machineId), botId: "work" };
      const panel = (serving: string, ready: boolean) => {
        const props = {
          state: ready
            ? { kind: "ready" as const, snapshot: { ...panelSnapshotFixture, decisions: [], handling: [] } }
            : { kind: "loading" as const },
          now: NOW,
          actions: actionsMock(),
          chat: { ...base, serving: { botId: "work", key: serving } },
        };
        return surface === "wide" ? <WidePanel key={serving} {...props} /> : <PhoneSupervisorHome key={serving} {...props} onRefresh={vi.fn()} />;
      };
      const title = () => within(screen.getByTestId("chat-main-panel")).getByRole("heading", { level: 2 });
      const view = render(panel("studio up", true));
      await waitFor(() => expect(title()).toHaveTextContent("Latest thread"));
      if (surface === "wide") fireEvent.click(screen.getByTestId("chat-thread-picker"));
      else fireEvent.click(screen.getByTestId("chat-back-to-threads"));
      const rows = await screen.findAllByTestId("chat-thread-row");
      fireEvent.click(rows.find((row) => row.dataset.threadId === "thr-older")!);
      await waitFor(() => expect(title()).toHaveTextContent("Older thread"));
      const load = (serving: string) => {
        view.rerender(panel(serving, false));
        expect(screen.queryByTestId("supervisor-chat-surface")).toBeNull();
      };
      return { title, load, show: (serving: string) => view.rerender(panel(serving, true)), away: () => view.rerender(<div />) };
    }

    it.each([
      ["the holder changes", ["laptop up"]],
      ["the link drops", ["studio down"]],
      ["the link drops and returns", ["studio down", "studio up"]],
    ])("keeps the thread being read when %s", async (_what, steps) => {
      const { title, load, show } = await readOlder();
      for (const serving of steps) {
        load(serving);
        show(serving);
        await waitFor(() => expect(title()).toHaveTextContent("Older thread"));
      }
    });

    it("keeps it when no chat was shown until the link returned", async () => {
      const { title, load, show } = await readOlder();
      load("studio down");
      load("studio up");
      show("studio up");
      await waitFor(() => expect(title()).toHaveTextContent("Older thread"));
    });

    it("opens the latest thread after a tab switch", async () => {
      const { title, load, show, away } = await readOlder();
      away();
      load("studio up");
      show("studio up");
      await waitFor(() => expect(title()).toHaveTextContent("Latest thread"));
    });
  });

  it("opens the thread a chat push cold-launched the page on, and strips the link", async () => {
    const holder = machine("mach-studio", "Mac Studio");
    seedThread(holder.fake, "thr-123", "Release notes");
    window.history.replaceState(null, "", CHAT_LINK);
    render(<DeepLinkedWidePanel chat={inputs([holder], holder.machineId)} />);
    await waitFor(async () => expect(within(await feed()).getAllByTestId("chat-turn")).toHaveLength(2));
    expect(holder.fake.calls.some((op) => op.op === "threadDetail" && op.threadId === "thr-123")).toBe(true);
    expect(window.location.search).toBe("");
  });

  it("opens the thread a warm window is told about by the native shell", async () => {
    const holder = machine("mach-studio", "Mac Studio");
    seedThread(holder.fake, "thr-456", "Other thread");
    seedThread(holder.fake, "thr-123", "Release notes");
    render(<DeepLinkedWidePanel chat={inputs([holder], holder.machineId)} />);
    // The window lands in the latest chat, not the linked one, until a tap names it.
    const main = await screen.findByTestId("chat-main-panel");
    await waitFor(() => expect(within(main).getByRole("heading", { level: 2 })).toHaveTextContent("Other thread"));
    expect(holder.fake.calls.some((op) => op.op === "threadDetail" && op.threadId === "thr-123")).toBe(false);

    act(() => {
      window.dispatchEvent(new CustomEvent(NATIVE_OPEN_URL_EVENT, { detail: { url: CHAT_LINK } }));
    });

    await waitFor(() => expect(within(screen.getByTestId("chat-main-panel")).getByRole("heading", { level: 2 })).toHaveTextContent("Release notes"));
    await waitFor(() => expect(holder.fake.calls.some((op) => op.op === "threadDetail" && op.threadId === "thr-123")).toBe(true));
    await waitFor(async () => expect(within(await feed()).getAllByTestId("chat-turn")).toHaveLength(2));
  });

  it("routes phone Live voice directly through SupervisorChatClient.sendTurn into the open thread", async () => {
    const holder = machine("mach-studio", "Mac Studio");
    seedThread(holder.fake, "thr-123", "Release notes");
    const actions = actionsMock();
    const voicePort: VoiceCallPort = {
      status: vi.fn(async () => ({
        available: true,
        reason: null,
        sttModel: "whisper-1",
        ttsModel: "tts-1",
        sttSource: "key" as const,
        speakAvailable: false,
        speakReason: null,
        ttsVoice: "alloy",
        sampleRate: 24_000,
        channels: 1,
        maxUtteranceMs: 30_000,
        minSpeechMs: 400,
        silenceMs: 700,
      })),
      record: vi.fn(async () => "UklGRg=="),
      stopRecording: vi.fn(),
      transcribe: vi.fn(async () => "ship the beta"),
      speak: vi.fn(async () => ({ audioBase64: "", mimeType: "audio/wav", characters: 0, durationMs: 0 })),
      play: vi.fn(async () => undefined),
      stopPlayback: vi.fn(),
    };

    render(
      <PhoneSupervisorHome
        state={{ kind: "ready", snapshot: panelSnapshotFixture }}
        now={NOW}
        actions={actions}
        onRefresh={vi.fn()}
        chat={inputs([holder], holder.machineId)}
        chatThreadId="thr-123"
        voice={{
          port: voicePort,
          view: { identity: { supervisorId: "s", ownerPrincipal: "o" }, projects: [], goals: [], health: null, error: null },
          client: {
            request: vi.fn(async () => ({ kind: "ok" as const, value: {} })),
            conversation: vi.fn(async () => ({ kind: "ok" as const, value: {} })),
            memory: vi.fn(async () => ({ kind: "ok" as const, value: {} })),
            remember: vi.fn(async () => ({ kind: "ok" as const, value: {} })),
            refresh: vi.fn(),
          },
          projectId: null,
        }}
      />,
    );

    await waitFor(async () => expect(within(await feed()).getAllByTestId("chat-turn")).toHaveLength(2));
    const voiceBtn = await screen.findByTestId("voice-conversation-button");
    await act(async () => {
      fireEvent.click(voiceBtn);
    });

    await waitFor(async () => expect(within(await feed()).getAllByTestId("chat-turn")).toHaveLength(4));
    expect(within(await feed()).getAllByTestId("chat-turn")[3]).toHaveTextContent("echo: ship the beta");
    expect(holder.fake.calls.filter((op) => op.op === "sendTurn")).toHaveLength(1);
    expect(actions.converse).not.toHaveBeenCalled();
  });
});
