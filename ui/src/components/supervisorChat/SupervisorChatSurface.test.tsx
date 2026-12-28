import { act, cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";

import { createSupervisorChatClient } from "../../lib/supervisorChat";
import { polledChatTransport } from "../../lib/supervisorDesktopBot";
import { createFakeChatTransport, type FakeChatTransport } from "../../lib/supervisorChatFake";
import type { ChatOp, CoreHarnessView, HarnessView, MemorySync, MemorySyncHarness, MemorySyncIdentity, OutboxEntry, RuntimeStamp, SupervisorTurn, SyncedMemory } from "../../lib/supervisorChatTypes";
import type { VoiceCallPort } from "../../lib/voiceCall";
import { assertChatThemeHooks } from "../../remote/chat/chatThemeHookAudit";
import { keepUnconfirmed, revokeDrafts, saveDraft } from "../../remote/chat/composer/draftStorage";
import { RuntimeStampPill } from "./RuntimeStampPill";
import { SupervisorChatSurface } from "./SupervisorChatSurface";

const drawn = vi.hoisted(() => ({ stamps: 0 }));
vi.mock("./RuntimeStampPill", async (importOriginal) => {
  const original = await importOriginal<typeof import("./RuntimeStampPill")>();
  return {
    ...original,
    RuntimeStampPill: (props: Parameters<typeof original.RuntimeStampPill>[0]) => {
      drawn.stamps += 1;
      return original.RuntimeStampPill(props);
    },
  };
});

const AT = "2026-12-16T00:00:00Z";

afterEach(() => {
  cleanup();
  revokeDrafts(window.localStorage);
  window.localStorage.clear();
});

const STAMP: RuntimeStamp = {
  stampId: "stamp-1",
  threadId: "thr-a",
  turnId: "turn-a2",
  harnessId: "claude",
  harnessKind: "claude_code",
  cliBinary: "claude",
  cliVersion: "2.1.0",
  model: "claude-sonnet-5",
  hostId: "mac-studio",
  byok: { provider: "anthropic", envVar: "ANTHROPIC_API_KEY", configured: true },
  permissionMode: "supervised",
  workspacePath: null,
  createdAt: AT,
};

function turn(overrides: Partial<SupervisorTurn> & Pick<SupervisorTurn, "turnId" | "threadId" | "role" | "content">): SupervisorTurn {
  return {
    status: "completed",
    stampId: null,
    stamp: null,
    recalledMemoryIds: [],
    durationMs: null,
    error: null,
    createdAt: AT,
    ...overrides,
  };
}

function memory(memoryId: string, content: string, editedByUser = false): SyncedMemory {
  return {
    memoryId,
    scope: "all_projects",
    projectBinding: null,
    threadId: null,
    content,
    originHostId: "mac-studio",
    editedByUser,
    deleted: false,
    revision: 1,
    contentSha256: "",
    updatedAt: AT,
  };
}

function syncHarness(overrides: Partial<MemorySyncHarness> = {}): MemorySyncHarness {
  return { harness: "mhc", enabled: true, error: null, identities: ["ferryx-1", "quiet-2"], identityErrors: {}, leftOut: {}, ...overrides };
}

function syncIdentity(overrides: Partial<MemorySyncIdentity> = {}): MemorySyncIdentity {
  return { harness: "mhc", identityKey: "ferryx-1", memories: 4, conflicts: 0, pending: 0, refused: 0, withheld: 0, ...overrides };
}

function memorySync(status: Partial<MemorySync["status"]> = {}, agentMemory: readonly MemorySyncIdentity[] = []): MemorySync {
  return {
    status: { holderOutdated: null, storeError: null, holderOffline: false, holderUnsupported: [], harnesses: [syncHarness()], ...status },
    agentMemory,
  };
}

async function openMemoryWith(sync: MemorySync | undefined) {
  const fake = createFakeChatTransport();
  fake.state.memorySync = sync;
  render(<SupervisorChatSurface client={createSupervisorChatClient(fake)} variant="desktop" />);
  fireEvent.click(await screen.findByTestId("chat-memory-button"));
  await screen.findByTestId(sync ? "memory-sync" : "memory-empty");
}

function outboxEntry(requestId: string, state: "queued" | "failed", lastError?: string): OutboxEntry {
  return {
    requestId,
    threadId: "thr-a",
    prompt: `prompt ${requestId}`,
    originMachineId: "mach-fake",
    createdAt: AT,
    state,
    ...(lastError ? { lastError } : {}),
  };
}

async function seedThread(fake: FakeChatTransport, threadId: string, title: string, parentThreadId?: string) {
  await fake.run({ op: "createThread", input: { threadId, title, ...(parentThreadId ? { parentThreadId } : {}) } });
  fake.calls.splice(0);
}

function sends(fake: FakeChatTransport) {
  return fake.calls.filter((op): op is Extract<ChatOp, { op: "sendTurn" }> => op.op === "sendTurn");
}

function harnessView(id: string, name: string, defaultModel: string, models: HarnessView["models"]): HarnessView {
  return {
    id,
    name,
    label: name,
    kind: id === "codex" ? "codex" : "claude_code",
    command: id,
    args: [],
    defaultModel,
    models,
    byok: { provider: null, envVar: null, configured: false },
    permissionMode: "supervised",
    enabled: true,
    available: true,
    createdAt: AT,
    updatedAt: AT,
  };
}

function typeAndSend(text: string) {
  fireEvent.change(screen.getByTestId("chat-composer-input"), { target: { value: text } });
  fireEvent.click(screen.getByTestId("chat-send"));
}

function fakeVoicePort(transcript: string): VoiceCallPort {
  return {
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
    transcribe: vi.fn(async () => transcript),
    speak: vi.fn(async () => ({ audioBase64: "", mimeType: "audio/wav", characters: 0, durationMs: 0 })),
    play: vi.fn(async () => undefined),
    stopPlayback: vi.fn(),
  };
}

describe("SupervisorChatSurface", () => {
  it("creates a thread, opens it and reports it", async () => {
    const fake = createFakeChatTransport();
    const onThreadChange = vi.fn();
    render(<SupervisorChatSurface client={createSupervisorChatClient(fake)} variant="desktop" projectBinding="ferryx" onThreadChange={onThreadChange} />);

    expect(await screen.findByTestId("chat-threads-empty")).toBeInTheDocument();
    fireEvent.click(screen.getByTestId("chat-new-thread"));

    const row = await screen.findByTestId("chat-thread-row");
    expect(row).toHaveAttribute("aria-current", "true");
    expect(fake.calls.find((op) => op.op === "createThread")).toEqual({ op: "createThread", input: { projectBinding: "ferryx" } });
    expect(onThreadChange).toHaveBeenCalledWith(row.dataset.threadId);
    expect(await screen.findByTestId("chat-turns-empty")).toBeInTheDocument();
  });

  it("sends with a fresh requestId and shows the completed reply", async () => {
    const fake = createFakeChatTransport();
    await seedThread(fake, "thr-a", "Release plan");
    render(<SupervisorChatSurface client={createSupervisorChatClient(fake)} variant="desktop" threadId="thr-a" />);
    await screen.findByTestId("chat-turns-empty");

    typeAndSend("ship it");

    expect(await screen.findByText("echo: ship it")).toBeInTheDocument();
    const turns = screen.getAllByTestId("chat-turn");
    expect(turns.map((t) => [t.dataset.role, t.dataset.status])).toEqual([
      ["user", "completed"],
      ["assistant", "completed"],
    ]);
    expect(sends(fake)).toHaveLength(1);
    expect(sends(fake)[0].input.requestId).toMatch(/^req-/);
    expect(screen.getByTestId("chat-composer-input")).toHaveValue("");

    typeAndSend("again");
    await screen.findByText("echo: again");
    expect(sends(fake)[1].input.requestId).not.toBe(sends(fake)[0].input.requestId);
  });

  it("draws a queued send as queued with the machine holding it", async () => {
    const fake = createFakeChatTransport();
    await seedThread(fake, "thr-a", "Release plan");
    const run: FakeChatTransport["run"] = async (op) => {
      const chatOp: ChatOp = op;
      if (chatOp.op !== "sendTurn") return fake.run(op);
      fake.calls.push(chatOp);
      const requestId = chatOp.input.requestId ?? "";
      // A queued answer means the daemon already wrote the send to its outbox.
      fake.state.outbox = [{ ...outboxEntry(requestId, "queued"), threadId: chatOp.threadId, prompt: chatOp.input.prompt }];
      return {
        ok: true,
        value: { status: "queued", requestId, holderMachineId: "mach-holder", reason: "holder unreachable" },
      } as never;
    };
    render(
      <SupervisorChatSurface client={createSupervisorChatClient({ ...fake, run })} variant="desktop" threadId="thr-a" queueMachineLabel="MacBook" />,
    );
    await screen.findByTestId("chat-turns-empty");

    typeAndSend("deploy tonight");

    const queued = await screen.findByTestId("chat-queued-turn");
    expect(queued).toHaveTextContent("deploy tonight");
    expect(queued).toHaveTextContent("Queued, will be delivered automatically");
    expect(queued).toHaveTextContent("MacBook");
    // The label names the machine holding the queue, never the unreachable holder.
    expect(queued).not.toHaveTextContent("mach-holder");
    expect(queued.dataset.requestId).toBe(sends(fake)[0].input.requestId);
    expect(screen.queryByTestId("chat-send-error")).toBeNull();

    // Delivered once the holder is back: the outbox drops it and no queued row is left behind.
    fake.state.outbox = [];
    await act(async () => fake.emit({ kind: "outboxChanged", machineId: "mach-fake", queued: 0, failed: 0 }));
    await waitFor(() => expect(screen.queryByTestId("chat-queued-turn")).toBeNull());
  });

  it("starts threads on the supervisor core and keeps the picked model for the chat", async () => {
    const fake = createFakeChatTransport();
    fake.state.harnesses = [
      harnessView("claude", "Claude Code", "claude-opus-5", [{ id: "claude-opus-5", name: "Opus 5", contextTokens: 1_000_000 }]),
      {
        ...harnessView("mhc", "Supervisor core", "gpt-6", [
          { id: "gpt-6", name: "GPT-6", contextTokens: 400_000 },
          { id: "gpt-6-mini", name: "GPT-6 mini", contextTokens: 128_000 },
        ]),
        core: true,
      },
    ];
    render(<SupervisorChatSurface client={createSupervisorChatClient(fake)} variant="desktop" />);
    await screen.findByTestId("chat-threads-empty");
    expect(screen.queryByTestId("chat-harness-select")).toBeNull();
    await waitFor(() => expect(screen.getByTestId("chat-model-label")).toHaveTextContent(/^GPT-6$/));

    fireEvent.click(screen.getByTestId("chat-model-chip"));
    fireEvent.click(within(screen.getByTestId("chat-model-picker")).getByRole("button", { name: "GPT-6 mini" }));
    fireEvent.click(screen.getByTestId("chat-access-mode"));
    fireEvent.click(screen.getByTestId("chat-access-option-full_access"));
    typeAndSend("ship it");

    expect(await screen.findByText("echo: ship it")).toBeInTheDocument();
    expect(fake.calls.find((op) => op.op === "createThread")).toEqual({ op: "createThread", input: { permissionMode: "full_access", title: expect.any(String) } });
    expect(sends(fake)[0].input.modelOverride).toBe("gpt-6-mini");
    // A hub without the harness list takes no harness.
    expect(sends(fake)[0].input.coreHarness).toBeUndefined();

    typeAndSend("again");
    await screen.findByText("echo: again");
    expect(screen.getByTestId("chat-model-label")).toHaveTextContent(/^GPT-6 mini$/);
    expect(sends(fake)[1].input.modelOverride).toBe("gpt-6-mini");
    expect(sends(fake)[1].input.permissionOverride).toBeUndefined();
  });

  describe("the harness and model selector", () => {
    const efforts = ["low", "medium", "high"];
    const coreHarness = (id: string, label: string, models: CoreHarnessView["models"], over: Partial<CoreHarnessView> = {}): CoreHarnessView => ({
      id,
      label,
      available: true,
      unavailableReason: null,
      defaultModel: models[0]?.id ?? null,
      models,
      permissionModes: [],
      images: true,
      ...over,
    });
    async function open(variant: "desktop" | "mobile" = "desktop") {
      const fake = createFakeChatTransport();
      fake.state.harnesses = [
        {
          ...harnessView("mhc", "Supervisor core", "", []),
          defaultModel: null,
          core: true,
          coreHarnesses: [
            coreHarness("omp", "omp", [
              { id: "acme/swift-1", name: "acme/swift-1", efforts },
              { id: "zeta/swift-1", name: "Swift One", efforts },
            ]),
            coreHarness("codex", "Codex", [{ id: "gpt-6", name: "GPT-6", efforts }]),
            coreHarness("bare", "Bare", []),
            coreHarness("claude", "Claude Code", [], { available: false, unavailableReason: "signed out" }),
          ],
        },
      ];
      await fake.run({ op: "createThread", input: { threadId: "thr-a", title: "Release plan", harnessId: "mhc" } });
      fake.calls.splice(0);
      const client = createSupervisorChatClient(fake);
      const view = render(<SupervisorChatSurface client={client} variant={variant} threadId="thr-a" />);
      fireEvent.click(await screen.findByTestId("chat-model-chip"));
      return { fake, client, view, picker: within(await screen.findByTestId("chat-model-picker")) };
    }

    it("puts the chat on the picked harness, model and effort, and finds them again after a remount", async () => {
      const { fake, client, view, picker } = await open();
      fireEvent.click(picker.getByRole("button", { name: "Codex" }));
      fireEvent.click(picker.getByRole("button", { name: "GPT-6" }));
      expect(screen.getByTestId("chat-model-chip")).toHaveAccessibleName("Codex: GPT-6");
      expect(screen.getByTestId("chat-model-picker")).toBeInTheDocument();
      fireEvent.keyDown(within(screen.getByTestId("chat-effort-column")).getByRole("slider"), { key: "End" });
      typeAndSend("ship it");
      await screen.findByText("echo: ship it");
      expect(sends(fake)[0].input).toMatchObject({ coreHarness: "codex", modelOverride: "gpt-6", effortOverride: "high" });

      view.unmount();
      render(<SupervisorChatSurface client={client} variant="desktop" threadId="thr-a" />);
      await waitFor(() => expect(screen.getByTestId("chat-model-chip")).toHaveAccessibleName("Codex: GPT-6"));
      expect(screen.getByTestId("chat-effort")).toHaveAccessibleName("Effort: High");
      // The hub holds the choice: it is not sent again.
      typeAndSend("again");
      await screen.findByText("echo: again");
      expect(sends(fake)[1].input.coreHarness).toBeUndefined();
      expect(sends(fake)[1].input.modelOverride).toBeUndefined();
    });

    it("sends no choice while none was made", async () => {
      const { fake } = await open();
      typeAndSend("hello");
      await screen.findByText("echo: hello");
      const { input } = sends(fake)[0];
      expect([input.coreHarness, input.modelOverride, input.effortOverride]).toEqual([undefined, undefined, undefined]);
      expect(screen.getByTestId("chat-effort")).toHaveAccessibleName("Effort: Default");
    });

    it("groups models by provider and searches every harness", async () => {
      const { picker } = await open();
      expect(picker.getByRole("region", { name: "acme" })).toHaveTextContent("swift-1");
      expect(picker.getByRole("region", { name: "zeta" })).toHaveTextContent("Swift One");
      expect(picker.queryByRole("button", { name: "GPT-6" })).toBeNull();
      fireEvent.change(picker.getByTestId("chat-model-search"), { target: { value: "codex gpt" } });
      expect(picker.getAllByTestId("chat-model-row")).toHaveLength(1);
      fireEvent.keyDown(picker.getByTestId("chat-model-search"), { key: "Enter" });
      expect(screen.getByTestId("chat-model-chip")).toHaveAccessibleName("Codex: GPT-6");
    });

    it("walks the rows with the arrow keys", async () => {
      const { picker } = await open();
      const first = picker.getByRole("button", { name: "swift-1" });
      expect(first).toHaveFocus();
      fireEvent.keyDown(first, { key: "ArrowDown" });
      expect(picker.getByRole("button", { name: "Swift One" })).toHaveFocus();
    });

    it("says why a harness cannot run, and runs one that lists no models on its default", async () => {
      const { fake, picker } = await open();
      fireEvent.click(picker.getByRole("button", { name: "Claude Code (unavailable)" }));
      expect(picker.getByTestId("chat-harness-unavailable")).toHaveTextContent("signed out");
      expect(picker.queryAllByTestId("chat-model-row")).toHaveLength(0);
      fireEvent.click(picker.getByRole("button", { name: "Bare" }));
      fireEvent.click(picker.getByRole("button", { name: "Default model" }));
      typeAndSend("go");
      await screen.findByText("echo: go");
      expect(sends(fake)[0].input.coreHarness).toBe("bare");
      expect(sends(fake)[0].input.modelOverride).toBeUndefined();
    });

    it("opens the effort on its own from its button", async () => {
      await open("mobile");
      fireEvent.click(screen.getByTestId("chat-effort"));
      const sheet = await screen.findByTestId("chat-effort-sheet");
      expect(screen.queryByTestId("chat-model-picker")).toBeNull();
      fireEvent.click(within(sheet).getByTestId("chat-effort-option-low"));
      expect(screen.getByTestId("chat-effort")).toHaveAccessibleName("Effort: Low");
    });
  });

  it("sends the shown effort and the staged images with the reply, then clears them", async () => {
    Object.assign(URL, { createObjectURL: vi.fn((file: File) => `blob:${file.name}`), revokeObjectURL: vi.fn() });
    const efforts = ["low", "medium", "high", "xhigh", "max"];
    const fake = createFakeChatTransport();
    fake.state.harnesses = [
      harnessView("claude", "Claude Code", "claude-opus-5-5", [
        { id: "claude-opus-5-5", name: "Opus 5.5", contextTokens: 1_000_000, images: true, efforts, defaultEffort: "medium" },
        { id: "claude-sonnet-5-5", name: "Sonnet 5.5", contextTokens: 1_000_000, images: true, efforts, defaultEffort: "high" },
      ]),
    ];
    await fake.run({ op: "createThread", input: { threadId: "thr-a", title: "Release plan", harnessId: "claude" } });
    fake.calls.splice(0);
    render(<SupervisorChatSurface client={createSupervisorChatClient(fake)} variant="desktop" threadId="thr-a" />);
    await screen.findByTestId("chat-turns-empty");
    await waitFor(() => expect(screen.getByTestId("chat-effort")).toHaveAccessibleName("Effort: Medium"));

    const shot = new File(["PNG"], "shot.png", { type: "image/png" });
    fireEvent.change(screen.getByTestId("chat-composer-file-input"), { target: { files: [shot] } });
    expect(screen.getByTestId("chat-composer-attachment")).toHaveTextContent("shot.png");
    expect(screen.queryByTestId("chat-composer-attach-note")).toBeNull();
    typeAndSend("what is this");

    expect(await screen.findByText("echo: what is this")).toBeInTheDocument();
    expect(sends(fake)[0].input).toMatchObject({
      effortOverride: "medium",
      attachments: [{ name: "shot.png", mime: "image/png", data: btoa("PNG") }],
    });
    await waitFor(() => expect(screen.queryByTestId("chat-composer-attachment")).toBeNull());
    expect(URL.revokeObjectURL).toHaveBeenCalledWith("blob:shot.png");

    // Another model runs at its own default effort; a reply without images sends none.
    fireEvent.click(screen.getByTestId("chat-model-chip"));
    fireEvent.click(within(screen.getByTestId("chat-model-picker")).getByRole("button", { name: "Sonnet 5.5" }));
    typeAndSend("and now");
    await screen.findByText("echo: and now");
    expect(sends(fake)[1].input).toMatchObject({ modelOverride: "claude-sonnet-5-5", effortOverride: "high" });
    expect(sends(fake)[1].input.attachments).toBeUndefined();
  });

  it("offers attaching images only for a model that reads them", async () => {
    Object.assign(URL, { createObjectURL: vi.fn((file: File) => `blob:${file.name}`), revokeObjectURL: vi.fn() });
    const fake = createFakeChatTransport();
    fake.state.harnesses = [
      harnessView("claude", "Claude Code", "claude-opus-5-5", [
        { id: "claude-opus-5-5", name: "Opus 5.5", images: true },
        { id: "text-1", name: "Text One" },
      ]),
    ];
    await fake.run({ op: "createThread", input: { threadId: "thr-a", title: "Release plan", harnessId: "claude" } });
    fake.calls.splice(0);
    render(<SupervisorChatSurface client={createSupervisorChatClient(fake)} variant="desktop" threadId="thr-a" />);
    await screen.findByTestId("chat-turns-empty");
    await waitFor(() => expect(screen.getByTestId("chat-attach")).toBeEnabled());
    expect(screen.queryByTestId("chat-effort")).toBeNull();

    const shot = new File(["PNG"], "shot.png", { type: "image/png" });
    fireEvent.change(screen.getByTestId("chat-composer-file-input"), { target: { files: [shot] } });
    fireEvent.click(screen.getByTestId("chat-model-chip"));
    fireEvent.click(within(screen.getByTestId("chat-model-picker")).getByRole("button", { name: "Text One" }));

    expect(screen.getByTestId("chat-attach")).toBeDisabled();
    expect(screen.getByTestId("chat-composer-attach-note")).toHaveTextContent("Text One can't read images");
    fireEvent.change(screen.getByTestId("chat-composer-input"), { target: { value: "look" } });
    expect(screen.getByTestId("chat-send")).toBeDisabled();
    expect(sends(fake)).toHaveLength(0);

    fireEvent.click(screen.getByRole("button", { name: "Remove shot.png" }));
    expect(screen.getByTestId("chat-send")).toBeEnabled();
    expect(screen.queryByTestId("chat-composer-attach-note")).toBeNull();
  });

  it("lets the supervisor take images before its models are listed", async () => {
    Object.assign(URL, { createObjectURL: vi.fn((file: File) => `blob:${file.name}`), revokeObjectURL: vi.fn() });
    const fake = createFakeChatTransport();
    fake.state.harnesses = [{ ...harnessView("mhc", "Supervisor", "", []), kind: "mhc", defaultModel: null }];
    await fake.run({ op: "createThread", input: { threadId: "thr-a", title: "Release plan", harnessId: "mhc" } });
    fake.calls.splice(0);
    render(<SupervisorChatSurface client={createSupervisorChatClient(fake)} variant="desktop" threadId="thr-a" />);
    await screen.findByTestId("chat-turns-empty");
    await waitFor(() => expect(screen.getByTestId("chat-attach")).toBeEnabled());

    const shot = new File(["PNG"], "shot.png", { type: "image/png" });
    fireEvent.change(screen.getByTestId("chat-composer-file-input"), { target: { files: [shot] } });
    typeAndSend("what is this");

    expect(await screen.findByText("echo: what is this")).toBeInTheDocument();
    expect(sends(fake)[0].input.attachments).toHaveLength(1);
    expect(sends(fake)[0].input.modelOverride ?? null).toBeNull();
  });

  it("retries a refused send with the same requestId", async () => {
    const fake = createFakeChatTransport();
    await seedThread(fake, "thr-a", "Release plan");
    fake.failNext("sendTurn", { code: "OFFLINE", message: "socket closed" });
    render(<SupervisorChatSurface client={createSupervisorChatClient(fake)} variant="desktop" threadId="thr-a" />);
    await screen.findByTestId("chat-turns-empty");

    typeAndSend("ship it");

    expect(await screen.findByTestId("chat-send-error")).toHaveTextContent("Couldn't reach the supervisor. Try again.");
    expect(screen.getByTestId("chat-composer-input")).toHaveValue("");
    fireEvent.click(screen.getByTestId("chat-retry"));

    expect(await screen.findByText("echo: ship it")).toBeInTheDocument();
    expect(sends(fake)).toHaveLength(2);
    expect(sends(fake)[1].input.requestId).toBe(sends(fake)[0].input.requestId);
    expect(screen.queryByTestId("chat-send-error")).toBeNull();
  });

  it("shows a send's error in the thread it was sent from only", async () => {
    const fake = createFakeChatTransport();
    await seedThread(fake, "thr-a", "Release plan");
    await seedThread(fake, "thr-b", "Docs");
    let refuse: () => void = () => undefined;
    const run = ((op: ChatOp) => {
      if (op.op !== "sendTurn") return fake.run(op);
      return new Promise<unknown>((resolve) => {
        refuse = () => resolve({ ok: false, error: { code: "OFFLINE", message: "socket closed" } });
      });
    }) as FakeChatTransport["run"];
    render(<SupervisorChatSurface client={createSupervisorChatClient({ ...fake, run })} variant="desktop" />);
    const row = async (id: string) => {
      const rows = await screen.findAllByTestId("chat-thread-row");
      return rows.find((item) => item.dataset.threadId === id)!;
    };
    fireEvent.click(await row("thr-a"));
    typeAndSend("ship it");
    await screen.findByTestId("chat-stop");
    fireEvent.click(await row("thr-b"));
    await act(async () => refuse());

    expect(screen.queryByTestId("chat-send-error")).toBeNull();
    fireEvent.click(await row("thr-a"));
    expect(await screen.findByTestId("chat-send-error")).toHaveTextContent("Couldn't reach the supervisor. Try again.");
  });

  it("names the turn's harness, model, machine, BYOK status and duration in the stamp pill", async () => {
    const fake = createFakeChatTransport();
    await seedThread(fake, "thr-a", "Release plan");
    fake.state.harnesses.push(harnessView("claude", "Claude Code", "claude-sonnet-5", []));
    fake.state.turns.push(
      turn({ turnId: "turn-a1", threadId: "thr-a", role: "user", content: "status?" }),
      turn({ turnId: "turn-a2", threadId: "thr-a", role: "assistant", content: "All green.", stamp: STAMP, stampId: "stamp-1", durationMs: 1500 }),
      turn({ turnId: "turn-a3", threadId: "thr-a", role: "assistant", content: "", status: "running" }),
    );
    render(<SupervisorChatSurface client={createSupervisorChatClient(fake)} variant="desktop" threadId="thr-a" />);

    const pill = await screen.findByTestId("runtime-stamp-pill");
    expect(pill).toHaveTextContent("Claude Code");
    expect(pill).toHaveTextContent("claude-sonnet-5");
    expect(pill).toHaveTextContent("mac-studio");
    expect(pill).toHaveTextContent("BYOK anthropic · ANTHROPIC_API_KEY · configured");
    expect(pill).toHaveTextContent("1.5 s");
    expect(screen.getAllByTestId("runtime-stamp-pill")).toHaveLength(1);
    expect(screen.getAllByTestId("chat-turn")[2].dataset.status).toBe("running");
    expect(screen.getByText("Running…")).toBeInTheDocument();
  });

  it("does not draw the thread again for typing in the composer", async () => {
    const fake = createFakeChatTransport();
    await seedThread(fake, "thr-a", "Release plan");
    fake.state.turns = [turn({ turnId: "turn-a2", threadId: "thr-a", role: "assistant", content: "Done.", stampId: "stamp-1", stamp: STAMP })];
    fake.state.outbox = [outboxEntry("req-1", "queued")];
    render(<SupervisorChatSurface client={createSupervisorChatClient(fake)} variant="desktop" threadId="thr-a" />);
    await screen.findByText("Done.");
    await screen.findByTestId("chat-queued-turn");
    const before = drawn.stamps;
    expect(before).toBeGreaterThan(0);

    fireEvent.change(screen.getByTestId("chat-composer-input"), { target: { value: "next" } });

    expect(screen.getByTestId("chat-composer-input")).toHaveValue("next");
    expect(drawn.stamps).toBe(before);
  });

  it("falls back to the CLI and drops the duration on a compact pill", () => {
    render(<RuntimeStampPill stamp={{ ...STAMP, model: null, byok: { provider: null, envVar: null, configured: false } }} harnesses={[]} compact />);
    expect(screen.getByTestId("runtime-stamp-pill")).toHaveTextContent("claude code");
    const pill = screen.getByTestId("runtime-stamp-pill");
    expect(pill.dataset.compact).toBe("true");
    expect(pill).toHaveTextContent("claude 2.1.0");
    expect(pill).toHaveTextContent("No BYOK");
    expect(pill.querySelector(".tabular-nums")).toBeNull();
  });

  it("folds child threads under their parent and opens one", async () => {
    const fake = createFakeChatTransport();
    await seedThread(fake, "thr-a", "Release plan");
    await seedThread(fake, "thr-c", "Check CI", "thr-a");
    fake.state.turns.push(turn({ turnId: "turn-c1", threadId: "thr-c", role: "assistant", content: "CI is green" }));
    const onThreadChange = vi.fn();
    render(<SupervisorChatSurface client={createSupervisorChatClient(fake)} variant="desktop" threadId="thr-a" onThreadChange={onThreadChange} />);

    const toggle = await screen.findByTestId("folded-children-toggle");
    expect(toggle).toHaveTextContent("1 child thread");
    expect(toggle).toHaveAttribute("aria-expanded", "false");
    expect(screen.queryByTestId("folded-child-row")).toBeNull();

    fireEvent.click(toggle);
    const child = screen.getByTestId("folded-child-row");
    expect(child).toHaveTextContent("Check CI");
    expect(child).toHaveTextContent("CI is green");
    fireEvent.click(child);

    expect(onThreadChange).toHaveBeenCalledWith("thr-c");
    expect(await screen.findByTestId("chat-open-parent")).toBeInTheDocument();
    expect(await screen.findByText("CI is green")).toBeInTheDocument();
  });

  it("searches memories, forgets one and refreshes on memoryChanged", async () => {
    const fake = createFakeChatTransport();
    fake.state.memories = [memory("mem-a", "Prefer short reviews", true), memory("mem-b", "Deploy on Fridays is fine")];
    render(<SupervisorChatSurface client={createSupervisorChatClient(fake)} variant="desktop" />);

    fireEvent.click(await screen.findByTestId("chat-memory-button"));
    expect(await screen.findAllByTestId("memory-row")).toHaveLength(2);
    expect(within(screen.getAllByTestId("memory-row")[0]).getByTestId("memory-edited-badge")).toHaveTextContent("Edited by you");
    expect(within(screen.getAllByTestId("memory-row")[1]).queryByTestId("memory-edited-badge")).toBeNull();

    fireEvent.change(screen.getByTestId("memory-search"), { target: { value: "deploy" } });
    await waitFor(() => expect(screen.getAllByTestId("memory-row")).toHaveLength(1));
    expect(screen.getByTestId("memory-row")).toHaveTextContent("Deploy on Fridays is fine");
    expect(fake.calls).toContainEqual({ op: "queryMemories", query: { q: "deploy" } });

    fireEvent.click(screen.getByTestId("memory-forget"));
    expect(await screen.findByTestId("memory-empty")).toHaveTextContent("No memories match this search.");
    expect(fake.calls).toContainEqual({ op: "forgetMemory", memoryId: "mem-b" });

    fireEvent.change(screen.getByTestId("memory-search"), { target: { value: "" } });
    await waitFor(() => expect(screen.getAllByTestId("memory-row")).toHaveLength(1));
    fake.state.memories = [...fake.state.memories, memory("mem-c", "Synced from the studio")];
    await act(async () => fake.emit({ kind: "memoryChanged", applied: 1 }));
    await waitFor(() => expect(screen.getAllByTestId("memory-row")).toHaveLength(2));
  });

  it.each<[string, Partial<MemorySync["status"]>, MemorySyncIdentity[], string]>([
    ["a too old harness", { harnesses: [syncHarness({ enabled: false, error: "MHC_TOO_OLD: mhc too old" })] }, [], "Update mhc to sync its memory."],
    ["an empty identity list", { harnesses: [syncHarness({ enabled: false, error: "IDENTITIES_EMPTY: none" })] }, [], "mhc has memory here but lists none to sync."],
    ["a missing harness", { harnesses: [syncHarness({ enabled: false, error: "NOT_INSTALLED: none" })] }, [], "mhc is not installed on this computer."],
    ["any other failure", { harnesses: [syncHarness({ enabled: false, error: "MHC_FAILED: exited with 1" })] }, [], "mhc memory is not syncing."],
    ["a missing harness whose memory the group has", { harnesses: [syncHarness({ harness: "codex", enabled: false, error: "NOT_INSTALLED: none" })] }, [syncIdentity({ harness: "codex", identityKey: "codex" })], "Codex is not installed on this computer."],
    ["memory in another folder", { harnesses: [syncHarness({ harness: "claude_code", enabled: false, error: "UNSUPPORTED_PATH: moved" })] }, [], "Claude Code keeps its memory in a folder that does not sync."],
    ["an offline holder", { holderOffline: true }, [], "Waiting: the supervisor's computer is offline."],
    ["an outdated holder", { holderOutdated: "mach-holder" }, [], "Update Ferryx on the supervisor's computer to sync memory."],
    ["a closed store", { storeError: { code: "STORAGE", message: "locked" } }, [], "Memory could not be opened on this computer, so it does not sync."],
    ["a harness the holder lacks", { holderUnsupported: ["mhc"] }, [], "The supervisor's computer does not sync mhc memory yet."],
    ["a harness this machine lacks", {}, [syncIdentity({ harness: "claude" })], "This computer does not sync claude memory."],
  ])("names %s in the memory drawer", async (_name, status, identities, text) => {
    await openMemoryWith(memorySync(status, identities));
    expect(screen.getByTestId("memory-sync")).toHaveAttribute("open");
    expect(screen.getAllByTestId("memory-sync-problem").map((problem) => problem.textContent)).toEqual([text]);
  });

  it("counts what each memory identity holds back", async () => {
    await openMemoryWith(
      memorySync({ harnesses: [syncHarness({ identityErrors: { broken: "UNREADABLE: why" }, leftOut: { "ferryx-1": 2 } })] }, [
        syncIdentity({ conflicts: 1, refused: 3, withheld: 5, pending: 6 }),
        syncIdentity({ identityKey: "quiet-2" }),
      ]),
    );
    expect(screen.getByTestId("memory-sync")).toHaveAttribute("open");
    const lines = screen.getAllByTestId("memory-sync-identity");
    expect(lines.map((line) => line.dataset.identity)).toEqual(["mhc/ferryx-1", "mhc/quiet-2", "mhc/broken"]);
    for (const part of ["1 conflict to resolve", "3 refused", "5 not shared here: memory stays with the supervisor it first synced with", "2 not shared", "6 arriving"]) {
      expect(lines[0]).toHaveTextContent(part);
    }
    expect(lines[1]).toHaveTextContent("Synced");
    expect(lines[2]).toHaveTextContent("Could not be synced");
  });

  it("names what a Claude Code project needs", async () => {
    const identityErrors = { long: "INDEX_OVER_CAP: long\nOTHER_CHECKOUT: two", away: "CHECKOUT_AWAY: disk", gone: "CHECKOUT_AWAY: disk", stays: "DELETIONS_STAY: disk", odd: "UNSUPPORTED_PATH: odd" };
    await openMemoryWith(memorySync({ harnesses: [syncHarness({ harness: "claude_code", identityErrors })] }, [syncIdentity({ harness: "claude_code", identityKey: "away", pending: 2 })]));
    expect(screen.getByTestId("memory-sync")).toHaveAttribute("open");
    const lines = screen.getAllByTestId("memory-sync-identity").map((line) => line.textContent);
    // "gone" never synced from here.
    expect(lines).toEqual([
      "away · Claude CodeWaiting: the checkout of this project cannot be reached. Its disk is not connected, or it was moved or deleted · 2 waiting",
      "long · Claude CodeMEMORY.md is too long: a session reads only its first 200 lines or 25 KB · Another checkout of this project keeps its own memory, which does not sync",
      "stays · Claude CodeMemories deleted on this computer come back, and removing a conflict copy does not settle it: its disk does not tell a deletion from a cleared folder",
      "odd · Claude CodeNot synced: its memory folder on this computer is not known",
    ]);
  });

  it("does not call for attention over harnesses that are not used or cannot sync", async () => {
    const off = (harness: string, error: string) => syncHarness({ harness, enabled: false, error, identities: [] });
    const claude = syncHarness({ harness: "claude_code", identityErrors: { odd: "UNSUPPORTED_PATH: odd" } });
    const harnesses = [syncHarness(), claude, off("codex", "NO_MEMORY: none"), off("opencode", "UNSUPPORTED: no"), off("cursor", "UNSUPPORTED: no")];
    await openMemoryWith(memorySync({ harnesses }, [syncIdentity()]));
    expect(screen.getByTestId("memory-sync")).not.toHaveAttribute("open");
    expect(screen.queryByTestId("memory-sync-problem")).toBeNull();
    expect(screen.getAllByTestId("memory-sync-absence").map((line) => line.textContent)).toEqual([
      "Codex keeps no memory on this computer.",
      "Memory of OpenCode, Cursor is not synced.",
    ]);
  });

  it("says what waits for a project this computer does not have and what was not checked yet", async () => {
    await openMemoryWith(memorySync({}, [syncIdentity({ identityKey: "elsewhere-3", pending: 6 })]));
    expect(screen.getByTestId("memory-sync-identity")).toHaveTextContent("6 waiting: this computer has no memory of this project yet");
    cleanup();
    await openMemoryWith(memorySync({ harnesses: [syncHarness({ enabled: false })] }, [syncIdentity()]));
    expect(screen.queryByTestId("memory-sync-problem")).toBeNull();
    expect(screen.getByTestId("memory-sync-identity")).toHaveTextContent("Checking…");
  });

  it("does not call memory empty that could not be opened", async () => {
    await openMemoryWith(memorySync({ storeError: { code: "STORAGE", message: "locked" } }));
    expect(screen.queryByTestId("memory-empty")).toBeNull();
  });

  it("folds the memory sync state while nothing needs attention and hides it for an older daemon", async () => {
    await openMemoryWith(memorySync({}, [syncIdentity()]));
    expect(screen.getByTestId("memory-sync")).not.toHaveAttribute("open");
    cleanup();
    await openMemoryWith(undefined);
    expect(screen.queryByTestId("memory-sync")).toBeNull();
  });

  it("keeps the draft and shows the refusal when a memory looks like a secret", async () => {
    const fake = createFakeChatTransport();
    fake.failNext("putMemory", { code: "INVALID_REQUEST", message: "memory content looks like a secret/credential and was refused" });
    render(<SupervisorChatSurface client={createSupervisorChatClient(fake)} variant="desktop" />);
    fireEvent.click(await screen.findByTestId("chat-memory-button"));
    await screen.findByTestId("memory-empty");

    fireEvent.change(screen.getByTestId("memory-remember-input"), { target: { value: "token ghp_123" } });
    fireEvent.click(screen.getByTestId("memory-remember-submit"));

    expect(await screen.findByTestId("memory-error")).toHaveTextContent("memory content looks like a secret/credential and was refused");
    expect(screen.getByTestId("memory-remember-input")).toHaveValue("token ghp_123");
    expect(fake.state.memories).toHaveLength(0);

    fireEvent.change(screen.getByTestId("memory-remember-input"), { target: { value: "Prefer squash merges" } });
    fireEvent.click(screen.getByTestId("memory-remember-submit"));
    expect(await screen.findByTestId("memory-row")).toHaveTextContent("Prefer squash merges");
    expect(screen.queryByTestId("memory-error")).toBeNull();
  });

  it("shows queued and failed outbox entries and discards a failed one", async () => {
    const fake = createFakeChatTransport();
    await seedThread(fake, "thr-a", "Release plan");
    fake.state.outbox = [outboxEntry("req-q", "queued"), outboxEntry("req-f", "failed", "the holder refused the harness")];
    render(<SupervisorChatSurface client={createSupervisorChatClient(fake)} variant="desktop" threadId="thr-a" />);

    const queued = await screen.findByTestId("chat-queued-turn");
    expect(queued).toHaveTextContent("prompt req-q");
    expect(queued).toHaveTextContent("Queued, will be delivered automatically");
    expect(queued).toHaveTextContent("mach-fake");
    const failed = screen.getByTestId("chat-outbox-failed");
    expect(within(failed).getByTestId("chat-outbox-error")).toHaveTextContent("the holder refused the harness");

    fireEvent.click(within(failed).getByTestId("chat-outbox-discard"));
    await waitFor(() => expect(screen.queryByTestId("chat-outbox-failed")).toBeNull());
    expect(fake.calls).toContainEqual({ op: "outboxDiscard", requestId: "req-f" });
    expect(screen.getByTestId("chat-queued-turn")).toBeInTheDocument();

    fake.state.outbox = [];
    await act(async () => fake.emit({ kind: "outboxChanged", machineId: "mach-fake", queued: 0, failed: 0 }));
    await waitFor(() => expect(screen.queryByTestId("chat-queued-turn")).toBeNull());
  });

  it("disables new threads with the reason while the holder is unreachable, and memory keeps working", async () => {
    const fake = createFakeChatTransport();
    await seedThread(fake, "thr-a", "Release plan");
    const reason = "The supervisor's computer is unreachable.";
    render(<SupervisorChatSurface client={createSupervisorChatClient(fake)} variant="desktop" holderUnavailableReason={reason} />);

    expect(await screen.findByTestId("chat-new-thread")).toBeDisabled();
    expect(screen.getByTestId("chat-new-thread-reason")).toHaveTextContent(reason);
    fireEvent.click(screen.getByTestId("chat-new-thread"));
    expect(fake.calls.some((op) => op.op === "createThread")).toBe(false);

    fireEvent.click(await screen.findByTestId("chat-thread-row"));
    await screen.findByTestId("chat-turns-empty");
    expect(screen.getByTestId("chat-composer-input")).toBeEnabled();

    fireEvent.click(screen.getByTestId("chat-memory-button"));
    await screen.findByTestId("memory-empty");
    fireEvent.change(screen.getByTestId("memory-remember-input"), { target: { value: "Holder is the studio" } });
    fireEvent.click(screen.getByTestId("memory-remember-submit"));
    expect(await screen.findByTestId("memory-row")).toHaveTextContent("Holder is the studio");
  });

  it("opens the memory sheet from the phone's thread list", async () => {
    const fake = createFakeChatTransport();
    await seedThread(fake, "thr-a", "Release plan");
    render(<SupervisorChatSurface client={createSupervisorChatClient(fake)} variant="mobile" />);
    // The phone lands in the latest chat; back leads to the thread list.
    fireEvent.click(await screen.findByTestId("chat-back-to-threads"));
    const list = await screen.findByTestId("chat-thread-list-panel");
    fireEvent.click(within(list).getByTestId("chat-memory-button"));
    expect(await screen.findByTestId("synced-memory-drawer")).toHaveAttribute("data-variant", "mobile");
  });

  it("reads everything again once the holder is back", async () => {
    const fake = createFakeChatTransport();
    await seedThread(fake, "thr-a", "Release plan");
    let away = true;
    const run: FakeChatTransport["run"] = async (op) =>
      away
        ? { ok: false, error: { code: "OFFLINE", message: "Could not reach the supervisor.", status: null, holderMachineId: null, holderLabel: null } }
        : fake.run(op);
    const client = createSupervisorChatClient({ ...fake, run });
    const { rerender } = render(<SupervisorChatSurface client={client} variant="mobile" holderUnavailableReason="Studio is unreachable." />);
    await screen.findByTestId("chat-threads-error");

    away = false;
    rerender(<SupervisorChatSurface client={client} variant="mobile" holderUnavailableReason={null} />);
    expect(await screen.findByTestId("chat-back-to-threads")).toBeInTheDocument();
    expect(screen.queryByTestId("chat-threads-error")).toBeNull();
    expect(screen.queryByTestId("chat-harness-error")).toBeNull();
  });

  it("renders on the shared chat workspace with matching density and t3code theme hooks", async () => {
    const fake = createFakeChatTransport();
    await seedThread(fake, "thr-a", "Release plan");
    fake.state.turns.push(
      turn({ turnId: "turn-u1", threadId: "thr-a", role: "user", content: "status?" }),
      turn({ turnId: "turn-a1", threadId: "thr-a", role: "assistant", content: "All **green**." }),
    );
    const { container } = render(
      <SupervisorChatSurface client={createSupervisorChatClient(fake)} variant="desktop" threadId="thr-a" />,
    );

    await screen.findByText("status?");
    expect(screen.getByTestId("mobile-chat-workspace")).toHaveAttribute("data-chat-density", "desktop");
    expect(screen.getByTestId("mobile-chat-composer")).toBeInTheDocument();
    expect(assertChatThemeHooks(container)).toEqual([]);
  });

  it("morphs the primary composer slot between live voice action and send", async () => {
    const fake = createFakeChatTransport();
    await seedThread(fake, "thr-a", "Release plan");
    render(
      <SupervisorChatSurface
        client={createSupervisorChatClient(fake)}
        variant="desktop"
        threadId="thr-a"
        composerActions={<button type="button" data-testid="live-voice-btn">Live</button>}
      />,
    );
    await screen.findByTestId("chat-turns-empty");

    expect(screen.getByTestId("live-voice-btn")).toBeInTheDocument();
    expect(screen.queryByTestId("chat-send")).toBeNull();

    fireEvent.change(screen.getByTestId("chat-composer-input"), { target: { value: "hello" } });
    expect(screen.queryByTestId("live-voice-btn")).toBeNull();
    expect(screen.getByTestId("chat-send")).toBeEnabled();
  });

  // The holder of a bot elsewhere sends this machine no live events: the reply is stopped by the
  // request id of the send, not by a stream.
  it("stops the reply it sent to a bot on another computer", async () => {
    const fake = createFakeChatTransport();
    await seedThread(fake, "thr-a", "Release plan");
    let settle!: (value: unknown) => void;
    const answer = new Promise((resolve) => {
      settle = resolve;
    });
    const transport = polledChatTransport({
      ...fake,
      run: (op) => (op.op === "sendTurn" ? (fake.calls.push(op), answer) : fake.run(op)) as never,
    });
    render(<SupervisorChatSurface client={{ ...createSupervisorChatClient(transport), botId: "work", computer: "omarchy" }} variant="desktop" threadId="thr-a" />);
    await screen.findByTestId("chat-turns-empty");
    expect(screen.queryByTestId("chat-stop")).toBeNull();
    typeAndSend("a long job");
    fireEvent.click(await screen.findByTestId("chat-stop"));
    await waitFor(() => expect(fake.calls.filter((op) => op.op === "cancelTurn")).toHaveLength(1));
    const [sent] = sends(fake);
    expect(fake.calls.find((op) => op.op === "cancelTurn")).toEqual({ op: "cancelTurn", threadId: "thr-a", requestId: sent!.input.requestId });
    await act(async () => settle({ ok: false, error: { code: "INTERNAL", message: "over", status: null, holderMachineId: null, holderLabel: null } }));
    expect(screen.queryByTestId("chat-stop")).toBeNull();
  });

  it("says that the reply goes on when its computer cannot stop it", async () => {
    const fake = createFakeChatTransport();
    await seedThread(fake, "thr-a", "Release plan");
    const never = new Promise(() => undefined);
    const run = (op: ChatOp) =>
      op.op === "sendTurn"
        ? never
        : op.op === "cancelTurn"
          ? Promise.resolve({ ok: false, error: { code: "HTTP_404", message: "x", status: 404, holderMachineId: null, holderLabel: null } })
          : fake.run(op);
    render(<SupervisorChatSurface client={createSupervisorChatClient({ ...fake, run: run as FakeChatTransport["run"] })} variant="mobile" threadId="thr-a" />);
    await screen.findByTestId("chat-turns-empty");
    typeAndSend("a long job");
    fireEvent.click(await screen.findByTestId("chat-stop"));
    expect(await screen.findByTestId("chat-stop-error")).toHaveTextContent("older Ferryx");
    expect(screen.getByTestId("chat-stop")).toBeInTheDocument();
  });

  it("shows a failed stop only in the thread it was for", async () => {
    const fake = createFakeChatTransport();
    await seedThread(fake, "thr-a", "Release plan");
    await seedThread(fake, "thr-b", "Other");
    let refuse!: (value: unknown) => void;
    const run = (op: ChatOp) =>
      op.op === "sendTurn" ? new Promise(() => undefined) : op.op === "cancelTurn" ? new Promise((resolve) => (refuse = resolve)) : fake.run(op);
    render(<SupervisorChatSurface client={createSupervisorChatClient({ ...fake, run: run as FakeChatTransport["run"] })} variant="desktop" threadId="thr-a" />);
    await waitFor(() => expect(screen.getAllByTestId("chat-thread-row")).toHaveLength(2));
    const open = (id: string) => fireEvent.click(screen.getAllByTestId("chat-thread-row").find((row) => row.dataset.threadId === id)!);
    typeAndSend("a long job");
    fireEvent.click(await screen.findByTestId("chat-stop"));
    open("thr-b");
    await act(async () => refuse({ ok: false, error: { code: "INTERNAL", message: "could not stop", status: 500, holderMachineId: null, holderLabel: null } }));
    expect(screen.queryByTestId("chat-stop-error")).toBeNull();
    open("thr-a");
    expect(screen.getByTestId("chat-stop-error")).toHaveTextContent("could not stop");
  });

  it("keeps staged images with their thread, as the offline refusal says", async () => {
    const fake = createFakeChatTransport();
    await seedThread(fake, "thr-a", "Release plan");
    await seedThread(fake, "thr-b", "Other");
    render(<SupervisorChatSurface client={createSupervisorChatClient(fake)} variant="desktop" threadId="thr-a" offline />);
    await waitFor(() => expect(screen.getAllByTestId("chat-thread-row")).toHaveLength(2));
    const open = (id: string) => fireEvent.click(screen.getAllByTestId("chat-thread-row").find((row) => row.dataset.threadId === id)!);
    const shot = new File(["PNG"], "shot.png", { type: "image/png" });
    fireEvent.change(screen.getByTestId("chat-composer-file-input"), { target: { files: [shot] } });
    await screen.findByTestId("chat-composer-attachment");
    open("thr-b");
    expect(screen.queryByTestId("chat-composer-attachment")).toBeNull();
    open("thr-a");
    expect(screen.getByTestId("chat-composer-attachment")).toHaveTextContent("shot.png");
  });

  it("draws the controls of a compact panel as icons", async () => {
    const fake = createFakeChatTransport();
    await seedThread(fake, "thr-parent", "Release plan");
    await seedThread(fake, "thr-a", "Changelog", "thr-parent");
    render(<SupervisorChatSurface client={createSupervisorChatClient(fake)} variant="desktop" compact threadId="thr-a" />);
    expect((await screen.findByRole("button", { name: "Parent thread" })).textContent).toBe("");
    expect(screen.getByTestId("chat-access-mode").textContent).toBe("");
    expect(within(screen.getByTestId("chat-memory-button")).getByText("Memory")).toHaveClass("sr-only");
  });

  // The hosts mount one surface per bot: a draft for one bot must not be sent to another.
  it("keeps a draft with the bot it was typed for", async () => {
    const open = (botId: string) => (
      <SupervisorChatSurface key={botId} client={{ ...createSupervisorChatClient(createFakeChatTransport()), botId }} variant="desktop" />
    );
    const view = render(open("default"));
    const input = () => screen.getByTestId<HTMLTextAreaElement>("chat-composer-input");
    await waitFor(() => expect(input()).toBeEnabled());
    fireEvent.change(input(), { target: { value: "only for default" } });
    view.rerender(open("work"));
    await waitFor(() => expect(input().value).toBe(""));
    view.rerender(open("default"));
    await waitFor(() => expect(input().value).toBe("only for default"));
  });

  // The hub refuses any attachment that is not an image, so a long pasted text goes in the message.
  it("puts an attached text file in the message and stages only images", async () => {
    const fake = createFakeChatTransport();
    fake.state.harnesses = [harnessView("mhc", "MHC", "opus", [{ id: "opus", name: "Opus", images: true }])];
    await seedThread(fake, "thr-a", "Release plan");
    render(<SupervisorChatSurface client={createSupervisorChatClient(fake)} variant="mobile" threadId="thr-a" />);
    await waitFor(() => expect(screen.getByTestId("chat-attach")).toBeEnabled());
    const input = screen.getByTestId<HTMLInputElement>("chat-composer-file-input");
    expect(input.accept).not.toContain("pdf");
    fireEvent.change(input, { target: { files: [new File(["pasted log"], "pasted.txt", { type: "text/plain" })] } });
    await waitFor(() => expect(screen.getByTestId<HTMLTextAreaElement>("chat-composer-input").value).toBe("pasted log"));
    expect(screen.queryByTestId("chat-composer-attachment")).toBeNull();
    fireEvent.change(input, { target: { files: [new File(["%PDF"], "plan.pdf", { type: "application/pdf" })] } });
    expect(await screen.findByTestId("chat-composer-attach-note")).toHaveTextContent("plan.pdf was not attached");
    expect(screen.queryByTestId("chat-composer-attachment")).toBeNull();
  });

  it("pins the decision shelf above the composer, outside the scrollable feed", async () => {
    const fake = createFakeChatTransport();
    await seedThread(fake, "thr-a", "Release plan");
    const onApprove = vi.fn();
    render(
      <SupervisorChatSurface
        client={createSupervisorChatClient(fake)}
        variant="desktop"
        threadId="thr-a"
        decisionItems={[
          {
            id: "gc-1",
            label: "Approve contract",
            kind: "goal_contract",
            content: <button type="button" data-testid="contract-approve" onClick={onApprove}>Approve</button>,
          },
          { id: "ap-1", label: "Allow push?", kind: "approval", content: <button type="button">Allow</button> },
        ]}
      />,
    );

    const dock = await screen.findByTestId("decision-shelf");
    const feed = screen.getByTestId("chat-feed");
    expect(feed.contains(dock)).toBe(false);
    expect(screen.getByTestId("decision-shelf-pager")).toHaveTextContent("1 of 2");

    fireEvent.click(screen.getByTestId("contract-approve"));
    expect(onApprove).toHaveBeenCalledTimes(1);
  });

  it("shows CHAT_OUTBOX_FULL banner with count/200 and discards oldest/failed entry in one tap", async () => {
    const fake = createFakeChatTransport();
    await seedThread(fake, "thr-a", "Release plan");
    fake.state.outbox = [
      { ...outboxEntry("req-old-q", "queued"), createdAt: "2026-12-16T00:00:00Z" },
      { ...outboxEntry("req-old-f", "failed", "boom"), createdAt: "2026-12-16T00:05:00Z" },
    ];
    fake.failNext("sendTurn", { code: "CHAT_OUTBOX_FULL", message: "outbox full" });
    render(<SupervisorChatSurface client={createSupervisorChatClient(fake)} variant="desktop" threadId="thr-a" />);
    await screen.findByTestId("chat-queued-turn");

    typeAndSend("overflow message");

    const banner = await screen.findByTestId("chat-outbox-full-banner");
    expect(banner).toHaveTextContent("2 / 200");
    fireEvent.click(screen.getByTestId("chat-outbox-discard-oldest"));

    await waitFor(() => expect(fake.calls).toContainEqual({ op: "outboxDiscard", requestId: "req-old-f" }));
    await waitFor(() => expect(screen.queryByTestId("chat-outbox-full-banner")).toBeNull());
    expect(screen.queryByTestId("chat-send-error")).toBeNull();
  });

  it("drops the CHAT_OUTBOX_FULL banner once a queued message is delivered, not before", async () => {
    const fake = createFakeChatTransport();
    await seedThread(fake, "thr-a", "Release plan");
    fake.state.outbox = [outboxEntry("req-1", "queued"), outboxEntry("req-2", "queued")];
    fake.failNext("sendTurn", { code: "CHAT_OUTBOX_FULL", message: "outbox full" });
    render(<SupervisorChatSurface client={createSupervisorChatClient(fake)} variant="desktop" threadId="thr-a" />);
    await waitFor(() => expect(screen.getAllByTestId("chat-queued-turn")).toHaveLength(2));
    typeAndSend("overflow message");
    await screen.findByTestId("chat-outbox-full-banner");

    const outboxChanged = () => act(async () => fake.emit({ kind: "outboxChanged", machineId: "mach-fake", queued: 0, failed: 0 }));
    await outboxChanged();
    expect(screen.getByTestId("chat-outbox-full-banner")).toBeInTheDocument();

    fake.state.outbox = [outboxEntry("req-2", "queued")];
    await outboxChanged();
    await waitFor(() => expect(screen.queryByTestId("chat-outbox-full-banner")).toBeNull());
    expect(screen.queryByTestId("chat-send-error")).toBeNull();
  });

  it("drops the CHAT_OUTBOX_FULL banner when a message left between the refusal and the first read", async () => {
    const fake = createFakeChatTransport();
    await seedThread(fake, "thr-a", "Release plan");
    fake.state.outbox = [outboxEntry("req-1", "queued"), outboxEntry("req-2", "queued")];
    fake.failNext("sendTurn", { code: "CHAT_OUTBOX_FULL", message: "outbox full" });
    render(<SupervisorChatSurface client={createSupervisorChatClient(fake)} variant="desktop" threadId="thr-a" />);
    await waitFor(() => expect(screen.getAllByTestId("chat-queued-turn")).toHaveLength(2));
    fake.state.outbox = [outboxEntry("req-2", "queued")];
    typeAndSend("overflow message");
    // The outbox is also tried after the holder's answer was lost, so the send may have run.
    expect(await screen.findByTestId("chat-unconfirmed-turn")).toHaveTextContent("overflow message");
    expect(screen.getByTestId("chat-composer-input")).toHaveValue("");
    await waitFor(() => expect(screen.getAllByTestId("chat-queued-turn")).toHaveLength(1));
    expect(screen.queryByTestId("chat-outbox-full-banner")).toBeNull();
  });

  it("drops the CHAT_OUTBOX_FULL banner when a message leaves an outbox that was empty here before the refusal", async () => {
    const fake = createFakeChatTransport();
    await seedThread(fake, "thr-a", "Release plan");
    render(<SupervisorChatSurface client={createSupervisorChatClient(fake)} variant="desktop" threadId="thr-a" />);
    await waitFor(() => expect(fake.calls).toContainEqual({ op: "outboxList" }));
    await screen.findByTestId("chat-turns-empty");
    // The send went to another computer, whose outbox is the full one.
    fake.state.outbox = [outboxEntry("req-1", "queued"), outboxEntry("req-2", "queued")];
    fake.failNext("sendTurn", { code: "CHAT_OUTBOX_FULL", message: "outbox full" });
    typeAndSend("overflow message");
    await waitFor(() => expect(screen.getAllByTestId("chat-queued-turn")).toHaveLength(2));
    expect(screen.getByTestId("chat-outbox-full-banner")).toBeInTheDocument();

    fake.state.outbox = [outboxEntry("req-2", "queued")];
    await act(async () => fake.emit({ kind: "outboxChanged", machineId: "mach-fake", queued: 0, failed: 0 }));
    await waitFor(() => expect(screen.queryByTestId("chat-outbox-full-banner")).toBeNull());
  });

  describe("when another computer takes over the bot and the view is drawn anew", () => {
    const row = (threadId: string) => screen.getAllByTestId("chat-thread-row").find((item) => item.dataset.threadId === threadId)!;

    async function openOlder() {
      const fake = createFakeChatTransport();
      await seedThread(fake, "thr-latest", "Latest");
      await seedThread(fake, "thr-older", "Older");
      const client = createSupervisorChatClient(fake);
      const onThreadChange = vi.fn();
      const surface = (hostId: string) => (
        <SupervisorChatSurface key={hostId} client={client} variant="desktop" hostId={hostId} onThreadChange={onThreadChange} />
      );
      const view = render(surface("mac-a"));
      await waitFor(() => expect(row("thr-latest")).toHaveAttribute("aria-current", "true"));
      fireEvent.click(row("thr-older"));
      const away = () => view.rerender(<div />);
      const show = (threadId?: string, serving?: string | null, voicePort?: VoiceCallPort) =>
        view.rerender(<SupervisorChatSurface client={client} variant="desktop" hostId="mac-a" serving={serving} threadId={threadId} voicePort={voicePort} />);
      return { fake, client, view, onThreadChange, away, show, move: () => view.rerender(surface("mac-b")) };
    }

    it("keeps the older thread open with what is being written in it", async () => {
      const { onThreadChange, move } = await openOlder();
      fireEvent.change(screen.getByTestId("chat-composer-input"), { target: { value: "half a sentence" } });
      onThreadChange.mockClear();
      move();
      await waitFor(() => expect(row("thr-older")).toHaveAttribute("aria-current", "true"));
      expect(screen.getByTestId("chat-composer-input")).toHaveValue("half a sentence");
      expect(onThreadChange.mock.calls).toEqual([["thr-older"]]);
    });

    it("keeps the thread opened as the latest when the link drops, though a newer one arrived", async () => {
      const { fake, away, show } = await openOlder();
      away();
      show();
      await waitFor(() => expect(row("thr-latest")).toHaveAttribute("aria-current", "true"));
      await seedThread(fake, "thr-newer", "Newer");
      fake.state.threads = [...fake.state.threads].sort((a, b) => Number(b.threadId === "thr-newer") - Number(a.threadId === "thr-newer"));
      away();
      show(undefined, "mac-a down");
      await waitFor(() => expect(row("thr-newer")).toBeInTheDocument());
      expect(row("thr-latest")).toHaveAttribute("aria-current", "true");
    });

    it("takes an unknown serving computer for no change, and still notices the next one", async () => {
      const { away, show } = await openOlder();
      away();
      show(undefined, null);
      await waitFor(() => expect(row("thr-latest")).toHaveAttribute("aria-current", "true"));
      away();
      show(undefined, "mac-b");
      await waitFor(() => expect(row("thr-older")).toHaveAttribute("aria-current", "true"));
    });

    it("keeps a thread picked before the serving computer was known", async () => {
      const { away, show } = await openOlder();
      away();
      show();
      await waitFor(() => expect(row("thr-latest")).toHaveAttribute("aria-current", "true"));
      away();
      show(undefined, null);
      await waitFor(() => expect(row("thr-latest")).toHaveAttribute("aria-current", "true"));
      fireEvent.click(row("thr-older"));
      away();
      show();
      await waitFor(() => expect(row("thr-older")).toHaveAttribute("aria-current", "true"));
    });

    it.each(["a voice message", "a draft kept from before", "a retry"])("stays on the thread %s was sent in before the serving computer was known", async (way) => {
      const { fake, away, show } = await openOlder();
      away();
      const latest = { hostId: "mac-a", supervisorId: "default", threadId: "thr-latest" };
      if (way === "a draft kept from before") saveDraft(window.localStorage, latest, { text: "deploy it", attachments: [] });
      if (way === "a retry") {
        keepUnconfirmed(window.localStorage, latest, {
          requestId: "req-retry",
          prompt: "deploy it",
          modelOverride: null,
          effortOverride: null,
          permissionOverride: null,
          hadImages: false,
          sentAt: AT,
        });
      }
      const voicePort: VoiceCallPort = {
        ...fakeVoicePort("deploy it"),
        record: vi.fn(() => new Promise<string>(() => undefined)).mockResolvedValueOnce("UklGRg=="),
      };
      show(undefined, null, voicePort);
      await waitFor(() => expect(row("thr-latest")).toHaveAttribute("aria-current", "true"));
      if (way === "a voice message") {
        const button = await screen.findByTestId("voice-conversation-button");
        await act(async () => void fireEvent.click(button));
      } else if (way === "a retry") {
        fireEvent.click(await screen.findByTestId("chat-retry"));
      } else {
        await waitFor(() => expect(screen.getByTestId("chat-composer-input")).toHaveValue("deploy it"));
        fireEvent.click(screen.getByTestId("chat-send"));
      }
      expect(await screen.findByText("echo: deploy it")).toBeInTheDocument();
      expect(sends(fake)).toMatchObject([{ threadId: "thr-latest" }]);

      show(undefined, "mac-b", voicePort);
      expect(row("thr-latest")).toHaveAttribute("aria-current", "true");
    });

    it("stays on the list after Back when the list is read again", async () => {
      const { fake, client, view, away } = await openOlder();
      away();
      const phone = (serving: string) => <SupervisorChatSurface key={serving} client={client} variant="mobile" hostId="mac-a" serving={serving} />;
      view.rerender(phone("up"));
      const back = () => screen.getByTestId("chat-back-to-threads");
      await waitFor(() => expect(back()).toBeInTheDocument());
      away();
      view.rerender(phone("down"));
      await waitFor(() => expect(back()).toBeInTheDocument());
      fireEvent.click(back());
      const lists = () => fake.calls.filter((op) => op.op === "listThreads").length;
      const before = lists();
      view.rerender(<SupervisorChatSurface key="down" client={{ ...client }} variant="mobile" hostId="mac-a" serving="down" />);
      await waitFor(() => expect(lists()).toBeGreaterThan(before));
      await waitFor(() => expect(row("thr-latest")).toBeInTheDocument());
      expect(screen.queryByTestId("chat-back-to-threads")).toBeNull();
    });

    it("opens the latest thread after a tab switch, or the one still being written in", async () => {
      const { away, show } = await openOlder();
      away();
      show();
      await waitFor(() => expect(row("thr-latest")).toHaveAttribute("aria-current", "true"));
      fireEvent.click(row("thr-older"));
      fireEvent.change(screen.getByTestId("chat-composer-input"), { target: { value: "unsent" } });
      away();
      show();
      await waitFor(() => expect(row("thr-older")).toHaveAttribute("aria-current", "true"));
      expect(screen.getByTestId("chat-composer-input")).toHaveValue("unsent");
    });

    it("returns to a thread that holds only an unconfirmed send", async () => {
      const { away, show } = await openOlder();
      away();
      keepUnconfirmed(window.localStorage, { hostId: "mac-a", supervisorId: "default", threadId: "thr-older" }, {
        requestId: "req-voice",
        prompt: "said aloud",
        modelOverride: null,
        effortOverride: null,
        permissionOverride: null,
        hadImages: false,
        sentAt: AT,
      });
      show();
      await waitFor(() => expect(row("thr-older")).toHaveAttribute("aria-current", "true"));
    });

    it("keeps the thread a link opened, not one remembered before it", async () => {
      const { fake, away, show } = await openOlder();
      await seedThread(fake, "thr-pushed", "Pushed");
      away();
      show("thr-pushed");
      await waitFor(() => expect(row("thr-pushed")).toHaveAttribute("aria-current", "true"));
      away();
      show(undefined, "mac-a down");
      await waitFor(() => expect(row("thr-pushed")).toHaveAttribute("aria-current", "true"));
      expect(row("thr-older")).not.toHaveAttribute("aria-current");
    });

    it("opens the latest thread when the new computer does not have the older one", async () => {
      const { fake, move } = await openOlder();
      fake.state.threads = fake.state.threads.filter((thread) => thread.threadId !== "thr-older");
      move();
      await waitFor(() => expect(row("thr-latest")).toHaveAttribute("aria-current", "true"));
      expect(screen.queryByTestId("chat-detail-error")).toBeNull();
    });

    it("keeps a new chat open that is being written", async () => {
      const fake = createFakeChatTransport();
      const client = createSupervisorChatClient(fake);
      const surface = (hostId: string) => <SupervisorChatSurface key={hostId} client={client} variant="desktop" hostId={hostId} />;
      const view = render(surface("mac-a"));
      await waitFor(() => expect(screen.getByTestId("chat-composer-input")).toBeEnabled());
      fireEvent.change(screen.getByTestId("chat-composer-input"), { target: { value: "a new idea" } });
      await seedThread(fake, "thr-latest", "Latest");
      view.rerender(surface("mac-b"));
      await screen.findByTestId("chat-thread-row");
      expect(row("thr-latest")).not.toHaveAttribute("aria-current");
      expect(screen.getByTestId("chat-composer-input")).toHaveValue("a new idea");
    });
  });

  it("explains 0 threads + holder unreachable while keeping synced memory accessible", async () => {
    const fake = createFakeChatTransport();
    fake.state.memories = [memory("mem-1", "Keep memory usable")];
    render(
      <SupervisorChatSurface
        client={createSupervisorChatClient(fake)}
        variant="desktop"
        holderUnavailableReason="Studio is unreachable."
      />,
    );

    expect(await screen.findByTestId("chat-empty-holder-unreachable")).toBeInTheDocument();
    expect(screen.getByTestId("chat-new-thread")).toBeDisabled();
    expect(screen.getByTestId("chat-no-thread-unreachable")).toHaveTextContent("holder unreachable");

    fireEvent.click(screen.getByTestId("chat-empty-open-memory"));
    expect(await screen.findByTestId("memory-row")).toHaveTextContent("Keep memory usable");
  });

  it("renders the live streaming turn inside MobileChatMessage and falls back to polling when offline", async () => {
    const fake = createFakeChatTransport();
    await seedThread(fake, "thr-a", "Release plan");
    const client = createSupervisorChatClient(fake);
    const { rerender } = render(
      <SupervisorChatSurface client={client} variant="desktop" threadId="thr-a" offline={false} />,
    );
    await screen.findByTestId("chat-turns-empty");

    act(() => {
      fake.emit({ kind: "activityChanged", threadId: "thr-a", turnId: "t-live", state: "thinking", label: "Checking" });
      fake.emit({ kind: "turnDelta", threadId: "thr-a", turnId: "t-live", requestId: "req-live", seq: 1, delta: "Streaming **reply**" });
    });

    const liveTurn = await screen.findByTestId("chat-streaming-turn");
    expect(liveTurn.tagName).toBe("ARTICLE");
    expect(liveTurn).toHaveAttribute("data-message-role", "assistant");
    expect(liveTurn).toHaveAttribute("data-status", "running");
    expect(within(liveTurn).getByTestId("assistant-message-body")).toHaveTextContent("Streaming reply");
    expect(screen.getByTestId("chat-feed").contains(liveTurn)).toBe(true);
    expect(screen.queryByTestId("chat-turns-empty")).toBeNull();

    // Switching offline passes connected=false to useStreamingTurn so threadEvents fallback polling kicks in.
    fake.calls.splice(0);
    rerender(<SupervisorChatSurface client={client} variant="desktop" threadId="thr-a" offline={true} />);
    await waitFor(() => expect(fake.calls.some((op) => op.op === "threadEvents")).toBe(true));
  });

  it("opens mobile access and model pickers inside MobileSheet with >=16px search and >=44px touch targets", async () => {
    const fake = createFakeChatTransport();
    fake.state.harnesses = [
      harnessView("claude", "Claude Code", "claude-opus-5", [
        { id: "claude-opus-5", name: "Opus 5", images: true, efforts: ["low", "medium", "high"], defaultEffort: "medium" },
        { id: "claude-sonnet-5", name: "Sonnet 5", images: true, efforts: ["low", "high"], defaultEffort: "high" },
      ]),
    ];
    await fake.run({ op: "createThread", input: { threadId: "thr-a", title: "Release plan", harnessId: "claude" } });
    fake.calls.splice(0);

    render(<SupervisorChatSurface client={createSupervisorChatClient(fake)} variant="mobile" threadId="thr-a" />);
    await screen.findByTestId("chat-turns-empty");

    // Access mode opens in a portaled MobileSheet (outside footer).
    fireEvent.click(screen.getByTestId("chat-access-mode"));
    const accessSheet = await screen.findByTestId("chat-access-sheet");
    expect(within(accessSheet).getByTestId("chat-access-menu")).toBeInTheDocument();
    expect(within(accessSheet).getByTestId("chat-access-option-full_access").className).toMatch(/min-h-11/);
    fireEvent.click(within(accessSheet).getByTestId("chat-access-option-full_access"));
    expect(screen.getByTestId("chat-access-mode")).toHaveAttribute("data-mode", "full_access");

    // Model picker opens in a MobileSheet with text-base (>=16px) search and 44px targets on rail, rows, star, and effort.
    fireEvent.click(screen.getByTestId("chat-model-chip"));
    const modelSheet = await screen.findByTestId("chat-model-sheet");
    const search = within(modelSheet).getByTestId("chat-model-search");
    expect(search.className).toMatch(/\btext-base\b/);
    expect(search.className).toMatch(/\bmin-h-11\b/);
    expect(within(modelSheet).getByRole("button", { name: "Starred models" }).className).toMatch(/\bsize-11\b/);
    expect(within(modelSheet).getByRole("button", { name: "Star Opus 5" }).className).toMatch(/\bsize-11\b/);
    expect(within(modelSheet).getByTestId("chat-effort-option-high").className).toMatch(/\bmin-h-11\b/);
    fireEvent.click(within(modelSheet).getByTestId("chat-effort-option-high"));
    fireEvent.click(within(modelSheet).getByRole("button", { name: /Close/ }));
    expect(screen.getByTestId("chat-effort")).toHaveAccessibleName("Effort: High");
  });

  it("keeps desktop popovers unclipped with data-native-terminal-yield='off' and cycles access mode via Mod+Shift+A", async () => {
    const fake = createFakeChatTransport();
    fake.state.harnesses = [
      harnessView("claude", "Claude Code", "claude-opus-5", [{ id: "claude-opus-5", name: "Opus 5" }]),
    ];
    await fake.run({ op: "createThread", input: { threadId: "thr-a", title: "Release plan", harnessId: "claude" } });
    fake.calls.splice(0);

    render(<SupervisorChatSurface client={createSupervisorChatClient(fake)} variant="desktop" threadId="thr-a" />);
    await screen.findByTestId("chat-turns-empty");

    fireEvent.click(screen.getByTestId("chat-access-mode"));
    const accessMenu = await screen.findByTestId("chat-access-menu");
    const popupWrapper = accessMenu.closest('[data-native-terminal-yield="off"]');
    expect(popupWrapper).not.toBeNull();
    expect(accessMenu.closest("footer")).toBeNull();

    // Mod+Shift+A cycles access mode without leaving a duplicate permission pill.
    fireEvent.keyDown(screen.getByTestId("chat-composer-input"), { key: "A", metaKey: true, shiftKey: true });
    expect(screen.getByTestId("chat-access-mode")).toHaveAttribute("data-mode", "full_access");
    fireEvent.keyDown(screen.getByTestId("chat-composer-input"), { key: "a", ctrlKey: true, shiftKey: true });
    expect(screen.getByTestId("chat-access-mode")).toHaveAttribute("data-mode", "supervised");
  });

  it.each([
    ["chat-model-chip", "chat-model-picker", 320, { left: 8, width: 304 }],
    ["chat-model-chip", "chat-model-picker", 900, { left: 394, width: 406 }],
    ["chat-access-mode", "chat-access-menu", 211, { left: 8, width: 195 }],
  ])("keeps the menu of %s inside the panel", async (triggerId, menuId, panelWidth, expected) => {
    const fake = createFakeChatTransport();
    fake.state.harnesses = [harnessView("claude", "Claude Code", "claude-opus-5", [{ id: "claude-opus-5", name: "Opus 5" }])];
    await fake.run({ op: "createThread", input: { threadId: "thr-a", title: "Release plan", harnessId: "claude" } });
    const rects = vi.spyOn(HTMLElement.prototype, "getBoundingClientRect").mockImplementation(function (this: HTMLElement) {
      if (this.dataset.testid === "chat-main-panel") return new DOMRect(100, 0, panelWidth, 600);
      // The trigger's right edge is 100 px short of the panel's.
      if (this.dataset.testid === triggerId) return new DOMRect(100 + panelWidth - 180, 560, 80, 28);
      return new DOMRect(0, 0, 0, 0);
    });
    try {
      render(<SupervisorChatSurface client={createSupervisorChatClient(fake)} variant="desktop" threadId="thr-a" />);
      await waitFor(() => expect(screen.getByTestId("chat-model-label")).toHaveTextContent("Opus 5"));
      fireEvent.click(screen.getByTestId(triggerId));
      const popup = (await screen.findByTestId(menuId)).closest<HTMLElement>('[data-slot="popover-popup"]')!;
      expect({ left: parseFloat(popup.style.left), width: parseFloat(popup.style.width) }).toEqual(expected);
      expect(popup.style.right).toBe("");
    } finally {
      rects.mockRestore();
    }
  });

  it("recalls previously sent prompts with ArrowUp/ArrowDown and scopes Cmd+F Find via active prop", async () => {
    const fake = createFakeChatTransport();
    await seedThread(fake, "thr-a", "Release plan");
    fake.state.turns.push(
      turn({ turnId: "u1", threadId: "thr-a", role: "user", content: "first prompt" }),
      turn({ turnId: "a1", threadId: "thr-a", role: "assistant", content: "first answer" }),
      turn({ turnId: "u2", threadId: "thr-a", role: "user", content: "second prompt" }),
      turn({ turnId: "a2", threadId: "thr-a", role: "assistant", content: "second answer" }),
    );
    const { rerender } = render(
      <SupervisorChatSurface client={createSupervisorChatClient(fake)} variant="desktop" threadId="thr-a" active={false} />,
    );
    await screen.findByText("second answer");

    const input = screen.getByTestId<HTMLTextAreaElement>("chat-composer-input");
    fireEvent.keyDown(input, { key: "ArrowUp" });
    expect(input.value).toBe("second prompt");
    fireEvent.keyDown(input, { key: "ArrowUp" });
    expect(input.value).toBe("first prompt");
    fireEvent.keyDown(input, { key: "ArrowDown" });
    expect(input.value).toBe("second prompt");
    fireEvent.keyDown(input, { key: "ArrowDown" });
    expect(input.value).toBe("");

    // Inactive surface ignores Cmd+F; active surface opens ThreadFindBar.
    fireEvent.keyDown(window, { key: "f", metaKey: true });
    expect(screen.queryByTestId("thread-find-bar")).toBeNull();
    rerender(<SupervisorChatSurface client={createSupervisorChatClient(fake)} variant="desktop" threadId="thr-a" active={true} />);
    fireEvent.keyDown(window, { key: "f", metaKey: true });
    expect(screen.getByTestId("thread-find-bar")).toBeInTheDocument();
  });

  it("uses a custom scope menu with zero native <select> in SyncedMemoryDrawer", async () => {
    const fake = createFakeChatTransport();
    await seedThread(fake, "thr-a", "Release plan");
    render(
      <SupervisorChatSurface
        client={createSupervisorChatClient(fake)}
        variant="desktop"
        threadId="thr-a"
        projectBinding="ferryx"
      />,
    );

    fireEvent.click(await screen.findByTestId("chat-memory-button"));
    const drawer = await screen.findByTestId("synced-memory-drawer");
    expect(drawer.querySelector("select")).toBeNull();

    const scopeButton = within(drawer).getByTestId("memory-remember-scope");
    expect(scopeButton).toHaveAttribute("data-value", "project");
    fireEvent.click(scopeButton);
    fireEvent.click(within(drawer).getByTestId("memory-remember-scope-option-thread"));
    expect(scopeButton).toHaveAttribute("data-value", "thread");

    fireEvent.change(within(drawer).getByTestId("memory-remember-input"), { target: { value: "Thread note" } });
    fireEvent.click(within(drawer).getByTestId("memory-remember-submit"));
    await waitFor(() =>
      expect(fake.calls).toContainEqual({
        op: "putMemory",
        input: { scope: "thread", threadId: "thr-a", content: "Thread note", editedByUser: true },
      }),
    );
  });

  it("sends Live voice turns directly through SupervisorChatClient into the active thread", async () => {
    const fake = createFakeChatTransport();
    await seedThread(fake, "thr-a", "Release plan");
    const voicePort = fakeVoicePort("run the smoke suite");
    render(
      <SupervisorChatSurface
        client={createSupervisorChatClient(fake)}
        variant="desktop"
        threadId="thr-a"
        voicePort={voicePort}
      />,
    );
    await screen.findByTestId("chat-turns-empty");

    const voiceBtn = await screen.findByTestId("voice-conversation-button");
    await act(async () => {
      fireEvent.click(voiceBtn);
    });

    expect(await screen.findByText("echo: run the smoke suite")).toBeInTheDocument();
    expect(sends(fake)).toHaveLength(1);
    expect(sends(fake)[0]).toMatchObject({ threadId: "thr-a", input: { prompt: "run the smoke suite" } });
  });

  it("preserves sent image thumbnails on settled user turns and revokes them on thread switch", async () => {
    let seq = 0;
    const createUrl = vi.fn((file: File) => `blob:${file.name}-${++seq}`);
    const revokeUrl = vi.fn();
    Object.assign(URL, { createObjectURL: createUrl, revokeObjectURL: revokeUrl });

    const fake = createFakeChatTransport();
    fake.state.harnesses = [
      harnessView("claude", "Claude Code", "claude-opus-5", [{ id: "claude-opus-5", name: "Opus 5", images: true }]),
    ];
    await fake.run({ op: "createThread", input: { threadId: "thr-a", title: "Thread A", harnessId: "claude" } });
    await fake.run({ op: "createThread", input: { threadId: "thr-b", title: "Thread B", harnessId: "claude" } });
    fake.calls.splice(0);

    render(<SupervisorChatSurface client={createSupervisorChatClient(fake)} variant="desktop" threadId="thr-a" />);
    await waitFor(() => expect(screen.getByTestId("chat-attach")).toBeEnabled());

    const shot = new File(["PNG"], "shot.png", { type: "image/png" });
    fireEvent.change(screen.getByTestId("chat-composer-file-input"), { target: { files: [shot] } });
    typeAndSend("inspect this");

    expect(await screen.findByText("echo: inspect this")).toBeInTheDocument();
    const userTurn = screen.getAllByTestId("chat-turn")[0]!;
    const thumb = within(userTurn).getByTestId("message-image-thumbnail");
    expect(thumb).toHaveAttribute("src", "blob:shot.png-2");
    expect(thumb).toHaveAttribute("alt", "shot.png");

    // Switching to another thread revokes the previous thread's sent-turn thumbnail URL.
    const rows = screen.getAllByTestId("chat-thread-row");
    fireEvent.click(rows.find((row) => row.dataset.threadId === "thr-b")!);
    await waitFor(() => expect(revokeUrl).toHaveBeenCalledWith("blob:shot.png-2"));
  });
});

describe("a sent message and the stored draft", () => {
  const stored = () => Object.keys(window.localStorage).map((key) => window.localStorage.getItem(key)).join("\n");

  /** A surface whose sends stay open until answered, as while a reply runs. */
  async function sendAndLeave(threadId: string | undefined) {
    const fake = createFakeChatTransport();
    if (threadId) await seedThread(fake, threadId, "Deploy");
    let answer: (refuse: boolean) => void = () => undefined;
    const run = ((op: ChatOp) => {
      if (op.op !== "sendTurn") return fake.run(op);
      return new Promise<unknown>((resolve) => {
        answer = (refuse) => resolve(refuse ? { ok: false, error: { code: "THREAD_BUSY", message: "busy" } } : fake.run(op));
      });
    }) as FakeChatTransport["run"];
    const client = createSupervisorChatClient({ ...fake, run });
    const view = render(<SupervisorChatSurface client={client} variant="desktop" {...(threadId ? { threadId } : {})} />);
    await waitFor(() => expect(screen.getByTestId("chat-composer-input")).toBeEnabled());
    typeAndSend("deploy it");
    view.unmount();
    return { client, answer: (refuse: boolean) => answer(refuse), sending: () => fake };
  }

  it("is not offered again after the owner switched away while the reply ran", async () => {
    const { client } = await sendAndLeave("thr-a");
    render(<SupervisorChatSurface client={client} variant="desktop" threadId="thr-a" />);
    expect(screen.getByTestId("chat-composer-input")).toHaveValue("");
  });

  it("does not stay as the new-chat draft", async () => {
    const { answer } = await sendAndLeave(undefined);
    await waitFor(() => expect(stored()).not.toContain("deploy it"));
    await act(async () => answer(false));
    expect(stored()).not.toContain("deploy it");
  });

  it("returns to its own thread when the send is refused after the surface is gone", async () => {
    const { client, answer } = await sendAndLeave("thr-a");
    await act(async () => answer(true));
    render(<SupervisorChatSurface client={client} variant="desktop" threadId="thr-a" />);
    expect(screen.getByTestId("chat-composer-input")).toHaveValue("deploy it");
  });

  it("is not stored again when the send is refused after the drafts were wiped", async () => {
    const { answer } = await sendAndLeave("thr-a");
    revokeDrafts(window.localStorage);
    await act(async () => answer(true));
    expect(stored()).not.toContain("deploy it");
  });

  it.each([
    ["is gone from the composer while the reply runs, and a follow-up stays when it ends", false, "then run the tests"],
    ["returns above the follow-up when the send is refused", true, "deploy it\nthen run the tests"],
  ])("%s", async (_name, refuse, expected) => {
    const { client, answer } = await sendAndLeave("thr-a");
    await act(async () => answer(false));
    render(<SupervisorChatSurface client={client} variant="desktop" threadId="thr-a" />);
    await screen.findByText("echo: deploy it");
    const input = screen.getByTestId("chat-composer-input");
    typeAndSend("deploy it");
    await waitFor(() => expect(input).toHaveValue(""));
    await screen.findByTestId("chat-stop");
    expect(screen.getByTestId("chat-sending-turn")).toHaveTextContent("deploy it");
    expect(screen.queryByTestId("chat-retry")).toBeNull();
    fireEvent.change(input, { target: { value: "then run the tests" } });

    await act(async () => answer(refuse));

    await waitFor(() => expect(screen.queryByTestId("chat-stop")).toBeNull());
    expect(screen.queryByTestId("chat-sending-turn")).toBeNull();
    expect(input).toHaveValue(expected);
    expect(stored()).toContain(JSON.stringify(expected));
  });

  it.each([
    ["sendTurn", "THREAD_BUSY", "thr-a"],
    ["createThread", "INTERNAL", undefined],
  ] as const)("keeps what was said in the composer when %s is refused", async (op, code, threadId) => {
    const fake = createFakeChatTransport();
    if (threadId) await seedThread(fake, threadId, "Deploy");
    render(
      <SupervisorChatSurface
        client={createSupervisorChatClient(fake)}
        variant="desktop"
        voicePort={fakeVoicePort("run the smoke suite")}
        {...(threadId ? { threadId } : {})}
      />,
    );
    const talk = await screen.findByTestId("voice-conversation-button");
    await waitFor(() => expect(talk).toBeEnabled());
    fake.failNext(op, { code, message: "refused" });
    await act(async () => {
      fireEvent.click(talk);
    });
    await waitFor(() => expect(screen.getByTestId("chat-composer-input")).toHaveValue("run the smoke suite"));
  });
});

// A lost answer leaves open whether the send ran: it stays whole, in the thread, not in the composer.
describe("a send that was not confirmed", () => {
  const MODELS = [
    { id: "claude-opus-5-5", name: "Opus 5.5", images: true },
    { id: "claude-sonnet-5-5", name: "Sonnet 5.5", images: true },
  ];
  const input = () => screen.getByTestId("chat-composer-input");
  const unconfirmed = () => screen.queryByTestId("chat-unconfirmed-turn");

  async function lose(code = "OFFLINE", prepare: (fake: FakeChatTransport) => void = () => undefined, choose: () => void = () => undefined) {
    const fake = createFakeChatTransport();
    fake.state.harnesses = [harnessView("claude", "Claude Code", "claude-opus-5-5", MODELS)];
    await fake.run({ op: "createThread", input: { threadId: "thr-a", title: "Deploy", harnessId: "claude" } });
    fake.calls.splice(0);
    prepare(fake);
    fake.failNext("sendTurn", { code, message: "no answer" });
    const client = createSupervisorChatClient(fake);
    const mount = () => render(<SupervisorChatSurface client={client} variant="desktop" threadId="thr-a" />);
    const view = mount();
    await waitFor(() => expect(screen.getByTestId("chat-model-label")).toHaveTextContent(/^Opus 5.5$/));
    choose();
    typeAndSend("deploy it");
    await screen.findByTestId("chat-send-error");
    const remount = () => {
      view.unmount();
      return mount();
    };
    return { fake, client, view, remount };
  }

  it("is retried after a remount with the same id and overrides, and runs once", async () => {
    const { fake, remount } = await lose("OFFLINE", undefined, () => {
      fireEvent.click(screen.getByTestId("chat-model-chip"));
      fireEvent.click(within(screen.getByTestId("chat-model-picker")).getByRole("button", { name: "Sonnet 5.5" }));
      fireEvent.click(screen.getByTestId("chat-access-mode"));
      fireEvent.click(screen.getByTestId("chat-access-option-full_access"));
    });
    remount();
    expect(await screen.findByTestId("chat-unconfirmed-turn")).toHaveTextContent("deploy it");
    expect(input()).toHaveValue("");
    fireEvent.click(screen.getByTestId("chat-retry"));
    await screen.findByText("echo: deploy it");
    const [first, second] = sends(fake);
    expect(second!.input).toEqual(first!.input);
    expect(first!.input).toMatchObject({ modelOverride: "claude-sonnet-5-5", permissionOverride: "full_access" });
    expect(unconfirmed()).toBeNull();
  });

  it.each(["SUPERVISOR_UNAVAILABLE", "OPERATION_OUTCOME_UNKNOWN", "TURN_IN_PROGRESS", "SOMETHING_NEW"])("is kept after %s", async (code) => {
    await lose(code);
    expect(unconfirmed()).toHaveTextContent("deploy it");
    expect(input()).toHaveValue("");
  });

  it("is not what the composer sends: the same words typed again are a new message", async () => {
    const { fake } = await lose();
    typeAndSend("deploy it");
    await screen.findByText("echo: deploy it");
    expect(sends(fake)[1].input.requestId).not.toBe(sends(fake)[0].input.requestId);
    expect(unconfirmed()).toHaveTextContent("deploy it");
    fireEvent.click(screen.getByTestId("chat-unconfirmed-dismiss"));
    expect(unconfirmed()).toBeNull();
  });

  it("leaves when the thread shows its turn", async () => {
    const { fake, remount } = await lose();
    const [sent] = sends(fake);
    // The holder ran it after all.
    await fake.run(sent!);
    remount();
    await screen.findByText("echo: deploy it");
    await waitFor(() => expect(unconfirmed()).toBeNull());
    expect(Object.keys(window.localStorage).filter((key) => key.endsWith(".sent"))).toEqual([]);
  });

  it("says that a retried message had already run", async () => {
    const { fake } = await lose();
    const [sent] = sends(fake);
    const stored = { ...fake };
    await stored.run(sent!);
    fireEvent.click(screen.getByTestId("chat-retry"));
    expect(await screen.findByText("This message had already run. It was not run again.")).toBeInTheDocument();
  });

  it.each(["INVALID_REQUEST", "NOT_FOUND", "REQUEST_CONFLICT", "SUPERVISOR_STANDBY", "SUPERVISOR_NOT_HOSTED", "FORBIDDEN", "THREAD_BUSY"])(
    "is not called unconfirmed after %s, which the holder decides before any turn",
    async (code) => {
      await lose(code);
      expect(input()).toHaveValue("deploy it");
      expect(unconfirmed()).toBeNull();
    },
  );

  // The first attempt may have run: a refusal of the retry says nothing about it.
  it("stays under its id when a retry is refused", async () => {
    const { fake } = await lose();
    fake.failNext("sendTurn", { code: "SUPERVISOR_STANDBY", message: "moved" });
    fireEvent.click(screen.getByTestId("chat-retry"));
    await waitFor(() => expect(sends(fake)).toHaveLength(2));
    await waitFor(() => expect(screen.getByTestId("chat-retry")).toBeEnabled());
    expect(screen.getByTestId("chat-send-error")).toBeInTheDocument();
    expect(unconfirmed()).toHaveTextContent("deploy it");
    expect(input()).toHaveValue("");

    fireEvent.click(screen.getByTestId("chat-retry"));
    await screen.findByText("echo: deploy it");
    expect(new Set(sends(fake).map((op) => op.input.requestId)).size).toBe(1);
    expect(screen.getAllByText("echo: deploy it")).toHaveLength(1);
  });

  it.each([
    ["follows the thread to the computer the supervisor moved to", true],
    ["stays behind when that computer does not have the thread", false],
  ])("%s, and the draft and its images stay", async (_name, found) => {
    const { fake, client, view } = await lose();
    fireEvent.change(input(), { target: { value: "and then this" } });
    await waitFor(() => expect(screen.getByTestId("chat-attach")).toBeEnabled());
    fireEvent.change(screen.getByTestId("chat-composer-file-input"), { target: { files: [new File(["png"], "shot.png", { type: "image/png" })] } });
    await screen.findByTestId("chat-composer-attachment");
    if (!found) fake.state.threads = [];
    fake.calls.splice(0);

    view.rerender(<SupervisorChatSurface client={client} variant="desktop" threadId="thr-a" hostId="mac-b" />);

    await waitFor(() => expect(fake.calls).toContainEqual({ op: "threadDetail", threadId: "thr-a" }));
    if (found) await waitFor(() => expect(unconfirmed()).toHaveTextContent("deploy it"));
    else await waitFor(() => expect(screen.getByTestId("chat-detail-error")).toBeInTheDocument());
    expect(input()).toHaveValue("and then this");
    expect(screen.getByTestId("chat-composer-attachment")).toBeInTheDocument();
    const keys = Object.keys(window.localStorage).filter((key) => key.startsWith("ferryx.chatDraft."));
    expect(keys.filter((key) => key.endsWith(".sent")).map((key) => key.includes("mac-b"))).toEqual([found]);
    expect(keys.filter((key) => !key.endsWith(".sent")).map((key) => key.includes("mac-b"))).toEqual([true]);
  });

  // The hosts draw the chat anew when another computer serves the bot.
  it("follows into the chat another computer serves, with the draft and its images", async () => {
    const { client, view } = await lose();
    fireEvent.change(input(), { target: { value: "and then this" } });
    fireEvent.change(screen.getByTestId("chat-composer-file-input"), { target: { files: [new File(["png"], "shot.png", { type: "image/png" })] } });
    await screen.findByTestId("chat-composer-attachment");
    view.rerender(<SupervisorChatSurface key="mac-b" client={client} variant="desktop" threadId="thr-a" hostId="mac-b" />);
    expect(input()).toHaveValue("and then this");
    expect(screen.getByTestId("chat-composer-attachment")).toHaveTextContent("shot.png");
    await waitFor(() => expect(unconfirmed()).toHaveTextContent("deploy it"));
    view.rerender(<SupervisorChatSurface key="work" client={{ ...client, botId: "work" }} variant="desktop" threadId="thr-a" hostId="mac-b" />);
    await waitFor(() => expect(input()).toHaveValue(""));
    expect(screen.queryByTestId("chat-composer-attachment")).toBeNull();
    expect(unconfirmed()).toBeNull();
  });

  it("leaves an open chat with the draft and images when its computer refuses the device", async () => {
    await lose();
    fireEvent.change(input(), { target: { value: "private words" } });
    fireEvent.change(screen.getByTestId("chat-composer-file-input"), { target: { files: [new File(["png"], "shot.png", { type: "image/png" })] } });
    await screen.findByTestId("chat-composer-attachment");
    act(() => revokeDrafts(window.localStorage, "another"));
    expect(input()).toHaveValue("private words");
    act(() => revokeDrafts(window.localStorage, "local"));
    expect(input()).toHaveValue("");
    expect(screen.queryByTestId("chat-composer-attachment")).toBeNull();
    expect(unconfirmed()).toBeNull();
    expect(Object.keys(window.localStorage).filter((key) => key.startsWith("ferryx.chatDraft."))).toEqual([]);
  });

  it("stays on screen when storage takes nothing", async () => {
    const full = vi.spyOn(Storage.prototype, "setItem").mockImplementation(() => {
      throw new DOMException("full", "QuotaExceededError");
    });
    try {
      const { fake } = await lose();
      expect(unconfirmed()).toHaveTextContent("deploy it");
      fireEvent.click(screen.getByTestId("chat-retry"));
      await screen.findByText("echo: deploy it");
      expect(sends(fake)[1]!.input).toEqual(sends(fake)[0]!.input);
      expect(unconfirmed()).toBeNull();
    } finally {
      full.mockRestore();
    }
  });

  it("does not take over a send made before the thread has loaded", async () => {
    const { fake, client } = await lose("OFFLINE", undefined, () => {
      fireEvent.click(screen.getByTestId("chat-access-mode"));
      fireEvent.click(screen.getByTestId("chat-access-option-full_access"));
    });
    cleanup();
    render(<SupervisorChatSurface client={{ ...client, threadDetail: () => new Promise(() => undefined) }} variant="desktop" threadId="thr-a" />);
    typeAndSend("deploy it");
    await waitFor(() => expect(sends(fake)).toHaveLength(2));
    expect(sends(fake)[1].input.requestId).not.toBe(sends(fake)[0].input.requestId);
    expect(sends(fake)[1].input.permissionOverride).toBeUndefined();
    fireEvent.click(await screen.findByTestId("chat-retry"));
    await waitFor(() => expect(sends(fake)).toHaveLength(3));
    expect(sends(fake)[2].input).toEqual(sends(fake)[0].input);
  });

  it("offers no retry once its images are gone", async () => {
    Object.assign(URL, { createObjectURL: vi.fn((file: File) => `blob:${file.name}`), revokeObjectURL: vi.fn() });
    const { fake, remount } = await lose("OFFLINE", undefined, () => {
      fireEvent.change(screen.getByTestId("chat-composer-file-input"), { target: { files: [new File(["PNG"], "shot.png", { type: "image/png" })] } });
    });
    expect(screen.getByTestId("chat-retry")).toBeInTheDocument();
    // After a restart only what storage holds is left.
    const [sent] = sends(fake);
    act(() => revokeDrafts(window.localStorage));
    keepUnconfirmed(
      window.localStorage,
      { hostId: "local", supervisorId: "default", threadId: "thr-a" },
      { requestId: sent!.input.requestId!, prompt: "deploy it", coreHarness: null, modelOverride: null, effortOverride: null, permissionOverride: null, hadImages: true, sentAt: AT },
    );
    remount();
    expect(await screen.findByTestId("chat-unconfirmed-turn")).toHaveTextContent("Add the images again");
    expect(screen.queryByTestId("chat-retry")).toBeNull();
  });

  it("is dropped by Stop", async () => {
    const fake = createFakeChatTransport();
    await seedThread(fake, "thr-a", "Deploy");
    let settle: (value: unknown) => void = () => undefined;
    const run = ((op: ChatOp) => {
      if (op.op === "cancelTurn") return Promise.resolve({ ok: true, value: { cancelled: true, status: "cancelling" } });
      if (op.op !== "sendTurn") return fake.run(op);
      return new Promise<unknown>((resolve) => {
        settle = resolve;
      });
    }) as FakeChatTransport["run"];
    render(<SupervisorChatSurface client={createSupervisorChatClient(polledChatTransport({ ...fake, run }))} variant="desktop" threadId="thr-a" />);
    await screen.findByTestId("chat-turns-empty");
    typeAndSend("deploy it");
    fireEvent.click(await screen.findByTestId("chat-stop"));
    await act(async () => settle({ ok: false, error: { code: "OFFLINE", message: "lost", status: null, holderMachineId: null, holderLabel: null } }));
    expect(screen.queryByTestId("chat-unconfirmed-turn")).toBeNull();
  });
});

describe("Wave 1 & Wave 4 UI deltas (tool-call strips, cancelled turns, ErrorAction)", () => {
  it("renders live toolCallUpdated strips, collapsible settled toolCalls, caution failed tools, and cancelled partial turns", async () => {
    const fake = createFakeChatTransport();
    await seedThread(fake, "thr-a", "Tool run");
    fake.state.turns.push(
      {
        turnId: "t-user-1",
        threadId: "thr-a",
        role: "user",
        content: "run tests",
        status: "completed",
        stampId: null,
        stamp: null,
        recalledMemoryIds: [],
        durationMs: null,
        error: null,
        createdAt: "2026-12-25T00:00:01Z",
      },
      {
        turnId: "t-asst-1",
        threadId: "thr-a",
        role: "assistant",
        content: "All checks passed.",
        status: "completed",
        stampId: null,
        stamp: null,
        recalledMemoryIds: [],
        durationMs: 2400,
        error: null,
        createdAt: "2026-12-25T00:00:02Z",
        toolCalls: [
          { callId: "c1", name: "bash", status: "completed", summary: "cargo test", ok: true },
        ],
      },
      {
        turnId: "t-asst-2",
        threadId: "thr-a",
        role: "assistant",
        content: "Partial output before stop",
        status: "cancelled",
        stampId: null,
        stamp: null,
        recalledMemoryIds: [],
        durationMs: 900,
        error: null,
        createdAt: "2026-12-25T00:00:03Z",
        failureNote: true,
        toolCalls: [
          { callId: "c2", name: "deploy", status: "error", summary: "exit 1", ok: false },
        ],
      },
    );

    render(<SupervisorChatSurface client={createSupervisorChatClient(fake)} variant="desktop" threadId="thr-a" />);

    // Completed turn folds its successful tool-call strip under the Worked for toggle.
    const workedToggle = await screen.findByTestId("worked-for-toggle");
    expect(workedToggle).toHaveTextContent("Worked for");
    fireEvent.click(workedToggle);
    expect(screen.getByText(/Ran bash · cargo test/)).toBeInTheDocument();

    // Cancelled partial turn shows Stopped badge, partial content, and caution failed tool row inline.
    expect(screen.getByText("Partial output before stop")).toBeInTheDocument();
    expect(screen.getByTestId("chat-turn-status")).toHaveTextContent("Stopped");
    expect(screen.getByText(/Couldn't run deploy · exit 1/)).toBeInTheDocument();

    // Live toolCallUpdated renders tense-aware Running strip in streaming turn.
    act(() => {
      fake.emit({
        kind: "toolCallUpdated",
        threadId: "thr-a",
        turnId: "t-live",
        requestId: "req-live",
        callId: "c-live",
        name: "grep",
        status: "running",
        summary: "search src/",
        seq: 1,
      });
    });
    const streaming = await screen.findByTestId("chat-streaming-turn");
    expect(within(streaming).getByText(/Running grep · search src\//)).toBeInTheDocument();
  });

  it("renders structured ErrorAction recovery buttons for openSettings, link, and reconnect", async () => {
    const fake = createFakeChatTransport();
    await seedThread(fake, "thr-a", "Action check");
    const onOpenSettings = vi.fn();
    const onOpenExternal = vi.fn();
    const onReconnect = vi.fn();

    render(
      <SupervisorChatSurface
        client={createSupervisorChatClient(fake)}
        variant="desktop"
        threadId="thr-a"
        onOpenSettings={onOpenSettings}
        onOpenExternal={onOpenExternal}
        onReconnect={onReconnect}
      />,
    );
    await screen.findByTestId("chat-turns-empty");

    fake.failNext("sendTurn", {
      code: "INVALID_REQUEST",
      message: "raw",
      userMessage: "Configure your harness key first.",
      action: { kind: "openSettings", section: "supervisor", label: "Open supervisor settings" },
    });
    typeAndSend("hello");
    expect(await screen.findByTestId("chat-send-error")).toHaveTextContent("Configure your harness key first.");
    const settingsBtn = screen.getByTestId("chat-error-action");
    expect(settingsBtn).toHaveAttribute("data-action-kind", "openSettings");
    fireEvent.click(settingsBtn);
    expect(onOpenSettings).toHaveBeenCalledWith("supervisor");

    fake.failNext("sendTurn", {
      code: "INVALID_REQUEST",
      message: "raw",
      userMessage: "Check the docs.",
      action: { kind: "link", url: "https://ferryx.dev/docs", label: "View docs" },
    });
    typeAndSend("hello 2");
    await waitFor(() => expect(screen.getByTestId("chat-error-action")).toHaveAttribute("data-action-kind", "link"));
    fireEvent.click(screen.getByTestId("chat-error-action"));
    expect(onOpenExternal).toHaveBeenCalledWith("https://ferryx.dev/docs");

    fake.failNext("sendTurn", {
      code: "INVALID_REQUEST",
      message: "raw",
      userMessage: "Connection dropped.",
      action: { kind: "reconnect", target: "holder", label: "Reconnect" },
    });
    typeAndSend("hello 3");
    await waitFor(() => expect(screen.getByTestId("chat-error-action")).toHaveAttribute("data-action-kind", "reconnect"));
    fireEvent.click(screen.getByTestId("chat-error-action"));
    expect(onReconnect).toHaveBeenCalledWith("holder");
  });
});
