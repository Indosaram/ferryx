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

describe("synced memory from the chat header", () => {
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

  it("uses a custom scope menu with zero native <select> in SyncedMemoryDrawer", async () => {
    const fake = createFakeChatTransport();
    await seedThread(fake, "thr-a", "Release plan");
    render(
      <SupervisorChatSurface
        client={createSupervisorChatClient(fake)}
        variant="desktop"
       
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
});
