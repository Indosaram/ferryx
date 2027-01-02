import { afterEach, describe, expect, it, vi, type Mock } from "vitest";
import { StrictMode, createElement } from "react";
import { act, cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { DesktopChatPane } from "./DesktopChatPane";
import {
  desktopChatTransportFrom,
  type DesktopChatHandlers,
  type DesktopChatPromptRead,
  type DesktopChatResult,
} from "../lib/desktopChat";
import { DESKTOP_CHAT_FILE_CAPABILITY, type DesktopChatFileStaging } from "../lib/desktopChatLane";
import { RECONNECT_RETRY_MS } from "../lib/supervisorConnection";
import { ReferenceFileError, referenceSha256Hex } from "../remote/chat/referenceFiles";
import type { ReferenceHistoryPage, ReferencePrompt } from "../remote/chat/referenceTypes";
import type { TerminalActivityState } from "../lib/activity";
import type { TerminalSession } from "../lib/types";
import type { VoiceCallPort, VoiceCallStatus } from "../lib/voiceCall";
import * as voiceCallPortModule from "../lib/voiceCallPort";
import { TOGGLE_CHAT_DICTATION_EVENT } from "../lib/useTerminalDictation";

// Capture the workspace props each mount receives, then render the real component, so the
// lane-to-workspace seams (sentPrompts, attachments) are observable without changing behaviour.
const capturedWorkspaceProps = vi.hoisted(() => {
  const calls: Record<string, unknown>[] = [];
  return { calls };
});
vi.mock("../remote/chat/MobileChatWorkspace", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../remote/chat/MobileChatWorkspace")>();
  return {
    ...actual,
    MobileChatWorkspace: (props: Record<string, unknown>) => {
      capturedWorkspaceProps.calls.push(props);
      return createElement(actual.MobileChatWorkspace, props as unknown as Parameters<typeof actual.MobileChatWorkspace>[0]);
    },
  };
});

// The prompt card's answer-file seam is a prop the card forwards to the lane; recording the
// props keeps the wiring observable without depending on the card's own attach UI (lane G6).
const capturedPromptProps = vi.hoisted(() => {
  const calls: Record<string, unknown>[] = [];
  return { calls };
});
vi.mock("../remote/chat/ReferencePromptCard", async (importOriginal) => {
  const actual = await importOriginal<typeof import("../remote/chat/ReferencePromptCard")>();
  return {
    ...actual,
    ReferencePromptCard: (props: Record<string, unknown>) => {
      capturedPromptProps.calls.push(props);
      return createElement(actual.ReferencePromptCard, props as unknown as Parameters<typeof actual.ReferencePromptCard>[0]);
    },
  };
});

window.HTMLElement.prototype.scrollIntoView = vi.fn();

let sequence = 0;

function session(overrides: Partial<TerminalSession> = {}): TerminalSession {
  sequence += 1;
  return {
    id: `pane-${sequence}`,
    cwd: "/repo",
    workspaceId: "ws",
    worktree: null,
    backendSessionId: `be-${sequence}`,
    lifecycle: "running",
    ownerId: "owner",
    daemonEpoch: "1",
    agentType: "claude",
    ...overrides,
  };
}

function page(texts: readonly string[] = []): ReferenceHistoryPage {
  return {
    source: "claude-transcript",
    availability: "native",
    turns: texts.map((text, index) => ({ role: "user" as const, id: `t${index}`, parts: [{ kind: "text" as const, text }] })),
    hasMore: false,
    generation: "g1",
  };
}

const ok = <T,>(data: T): DesktopChatResult<T> => ({ ok: true, data });
const noPrompt: DesktopChatPromptRead = { prompt: null, screenRevision: null };

type CoreHandlerKind = "history" | "prompt" | "submit" | "stop" | "answer" | "resolvePrompt";
type ExtendedHandlerKind = Exclude<keyof DesktopChatHandlers, CoreHandlerKind>;
type MockHandlers = {
  [K in CoreHandlerKind]: Mock<DesktopChatHandlers[K]>;
} & {
  [K in ExtendedHandlerKind]?: Mock<NonNullable<DesktopChatHandlers[K]>>;
};

function handlers(overrides: Partial<MockHandlers> = {}): MockHandlers {
  return {
    history: vi.fn<DesktopChatHandlers["history"]>(async () => ok(page())),
    prompt: vi.fn<DesktopChatHandlers["prompt"]>(async () => ok(noPrompt)),
    submit: vi.fn<DesktopChatHandlers["submit"]>(async () => ok(null)),
    stop: vi.fn<DesktopChatHandlers["stop"]>(async () => ok(null)),
    answer: vi.fn<DesktopChatHandlers["answer"]>(async () => ok(null)),
    resolvePrompt: vi.fn<DesktopChatHandlers["resolvePrompt"]>(async () => ok(null)),
    ...overrides,
  };
}

function mount(s: TerminalSession, h = handlers(), onViewTerminal = vi.fn(), activityState?: TerminalActivityState) {
  const transport = desktopChatTransportFrom(h);
  capturedWorkspaceProps.calls.length = 0;
  capturedPromptProps.calls.length = 0;
  const view = render(
    <DesktopChatPane session={s} activityState={activityState} visible onViewTerminal={onViewTerminal} transport={transport} identity={{ hostId: "local" }} pollMs={0} />,
  );
  return { view, h, transport, onViewTerminal };
}

function type(text: string) {
  fireEvent.change(screen.getByTestId("chat-composer-textarea"), { target: { value: text } });
  fireEvent.click(screen.getByTestId("send-button"));
}

describe("DesktopChatPane", () => {
  afterEach(() => {
    cleanup();
    window.localStorage.clear();
  });

  it("reads history for the pane's own target and leaves the terminal switch to the pane toolbar", async () => {
    const s = session();
    const h = handlers({ history: vi.fn<DesktopChatHandlers["history"]>(async () => ok(page(["HISTORY_MARKER"]))) });
    mount(s, h);
    expect(await screen.findByText("HISTORY_MARKER")).toBeInTheDocument();
    expect(h.history.mock.calls[0][0].target.target).toEqual({
      hostId: "local",
      ownerId: "owner",
      epoch: "1",
      backendSessionId: s.backendSessionId,
    });
    expect(screen.queryByRole("button", { name: /terminal/i })).toBeNull();
  });

  it("reads with a live signal after StrictMode replays effects", async () => {
    const h = handlers({ history: vi.fn<DesktopChatHandlers["history"]>(async (_request, signal) => {
      signal.throwIfAborted();
      return ok(page(["STRICT_HISTORY"]));
    }) });
    render(
      <StrictMode>
        <DesktopChatPane session={session()} visible onViewTerminal={vi.fn()}
          transport={desktopChatTransportFrom(h)} identity={{ hostId: "local" }} pollMs={0} />
      </StrictMode>,
    );
    expect(await screen.findByText("STRICT_HISTORY")).toBeInTheDocument();
  });

  it("submits the trimmed text as a chat-origin payload", async () => {
    const { h } = mount(session());
    await waitFor(() => expect(h.history).toHaveBeenCalled());
    type("  run the tests  ");
    await waitFor(() => expect(h.submit).toHaveBeenCalledTimes(1));
    expect(h.submit.mock.calls[0][0].params).toEqual({ text: "run the tests", attachmentIds: [], origin: "chat" });
    expect(h.submit.mock.calls[0][0].registryId).toBe("claude");
  });

  it("puts a refused message back in the box and says so", async () => {
    const h = handlers({
      submit: vi.fn<DesktopChatHandlers["submit"]>(async () => ({ ok: false, code: "INTERNAL", message: "no" })),
    });
    mount(session(), h);
    await waitFor(() => expect(h.history).toHaveBeenCalled());
    type("REFUSED_DRAFT");
    await waitFor(() =>
      expect((screen.getByTestId("chat-composer-textarea") as HTMLTextAreaElement).value).toBe("REFUSED_DRAFT"),
    );
    expect(screen.getByTestId("chat-history-warning")).toHaveTextContent("not delivered");
  });

  it("keeps the draft when the pane is unmounted for terminal mode and mounted again", async () => {
    const s = session();
    const first = mount(s);
    fireEvent.change(screen.getByTestId("chat-composer-textarea"), { target: { value: "KEPT_DRAFT" } });
    first.view.unmount();
    mount(s);
    expect((screen.getByTestId("chat-composer-textarea") as HTMLTextAreaElement).value).toBe("KEPT_DRAFT");
  });

  it("stops a working agent with its provider interrupt, and refuses where the agent is unknown", async () => {
    const working = mount(session(), undefined, undefined, "working");
    fireEvent.click(await screen.findByTestId("stop-button"));
    await waitFor(() => expect(working.h.stop).toHaveBeenCalledTimes(1));
    expect(working.h.stop.mock.calls[0][0].params).toEqual({ capability: "providerInterrupt" });
    cleanup();

    const shell = mount(session({ agentType: null }), undefined, undefined, "working");
    fireEvent.click(await screen.findByTestId("stop-button"));
    expect(await screen.findByTestId("chat-history-warning")).toHaveTextContent("Stop isn't available");
    expect(shell.h.stop).not.toHaveBeenCalled();
  });

  it("answers the prompt bound to its screen revision", async () => {
    const prompt: ReferencePrompt = {
      id: "p1",
      agent: "claude",
      kind: "question",
      title: "Question",
      question: "Which model?",
      options: [{ label: "A" }, { label: "B" }],
      multiSelect: false,
    };
    const h = handlers({ prompt: vi.fn<DesktopChatHandlers["prompt"]>(async () => ok({ prompt, screenRevision: "rev-3" })) });
    mount(session(), h);
    fireEvent.click(await screen.findByTestId("reference-prompt-option-1"), { detail: 1 });
    fireEvent.click(screen.getByTestId("reference-prompt-submit"), { detail: 1 });
    await waitFor(() => expect(h.answer).toHaveBeenCalledTimes(1));
    expect(h.answer.mock.calls[0][0].params).toEqual({ promptId: "p1", screenRevision: "rev-3", answer: { optionIndex: 1 } });
  });

  it("shows an exited session read-only and never asks for its prompt", async () => {
    const h = handlers({ history: vi.fn<DesktopChatHandlers["history"]>(async () => ok(page(["OLD_TURN"]))) });
    mount(session({ lifecycle: "exited" }), h);
    expect(await screen.findByText("OLD_TURN")).toBeInTheDocument();
    expect(screen.getByTestId("desktop-chat-pane")).toHaveAttribute("data-exited", "true");
    expect(screen.getByTestId("chat-composer-textarea")).toBeDisabled();
    expect(screen.getByTestId("chat-composer-warning")).toHaveTextContent("has exited");
    expect(h.prompt).not.toHaveBeenCalled();
  });

  it("aborts a read for the previous target and never shows its answer", async () => {
    let release!: (value: DesktopChatResult<ReferenceHistoryPage>) => void;
    const signals: AbortSignal[] = [];
    const h = handlers({
      history: vi.fn<DesktopChatHandlers["history"]>(async (request, signal) => {
        signals.push(signal);
        if (request.target.target.backendSessionId === "be-old") {
          return new Promise<DesktopChatResult<ReferenceHistoryPage>>((resolve) => {
            release = resolve;
          });
        }
        return ok(page(["NEW_TARGET_TURN"]));
      }),
    });
    const transport = desktopChatTransportFrom(h);
    const props = { visible: true, onViewTerminal: vi.fn(), transport, identity: { hostId: "local" }, pollMs: 0 };
    const { rerender } = render(<DesktopChatPane {...props} session={session({ backendSessionId: "be-old" })} />);
    await waitFor(() => expect(signals).toHaveLength(1));
    rerender(<DesktopChatPane {...props} session={session({ backendSessionId: "be-new" })} />);
    expect(await screen.findByText("NEW_TARGET_TURN")).toBeInTheDocument();
    expect(signals[0].aborted).toBe(true);
    release(ok(page(["STALE_TURN"])));
    await waitFor(() => expect(screen.getByText("NEW_TARGET_TURN")).toBeInTheDocument());
    expect(screen.queryByText("STALE_TURN")).not.toBeInTheDocument();
  });

  it("omits the attachment control when no file staging transport is supplied, and renders it when supplied", async () => {
    const h = handlers();
    const transport = desktopChatTransportFrom(h);
    const s = session();
    const { rerender } = render(
      <DesktopChatPane session={s} visible onViewTerminal={vi.fn()} transport={transport} identity={{ hostId: "local" }} pollMs={0} />,
    );
    await waitFor(() => expect(h.history).toHaveBeenCalled());
    expect(screen.queryByTestId("attach-file-button")).not.toBeInTheDocument();

    const fileStaging: DesktopChatFileStaging = {
      capabilities: [DESKTOP_CHAT_FILE_CAPABILITY],
      transport: {
        stage: vi.fn(async () => ({
          receipt: { hostId: "local", attachmentId: "att-1", sha256: "0".repeat(64), sizeBytes: 1, mediaType: "text/plain" },
          displayName: "a.txt",
          mentionText: "@a.txt ",
        })),
        cancel: vi.fn(async () => true),
        remove: vi.fn(async () => true),
      },
    };
    rerender(
      <DesktopChatPane session={s} visible onViewTerminal={vi.fn()} transport={transport} identity={{ hostId: "local" }} pollMs={0} fileStaging={fileStaging} />,
    );
    expect(screen.getByTestId("attach-file-button")).toBeInTheDocument();
  });

  it("derives sentPrompts from the lane's own user turns, deduplicated in order", async () => {
    const mixed: ReferenceHistoryPage = {
      source: "claude-transcript",
      availability: "native",
      turns: [
        { role: "user", id: "t0", parts: [{ kind: "text", text: "run the suite" }] },
        { role: "assistant", id: "t1", parts: [{ kind: "text", text: "suite failed" }] },
        { role: "user", id: "t2", parts: [{ kind: "text", text: "run the suite" }] },
        { role: "user", id: "t3", parts: [{ kind: "text", text: "fix it then" }] },
      ],
      hasMore: false,
      generation: "g1",
    };
    mount(session(), handlers({ history: vi.fn<DesktopChatHandlers["history"]>(async () => ok(mixed)) }));
    await screen.findByText("suite failed");
    const latest = capturedWorkspaceProps.calls.at(-1) ?? {};
    expect(latest.sentPrompts).toEqual(["run the suite", "fix it then"]);
  });

  it("gives the prompt card an answer-file seam that stages on the pane's host and hands back receipts", async () => {
    const prompt: ReferencePrompt = {
      id: "p-files",
      agent: "claude",
      kind: "question",
      title: "Question",
      question: "Attach the failing log",
      options: [{ label: "A" }],
      multiSelect: false,
    };
    const stage = vi.fn<DesktopChatFileStaging["transport"]["stage"]>(async (target, payload) => ({
      receipt: {
        hostId: target.hostId,
        attachmentId: "att-answer",
        sha256: await referenceSha256Hex(new TextEncoder().encode("log")),
        sizeBytes: payload.sizeBytes,
        mediaType: payload.mediaType,
      },
      displayName: payload.name,
      mentionText: `@${payload.name} `,
    }));
    const fileStaging: DesktopChatFileStaging = {
      capabilities: [DESKTOP_CHAT_FILE_CAPABILITY],
      transport: { stage, cancel: vi.fn(async () => true), remove: vi.fn(async () => true) },
    };
    const s = session();
    const h = handlers({ prompt: vi.fn<DesktopChatHandlers["prompt"]>(async () => ok({ prompt, screenRevision: "rev-1" })) });
    render(
      <DesktopChatPane session={s} visible onViewTerminal={vi.fn()} transport={desktopChatTransportFrom(h)}
        identity={{ hostId: "local" }} pollMs={0} fileStaging={fileStaging} />,
    );
    await waitFor(() => expect(capturedPromptProps.calls.length).toBeGreaterThan(0));
    const attach = capturedPromptProps.calls.at(-1)?.onAttachAnswerFiles as
      | ((files: readonly File[]) => Promise<readonly { mentionText: string }[]>)
      | undefined;
    expect(attach).toBeTypeOf("function");

    const bytes = new TextEncoder().encode("log");
    const file = new File([bytes], "fail.log", { type: "text/plain" });
    Object.defineProperty(file, "arrayBuffer", { value: async () => bytes.slice().buffer });
    const receipts = await attach!([file]);
    // The card's answer text carries this mention: the staged file's own relative path.
    expect(receipts.map((each) => each.mentionText)).toEqual(["@fail.log "]);
    expect(stage).toHaveBeenCalledTimes(1);
    expect(stage.mock.calls[0]?.[0]).toMatchObject({ backendSessionId: s.backendSessionId });
  });

  it("adds no answer-file seam where the pane has no staging route", async () => {
    const prompt: ReferencePrompt = {
      id: "p-no-files",
      agent: "claude",
      kind: "question",
      title: "Question",
      question: "Which model?",
      options: [{ label: "A" }],
      multiSelect: false,
    };
    mount(session(), handlers({ prompt: vi.fn<DesktopChatHandlers["prompt"]>(async () => ok({ prompt, screenRevision: "rev-1" })) }));
    await waitFor(() => expect(capturedPromptProps.calls.length).toBeGreaterThan(0));
    expect(capturedPromptProps.calls.at(-1)).not.toHaveProperty("onAttachAnswerFiles");
  });

  it("scopes the answer set to the pane's own chat target key", async () => {
    const prompt: ReferencePrompt = {
      id: "p-scope",
      agent: "claude",
      kind: "question",
      title: "Question",
      question: "Which model?",
      options: [{ label: "A" }],
      multiSelect: false,
    };
    const fileStaging: DesktopChatFileStaging = {
      capabilities: [DESKTOP_CHAT_FILE_CAPABILITY],
      transport: { stage: vi.fn(), cancel: vi.fn(async () => true), remove: vi.fn(async () => true) },
    };
    const s = session();
    capturedPromptProps.calls.length = 0;
    const transport = desktopChatTransportFrom(
      handlers({ prompt: vi.fn<DesktopChatHandlers["prompt"]>(async () => ok({ prompt, screenRevision: "rev-1" })) }),
    );
    render(
      <DesktopChatPane session={s} visible onViewTerminal={vi.fn()} transport={transport}
        identity={{ hostId: "local" }} pollMs={0} fileStaging={fileStaging} />,
    );
    await waitFor(() => expect(capturedPromptProps.calls.length).toBeGreaterThan(0));
    // The same key the remote surface uses as `chatTargetKey`: prompt ids are content hashes,
    // so two panes asking one question would otherwise share a single answer set.
    expect(capturedPromptProps.calls.at(-1)?.answerScope).toBe(
      `local|owner|1|${s.backendSessionId}`,
    );
  });

  it.each([
    ["ownerTooOld", "Update Ferryx on studio to use chat there."],
    ["unreachable", "Reconnecting…"],
    ["repairRequired", "Pair studio again to use chat."],
    ["expired", "This pane's session on studio has ended."],
  ])("shows the banner when the owning host refuses a read for %s", async (cause, sentence) => {
    const refused: DesktopChatResult<ReferenceHistoryPage> = {
      ok: false,
      code: "UNSUPPORTED",
      message: "wire text the pane never shows",
      details: { hostId: "host-9", hostLabel: "studio", cause },
    };
    const { onViewTerminal } = mount(session(), handlers({
      history: vi.fn<DesktopChatHandlers["history"]>(async () => refused),
    }));
    const banner = await screen.findByTestId("chat-host-refusal");
    expect(banner).toHaveTextContent(sentence);
    expect(banner).not.toHaveTextContent("wire text");
    if (cause === "unreachable") {
      expect(banner).toHaveAttribute("role", "status");
      expect(banner).not.toHaveTextContent("studio");
      expect(screen.queryByTestId("chat-host-refusal-retry")).toBeNull();
      expect(screen.queryByTestId("chat-host-refusal-terminal")).toBeNull();
    } else if (cause === "ownerTooOld") {
      expect(screen.queryByTestId("chat-host-refusal-retry")).toBeNull();
      fireEvent.click(screen.getByTestId("chat-host-refusal-terminal"));
      expect(onViewTerminal).toHaveBeenCalledTimes(1);
    } else {
      expect(screen.getByTestId("chat-host-refusal-retry")).toBeInTheDocument();
      expect(screen.queryByTestId("chat-host-refusal-terminal")).toBeNull();
    }
  });

  it("offers to restart a session that ended, which asking its host again cannot do", async () => {
    const onRestartPane = vi.fn();
    render(
      <DesktopChatPane session={session()} visible onViewTerminal={vi.fn()} onRestartPane={onRestartPane}
        transport={desktopChatTransportFrom(handlers({
          history: vi.fn<DesktopChatHandlers["history"]>(async () => ({
            ok: false, code: "SESSION_EXPIRED", message: "gone",
            details: { hostId: "host-9", hostLabel: "studio", cause: "expired" },
          })),
        }))} identity={{ hostId: "local" }} pollMs={0} />,
    );
    fireEvent.click(await screen.findByTestId("chat-host-refusal-restart"));
    expect(onRestartPane).toHaveBeenCalledTimes(1);
    expect(screen.queryByTestId("chat-host-refusal-retry")).toBeNull();
    expect(screen.queryByTestId("chat-host-refusal-terminal")).toBeNull();
  });

  it("shows only a reconnecting spinner when the owning host is unreachable on first open and retries by itself", async () => {
    vi.useFakeTimers();
    try {
      const history = vi.fn<DesktopChatHandlers["history"]>()
        .mockResolvedValueOnce({
          ok: false,
          code: "HOST_UNAVAILABLE",
          message: "no route",
          details: { hostId: "host-9", hostLabel: "studio", cause: "unreachable" },
        })
        .mockResolvedValue(ok(page(["FIRST_TURN"])));
      mount(session(), handlers({ history }));
      await act(async () => {
        await vi.advanceTimersByTimeAsync(0);
      });
      const banner = screen.getByTestId("chat-host-refusal");
      expect(banner).toHaveAttribute("role", "status");
      expect(banner).toHaveTextContent("Reconnecting…");
      expect(banner).not.toHaveTextContent("studio");
      expect(screen.queryByTestId("chat-host-refusal-retry")).toBeNull();
      expect(screen.queryByTestId("chat-host-refusal-terminal")).toBeNull();
      // No transcript has been read, so no empty chat or composer sits under the banner, and the
      // workspace stays unmounted while the banner shows.
      expect(screen.queryByTestId("chat-composer-textarea")).toBeNull();

      await act(async () => {
        await vi.advanceTimersByTimeAsync(RECONNECT_RETRY_MS);
      });
      expect(screen.getByText("FIRST_TURN")).toBeInTheDocument();
      expect(screen.getByTestId("chat-composer-textarea")).toBeInTheDocument();
      expect(screen.queryByTestId("chat-host-refusal")).toBeNull();
    } finally {
      vi.useRealTimers();
    }
  });

  it("keeps the loaded transcript under the banner when the host drops after a read", async () => {
    let refuse = false;
    const history = vi.fn<DesktopChatHandlers["history"]>(async () => refuse
      ? {
        ok: false,
        code: "HOST_UNAVAILABLE",
        message: "no route",
        details: { hostId: "host-9", hostLabel: "studio", cause: "unreachable" },
      }
      : ok(page(["KEPT_TURN"])));
    mount(session(), handlers({ history }));
    expect(await screen.findByText("KEPT_TURN")).toBeInTheDocument();
    refuse = true;
    const reads = history.mock.calls.length;
    // The pane reads again whenever the window becomes visible.
    fireEvent(document, new Event("visibilitychange"));
    await waitFor(() => expect(history.mock.calls.length).toBeGreaterThan(reads));
    expect(await screen.findByTestId("chat-host-refusal")).toBeInTheDocument();
    expect(screen.getByText("KEPT_TURN")).toBeInTheDocument();
  });

  it.each([
    ["ownerTooOld", "Update Ferryx on studio to use chat there."],
    ["unreachable", "Reconnecting…"],
    ["repairRequired", "Pair studio again to use chat."],
    ["expired", "This pane's session on studio has ended."],
    // This computer's own daemon predates the forward: it names no host.
    ["localDaemonTooOld", "Update Ferryx on this computer to use chat here: its background service is older than this app."],
  ])("names the refusal when a file is refused for %s", async (cause, sentence) => {
    const details = cause === "localDaemonTooOld" ? { cause } : { hostId: "host-9", hostLabel: "studio", cause };
    const stage = vi.fn<DesktopChatFileStaging["transport"]["stage"]>(async () => {
      throw new ReferenceFileError("UNSUPPORTED", "wire text the pane never shows", false, details);
    });
    const fileStaging: DesktopChatFileStaging = {
      capabilities: [DESKTOP_CHAT_FILE_CAPABILITY],
      transport: { stage, cancel: vi.fn(async () => true), remove: vi.fn(async () => true) },
    };
    const onViewTerminal = vi.fn();
    capturedWorkspaceProps.calls.length = 0;
    render(
      <DesktopChatPane session={session()} visible onViewTerminal={onViewTerminal}
        transport={desktopChatTransportFrom(handlers())} identity={{ hostId: "local" }} pollMs={0} fileStaging={fileStaging} />,
    );
    await waitFor(() => expect(capturedWorkspaceProps.calls.at(-1)?.disabled).toBe(false));
    const attachFiles = capturedWorkspaceProps.calls.at(-1)?.onAttachFiles as (files: readonly File[], caret: number) => void;
    const bytes = new TextEncoder().encode("log");
    const file = new File([bytes], "fail.log", { type: "text/plain" });
    Object.defineProperty(file, "arrayBuffer", { value: async () => bytes.slice().buffer });
    await act(async () => { attachFiles([file], 0); });

    const banner = await screen.findByTestId("chat-host-refusal");
    expect(stage).toHaveBeenCalledTimes(1);
    expect(banner).toHaveTextContent(sentence);
    expect(screen.queryByText("wire text the pane never shows")).toBeNull();
    // The banner names the refusal once; the composer does not repeat it as an attach error.
    expect(capturedWorkspaceProps.calls.at(-1)?.attachError).toBeNull();
    if (cause === "unreachable") {
      expect(banner).toHaveAttribute("role", "status");
      expect(banner).not.toHaveTextContent("studio");
      expect(screen.queryByTestId("chat-host-refusal-retry")).toBeNull();
      expect(screen.queryByTestId("chat-host-refusal-terminal")).toBeNull();
    } else if (cause === "ownerTooOld" || cause === "localDaemonTooOld") {
      // Retry cannot help an older Ferryx, on the owner or on this computer.
      expect(screen.queryByTestId("chat-host-refusal-retry")).toBeNull();
      fireEvent.click(screen.getByTestId("chat-host-refusal-terminal"));
      expect(onViewTerminal).toHaveBeenCalledTimes(1);
    } else {
      expect(screen.getByTestId("chat-host-refusal-retry")).toBeInTheDocument();
      expect(screen.queryByTestId("chat-host-refusal-terminal")).toBeNull();
    }
  });

  it("asks the owning host again on Retry and drops the refusal once it answers", async () => {
    const history = vi.fn<DesktopChatHandlers["history"]>()
      .mockResolvedValueOnce({
        ok: false,
        code: "REPAIR_REQUIRED",
        message: "no route",
        details: { hostId: "host-9", hostLabel: "studio", cause: "repairRequired" },
      })
      .mockResolvedValue(ok(page(["BACK_ONLINE"])));
    mount(session(), handlers({ history }));
    fireEvent.click(await screen.findByTestId("chat-host-refusal-retry"));
    expect(await screen.findByText("BACK_ONLINE")).toBeInTheDocument();
    expect(screen.queryByTestId("chat-host-refusal")).toBeNull();
  });

  it("keeps today's refresh warning for a refusal that names no cause", async () => {
    mount(session(), handlers({
      history: vi.fn<DesktopChatHandlers["history"]>(async () => ({ ok: false, code: "INTERNAL", message: "no" })),
    }));
    expect(await screen.findByTestId("chat-history-warning")).toBeInTheDocument();
    expect(screen.queryByTestId("chat-host-refusal")).toBeNull();
  });

  it("prunes the pane's staged answer sets once its prompt request resolves", async () => {
    const { referenceAnswerAttachmentStore } = await import(
      "../remote/chat/promptAttach/referencePromptAttach"
    );
    const s = session();
    const scope = `local|owner|1|${s.backendSessionId}`;
    // A file staged for this pane's question: its key is `<scope>\0<promptId>`.
    referenceAnswerAttachmentStore.add(`${scope}\u0000p-clear`, [
      new File([new TextEncoder().encode("x")], "keep.log", { type: "text/plain" }),
    ]);
    expect(referenceAnswerAttachmentStore.get(`${scope}\u0000p-clear`)).toHaveLength(1);

    mount(
      s,
      handlers({ prompt: vi.fn<DesktopChatHandlers["prompt"]>(async () => ok({ prompt: null, screenRevision: null })) }),
    );
    // No prompt on the pane: the thread moved past the question, so its files go with it.
    await waitFor(() =>
      expect(referenceAnswerAttachmentStore.get(`${scope}\u0000p-clear`)).toHaveLength(0),
    );
  });

  it("wires capabilities controls, applyControl, controlNotice, and @file workspace search", async () => {
    const historyPage: ReferenceHistoryPage = {
      source: "claude-transcript",
      availability: "native",
      turns: [],
      hasMore: false,
      generation: "g1",
      composer: {
        models: {
          current: "claude-opus-4",
          choices: [{ id: "claude-opus-4", label: "Opus 4", efforts: ["medium", "high"] }],
          apply: "command",
        },
        options: [
          {
            id: "permission",
            label: "Permission",
            values: ["supervised", "auto"],
            current: "supervised",
            apply: "command",
          },
          {
            id: "execution_mode",
            label: "Execution mode",
            values: ["build", "plan"],
            current: "build",
            apply: "command",
          },
        ],
        slashCommands: [],
        followUp: { queue: true, steer: true },
      },
    };
    const control = vi.fn<NonNullable<DesktopChatHandlers["control"]>>(async () =>
      ok({ status: "applied" }),
    );
    const workspaceFiles = vi.fn<NonNullable<DesktopChatHandlers["workspaceFiles"]>>(async () =>
      ok({ files: ["src/App.tsx"] }),
    );
    const h = handlers({
      history: vi.fn<DesktopChatHandlers["history"]>(async () => ok(historyPage)),
      control,
      workspaceFiles,
    });
    mount(session(), h);
    await waitFor(() => expect(capturedWorkspaceProps.calls.at(-1)?.permissionControl).toBeDefined());
    const latest = capturedWorkspaceProps.calls.at(-1) ?? {};
    expect(latest.executionModeControl).toBeDefined();
    expect(latest.thinkingControl).toBeDefined();

    const permission = latest.permissionControl as { onChange: (mode: string) => void };
    await act(async () => {
      permission.onChange("auto");
    });
    await waitFor(() => expect(control).toHaveBeenCalledTimes(1));
    expect(control.mock.calls[0]?.[0].params).toEqual({
      controlId: "permission",
      valueId: "auto",
      apply: "command",
    });
    await waitFor(() =>
      expect(capturedWorkspaceProps.calls.at(-1)?.controlNotice).toEqual({
        status: "applied",
        message: "Applied.",
      }),
    );

    const chipSources = capturedWorkspaceProps.calls.at(-1)?.chipSources as
      | { files?: (query: string) => Promise<readonly { id: string; kind: string; label: string }[]> }
      | undefined;
    expect(chipSources?.files).toBeTypeOf("function");
    const items = await chipSources!.files!("App");
    expect(workspaceFiles).toHaveBeenCalledTimes(1);
    expect(workspaceFiles.mock.calls[0]?.[0].params).toEqual({ q: "App", limit: 40 });
    expect(items).toEqual([{ id: "src/App.tsx", kind: "file", label: "src/App.tsx" }]);
  });

  it("wires follow-up queue actions, workspace label fallback, header pills, and reference context", async () => {
    const payload = vi.fn<NonNullable<DesktopChatHandlers["payload"]>>(async () =>
      ok({
        status: "loaded" as const,
        kind: "output" as const,
        body: "FULL_PAYLOAD_OUTPUT",
        byteLength: 19,
        digest: "0".repeat(64),
        cap: 65_536,
        truncated: false as const,
      }),
    );
    const h = handlers({ payload });
    const s = session({ cwd: "/Users/dev/ferryx", worktree: null, lifecycle: "working" });
    capturedWorkspaceProps.calls.length = 0;
    render(
      <DesktopChatPane
        session={s}
        visible
        onViewTerminal={vi.fn()}
        transport={desktopChatTransportFrom(h)}
        identity={{ hostId: "local" }}
        pollMs={0}
        branchName="feat/chat-parity"
        prBadge={{ number: 42, state: "open", url: "https://github.com/org/repo/pull/42" }}
      />,
    );
    await waitFor(() => expect(h.history).toHaveBeenCalled());
    const latest = capturedWorkspaceProps.calls.at(-1) ?? {};
    expect(latest.workspaceLabel).toBe("ferryx");
    expect(latest.headerBranch).toBe("feat/chat-parity");
    expect(latest.headerPr).toEqual({ number: 42, state: "open", url: "https://github.com/org/repo/pull/42" });
    expect(latest.onQueueMessage).toBeTypeOf("function");
    expect(latest.onCancelQueued).toBeTypeOf("function");
    expect(latest.onEditQueued).toBeTypeOf("function");
    expect(latest.onSendQueuedNow).toBeTypeOf("function");
    expect(latest.onRetryQueued).toBeTypeOf("function");
    expect(latest.onInterruptQueued).toBeTypeOf("function");
    expect(latest.attachmentPreviewUrl).toBeTypeOf("function");

    const refCtx = latest.referenceContext as {
      onLoadPayload?: (payloadRef: { ref: string; byteLength: number; digest: string; truncated: boolean }) => void;
      resolveImageUrl?: (image: { mediaType: string; ref: string }) => string | null;
      loadedPayloads?: Record<string, { status: string; body?: string }>;
    };
    expect(refCtx?.onLoadPayload).toBeTypeOf("function");
    expect(refCtx?.resolveImageUrl).toBeTypeOf("function");
    await act(async () => {
      refCtx.onLoadPayload!({ ref: "pay-1", byteLength: 19, digest: "0".repeat(64), truncated: false });
    });
    await waitFor(() => expect(payload).toHaveBeenCalledTimes(1));
    await waitFor(() => {
      const nextCtx = capturedWorkspaceProps.calls.at(-1)?.referenceContext as {
        loadedPayloads?: Record<string, { status: string; body?: string }>;
      };
      expect(nextCtx?.loadedPayloads?.["pay-1"]).toMatchObject({
        status: "loaded",
        body: "FULL_PAYLOAD_OUTPUT",
      });
    });
  });

  it("maps CONTROL_CONFLICT to a plain warning instead of showing the raw message", async () => {
    mount(
      session(),
      handlers({
        history: vi.fn<DesktopChatHandlers["history"]>(async () => ({
          ok: false,
          code: "CONTROL_CONFLICT",
          message: "Multiple Claude sessions share this working directory.",
        })),
      }),
    );
    const warning = await screen.findByTestId("chat-history-warning");
    expect(warning).toHaveTextContent("This terminal is open on another device.");
    expect(warning).not.toHaveTextContent("Multiple Claude sessions");
  });

  it("enables hostStt dictation with workspace/branch vocabulary hints, omits auto-TTS voiceConversation, and toggles via shortcut event", async () => {
    const status: VoiceCallStatus = {
      available: true,
      reason: null,
      sttSource: "apple_speech",
      speakAvailable: true,
      speakReason: null,
      sttModel: "apple-speech",
      ttsModel: "tts-1",
      ttsVoice: "alloy",
      sampleRate: 16_000,
      channels: 1,
      maxUtteranceMs: 30_000,
      minSpeechMs: 400,
      silenceMs: 700,
    };
    const fakePort: VoiceCallPort = {
      status: vi.fn(async () => status),
      record: vi.fn(async () => "WAV_DATA"),
      stopRecording: vi.fn(),
      transcribe: vi.fn(async () => "run the unit tests"),
      speak: vi.fn(async () => ({ audioBase64: "", mimeType: "audio/wav", characters: 0, durationMs: 0 })),
      play: vi.fn(async () => undefined),
      stopPlayback: vi.fn(),
    };
    const spy = vi.spyOn(voiceCallPortModule, "desktopVoicePort").mockReturnValue(fakePort);
    try {
      const s = session({
        cwd: "/Users/dev/ferryx",
        worktree: { wsId: "ws-1", slug: "voice-stt" },
      });
      const h = handlers();
      capturedWorkspaceProps.calls.length = 0;
      render(
        <DesktopChatPane
          session={s}
          visible
          active
          onViewTerminal={vi.fn()}
          transport={desktopChatTransportFrom(h)}
          identity={{ hostId: "local" }}
          pollMs={0}
          workspaceLabel="Ferryx"
          branchName="feat/voice-local-stt"
          title="Agent Chat"
        />,
      );

      const micButton = await screen.findByTestId("dictation-mic-button");
      expect(micButton).toBeInTheDocument();
      // Regular agent tabs must NOT render V1 auto-TTS voice conversation button.
      expect(screen.queryByTestId("voice-conversation-button")).not.toBeInTheDocument();
      expect(capturedWorkspaceProps.calls.at(-1)?.voiceConversation).toBeUndefined();

      // Shortcut event for another session is ignored.
      act(() => {
        window.dispatchEvent(
          new CustomEvent(TOGGLE_CHAT_DICTATION_EVENT, { detail: { sessionId: "other-pane" } }),
        );
      });
      expect(fakePort.record).not.toHaveBeenCalled();

      // Shortcut event for this active visible pane triggers dictation into the composer draft.
      act(() => {
        window.dispatchEvent(
          new CustomEvent(TOGGLE_CHAT_DICTATION_EVENT, { detail: { sessionId: s.id } }),
        );
      });

      await waitFor(() => expect(fakePort.transcribe).toHaveBeenCalledTimes(1));
      expect(fakePort.transcribe).toHaveBeenCalledWith("WAV_DATA", {
        vocabulary: ["Ferryx", "voice-stt", "feat/voice-local-stt", "Agent Chat"],
      });
      await waitFor(() =>
        expect((screen.getByTestId("chat-composer-textarea") as HTMLTextAreaElement).value).toBe(
          "run the unit tests",
        ),
      );
      // Dictation lands in the draft only; user reviews and presses Enter explicitly.
      expect(h.submit).not.toHaveBeenCalled();
    } finally {
      spy.mockRestore();
    }
  });

  it("honors an explicit caller hostStt override instead of probing desktopVoicePort", async () => {
    const defaultPortSpy = vi.spyOn(voiceCallPortModule, "desktopVoicePort");
    try {
      const customPort = {
        status: vi.fn(async () => ({
          available: true,
          reason: null,
          sttSource: "key" as const,
          speakAvailable: false,
          speakReason: null,
          sttModel: "whisper-1",
          ttsModel: null,
          ttsVoice: "alloy",
          sampleRate: 16_000,
          channels: 1,
          maxUtteranceMs: 30_000,
          minSpeechMs: 400,
          silenceMs: 700,
        })),
        record: vi.fn(async () => "CUSTOM_WAV"),
        stopRecording: vi.fn(),
        transcribe: vi.fn(async () => "custom transcript"),
      };
      const customTranscribe = vi.fn(async () => "custom transcript");
      const s = session();
      render(
        <DesktopChatPane
          session={s}
          visible
          onViewTerminal={vi.fn()}
          transport={desktopChatTransportFrom(handlers())}
          identity={{ hostId: "local" }}
          pollMs={0}
          hostStt={{ port: customPort, enabled: true, transcribe: customTranscribe }}
        />,
      );

      fireEvent.click(await screen.findByTestId("dictation-mic-button"));
      await waitFor(() => expect(customTranscribe).toHaveBeenCalledTimes(1));
      expect((screen.getByTestId("chat-composer-textarea") as HTMLTextAreaElement).value).toBe(
        "custom transcript",
      );
    } finally {
      defaultPortSpy.mockRestore();
    }
  });
});
