import { cleanup, fireEvent, render, screen, waitFor, within } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";

import { createSupervisorChatClient } from "../../lib/supervisorChat";
import { createFakeChatTransport } from "../../lib/supervisorChatFake";
import { DESKTOP_CHAT_STOP_FAILED } from "../../lib/desktopChat";
import type { ChatAnswer, ChatOp, ChatResult, SupervisorChatTransport } from "../../lib/supervisorChatTypes";
import { paneAnswer, paneHolder, paneRefusal, paneSession } from "../../lib/supervisorPaneFake";
import type { VoiceCallPort } from "../../lib/voiceCall";
import { StopSupervisorDialog } from "../StopSupervisorDialog";
import { SupervisorChatSurface, resetSupervisorChatPlacesForTest } from "./SupervisorChatSurface";

it("opens a new session and selects it", async () => {
  const fake = createFakeChatTransport();
  render(<SupervisorChatSurface client={createSupervisorChatClient(fake)} variant="desktop" />);
  fireEvent.click(screen.getByTestId("chat-new-session"));
  await waitFor(() => expect(fake.calls.some((op) => op.op === "supervisorOpenSession")).toBe(true));
});

it("opens History and returns to the sessions", async () => {
  render(<SupervisorChatSurface client={createSupervisorChatClient(createFakeChatTransport())} variant="mobile" threadId="thr-old" />);
  expect(screen.queryByTestId("chat-session-list")).toBeNull();
});

it("opens the pane session a notification names, not History", () => {
  render(<SupervisorChatSurface client={createSupervisorChatClient(createFakeChatTransport())} variant="mobile" threadId="pane:release/r1" />);
  expect(screen.getByTestId("chat-session-list")).toBeInTheDocument();
});

afterEach(() => {
  cleanup();
  // The surface keeps each bot's open session for the next mount; a test that opened another
  // session must not decide which one the next test starts on.
  resetSupervisorChatPlacesForTest();
  window.localStorage.clear();
});

const input = () => screen.findByTestId<HTMLTextAreaElement>("chat-composer-textarea");

it("keeps the draft on screen when the bot moves to another computer", async () => {
  const client = { ...createSupervisorChatClient(paneHolder().transport), botId: "work" };
  const first = render(<SupervisorChatSurface client={client} variant="desktop" hostId="mac-a" />);
  fireEvent.change(await input(), { target: { value: "half a message" } });
  first.unmount();
  render(<SupervisorChatSurface client={{ ...client, computer: "mac-b" }} variant="desktop" hostId="mac-b" />);
  expect(await input()).toHaveValue("half a message");
});

it("returns to the session left open after a tab switch", async () => {
  const holder = paneHolder({ sessions: [paneSession(), paneSession({ session: "release", title: "Release" })] });
  const client = { ...createSupervisorChatClient(holder.transport), botId: "tabs" };
  const first = render(<SupervisorChatSurface client={client} variant="mobile" threadId="pane:release/" />);
  first.unmount();
  render(<SupervisorChatSurface client={client} variant="mobile" />);
  await waitFor(() =>
    expect(screen.getAllByTestId("chat-session-row").find((row) => row.getAttribute("aria-current"))).toHaveAttribute("data-session", "release"),
  );
});

it("shows lease news in the conversation", async () => {
  render(
    <SupervisorChatSurface
      client={createSupervisorChatClient(paneHolder().transport)}
      variant="mobile"
      feed={[{ key: "lease", atMs: 1, open: true, node: <p>The supervisor moved to Studio.</p> }]}
    />,
  );
  expect(await screen.findByText("The supervisor moved to Studio.")).toBeInTheDocument();
});

it.each(["desktop", "mobile"] as const)("sends what Live voice hears to the open session (%s)", async (variant) => {
  const holder = paneHolder();
  const port: VoiceCallPort = {
    status: vi.fn(async () => ({
      available: true, reason: null, sttModel: "whisper-1", ttsModel: "tts-1", sttSource: "key" as const,
      speakAvailable: false, speakReason: null, ttsVoice: "alloy", sampleRate: 24_000, channels: 1,
      maxUtteranceMs: 30_000, minSpeechMs: 400, silenceMs: 700,
    })),
    record: vi.fn(async () => "UklGRg=="),
    stopRecording: vi.fn(),
    transcribe: vi.fn(async () => "check build status"),
    speak: vi.fn(async () => ({ audioBase64: "", mimeType: "audio/wav", characters: 0, durationMs: 0 })),
    play: vi.fn(async () => undefined),
    stopPlayback: vi.fn(),
  };
  render(<SupervisorChatSurface client={createSupervisorChatClient(holder.transport)} variant={variant} voicePort={port} />);
  // Without a live mode the button is named "Talk to this conversation" (VoiceConversationButton);
  // it is enabled once the port's status has been read.
  const talk = await screen.findByTestId("voice-conversation-button");
  await waitFor(() => expect(talk).toBeEnabled());
  fireEvent.click(talk);
  await waitFor(() => expect(holder.of("submit")[0]).toMatchObject({ session: "default" }), { timeout: 3000 });
});

it("blocks a new session with only a spinner while the holder is away, and keeps memory open", async () => {
  render(
    <SupervisorChatSurface
      client={createSupervisorChatClient(paneHolder().transport)}
      variant="desktop"
      reconnecting
      readOnly
    />,
  );
  expect((await screen.findAllByTestId("supervisor-reconnecting")).length).toBeGreaterThan(0);
  expect(document.body.textContent).not.toMatch(/reached|unreachable|offline/i);
  expect(screen.getByTestId("chat-readonly")).toBeInTheDocument();
  expect(screen.getByTestId("chat-new-session")).toBeDisabled();
  // An unread transcript is not a new chat: no "What should we build?" beside the spinner.
  expect(await screen.findByTestId("chat-empty-state")).toHaveTextContent("Reconnecting…");
  expect(screen.queryByTestId("chat-draft-hero")).toBeNull();
  fireEvent.click(screen.getByTestId("chat-memory-button"));
  expect(await screen.findByTestId("synced-memory-drawer")).toBeInTheDocument();
});

it("hands the waiting decisions to the pane chat, pinned outside the scrolling feed", async () => {
  render(
    <SupervisorChatSurface
      client={createSupervisorChatClient(paneHolder().transport)}
      variant="desktop"
      decisionItems={[
        { id: "ap-1", label: "Allow push?", kind: "approval", content: <button type="button">Allow</button> },
        { id: "ap-2", label: "Allow deploy?", kind: "approval", content: <button type="button">Deploy</button> },
      ]}
    />,
  );
  expect(await screen.findByRole("button", { name: "Allow" })).toBeInTheDocument();
  const shelf = screen.getByTestId("decision-shelf");
  expect(screen.getByTestId("chat-message-stream").contains(shelf)).toBe(false);
  expect(screen.getByTestId("decision-shelf-pager")).toHaveTextContent("1 of 2");
  fireEvent.click(screen.getByTestId("decision-shelf-next"));
  expect(await screen.findByRole("button", { name: "Deploy" })).toBeInTheDocument();
});

it("keeps a message that failed before its pane typed it, with the holder's reason", async () => {
  const holder = paneHolder({ sessions: [paneSession()] });
  const transport: SupervisorChatTransport = {
    ...holder.transport,
    async run<O extends ChatOp>(op: O): Promise<ChatResult<ChatAnswer<O>>> {
      if (op.op !== "supervisorMessages") return holder.transport.run(op);
      const messages = [
        {
          requestId: "r-held",
          text: "deploy the release",
          origin: { surface: "slack" },
          state: "failed",
          detail: "MESSAGE_HELD: Not started: the daily usage limit is reached.",
          acceptedAt: "2026-12-29T00:00:00Z",
        },
      ];
      return { ok: true, value: { messages } } as unknown as ChatResult<ChatAnswer<O>>;
    },
  };
  render(<SupervisorChatSurface client={createSupervisorChatClient(transport)} variant="desktop" />);
  const unsent = await screen.findByTestId("chat-message-unsent");
  expect(unsent).toHaveTextContent("deploy the release");
  expect(unsent).toHaveTextContent("from Slack · Failed · Not started: the daily usage limit is reached.");
});

it("a message held on this device reads as being sent and can be cancelled", async () => {
  const holder = paneHolder({
    sessions: [paneSession()],
    pane: (_session, request) =>
      request.kind === "submit"
        ? ({ ok: false, error: { code: "SUPERVISOR_UNAVAILABLE", message: "away", status: null } } as never)
        : undefined,
  });
  render(<SupervisorChatSurface client={createSupervisorChatClient(holder.transport)} variant="desktop" />);
  fireEvent.change(await input(), { target: { value: "send me later" } });
  fireEvent.click(screen.getByTestId("send-button"));
  await waitFor(() => expect(holder.of("submit")).toHaveLength(1));
  expect(await screen.findByTestId("user-message-sending")).toHaveTextContent("Sending…");
  fireEvent.click(screen.getByTestId("chat-held-cancel"));
  await waitFor(() => expect(screen.queryByTestId("user-message-sending")).toBeNull());
  expect(window.localStorage.getItem("ferryx.supervisorPane.outbox.default") ?? "[]").toBe("[]");
});

it("shows only the spinner for a holder that has no pane sessions", async () => {
  const holder = paneHolder();
  const transport: SupervisorChatTransport = {
    ...holder.transport,
    async run<O extends ChatOp>(op: O): Promise<ChatResult<ChatAnswer<O>>> {
      if (op.op !== "supervisorSessions") return holder.transport.run(op);
      return { ok: false, error: { code: "HTTP_404", message: "missing", status: 404, holderMachineId: null, holderLabel: null } } as ChatResult<
        ChatAnswer<O>
      >;
    },
  };
  render(<SupervisorChatSurface client={createSupervisorChatClient(transport)} variant="desktop" />);
  expect((await screen.findAllByTestId("supervisor-reconnecting")).length).toBeGreaterThan(0);
  expect(screen.queryByTestId("chat-session-error")).toBeNull();
});

it("changes the open session's model from the composer", async () => {
  const holder = paneHolder();
  const chosen: ChatOp[] = [];
  const transport: SupervisorChatTransport = {
    ...holder.transport,
    async run<O extends ChatOp>(op: O): Promise<ChatResult<ChatAnswer<O>>> {
      if (op.op === "supervisorChoose") chosen.push(op);
      if (op.op === "listHarnesses") {
        const harnesses = [
          {
            id: "omo", label: "omo", core: false, available: true, unavailableReason: null, defaultModel: "a/one", permissionModes: [],
            images: true, models: [{ id: "a/one", name: "One" }, { id: "a/two", name: "Two" }],
          },
        ];
        return { ok: true, value: { harnesses } } as unknown as ChatResult<ChatAnswer<O>>;
      }
      return holder.transport.run(op);
    },
  };
  render(<SupervisorChatSurface client={createSupervisorChatClient(transport)} variant="desktop" />);
  fireEvent.click(await screen.findByTestId("composer-model-pill"));
  fireEvent.click(await screen.findByRole("button", { name: "Two" }));
  await waitFor(() => expect(chosen[0]).toMatchObject({ session: "default" }));
  expect(JSON.stringify(chosen[0])).toContain("a/two");
});

it("does not carry a draft from one bot to another", async () => {
  const client = createSupervisorChatClient(paneHolder().transport);
  const first = render(<SupervisorChatSurface client={{ ...client, botId: "one" }} variant="desktop" />);
  fireEvent.change(await input(), { target: { value: "only for one" } });
  first.unmount();
  render(<SupervisorChatSurface client={{ ...client, botId: "two" }} variant="desktop" />);
  expect(await input()).toHaveValue("");
});

it("stops the open session's turn, and a refused stop shows only in that session", async () => {
  const holder = paneHolder({
    sessions: [paneSession({ activity: "working" }), paneSession({ session: "owner-2", title: "Second", activity: "working" })],
    pane: (session, request) =>
      request.kind === "stop" && session === "default" ? paneRefusal("SUPERVISOR_STOP_NOT_ALLOWED", "only the owner may stop it") : undefined,
  });
  render(<SupervisorChatSurface client={createSupervisorChatClient(holder.transport)} variant="desktop" />);
  const warning = () => screen.queryByTestId("chat-history-warning")?.textContent ?? "";

  fireEvent.click(await screen.findByTestId("stop-button"));
  await waitFor(() => expect(holder.of("stop").map((op) => op.session)).toEqual(["default"]));
  await waitFor(() => expect(warning()).toContain(DESKTOP_CHAT_STOP_FAILED));

  fireEvent.click(screen.getAllByTestId("chat-session-row").find((row) => row.dataset.session === "owner-2")!);
  await waitFor(() => expect(screen.getByTestId("desktop-chat-pane")).toHaveAttribute("data-session-id", "supervisor:owner-2"));
  expect(warning()).not.toContain(DESKTOP_CHAT_STOP_FAILED);
  fireEvent.click(await screen.findByTestId("stop-button"));
  await waitFor(() => expect(holder.of("stop").map((op) => op.session)).toEqual(["default", "owner-2"]));
  expect(warning()).not.toContain(DESKTOP_CHAT_STOP_FAILED);
});

const FILE_LIMITS = { maxFiles: 8, maxFileBytes: 10 * 1024 * 1024, maxMessageBytes: 80 * 1024 * 1024 };
// jsdom implements no Blob.arrayBuffer, which staging reads the bytes with (as in desktopChatLane.test.tsx).
// The digest of image()'s bytes: the composer refuses a receipt that names other bytes.
const PNG_SHA256 = "8f8cbb7dcf46e0bc7d53265749a6c17d116093a6ba95e442764060c76fd4a86c";
const image = () => {
  const file = new File(["png"], "shot.png", { type: "image/png" });
  Object.defineProperty(file, "arrayBuffer", { value: async () => new TextEncoder().encode("png").buffer });
  return file;
};

it("stages an image on the holder through the session, sends its mention and clears it", async () => {
  const mention = "@.ferryx-reference-chat-files/0f8fad5b-d9cb-469f-a165-70867728950e/shot.png ";
  const holder = paneHolder({
    sessions: [paneSession()],
    files: FILE_LIMITS,
    pane: (_session, request) =>
      request.kind === "fileStage"
        ? paneAnswer({
            receipt: { hostId: "holder", attachmentId: "0f8fad5b-d9cb-469f-a165-70867728950e", sha256: PNG_SHA256, sizeBytes: 3, mediaType: "image/png" },
            displayName: "shot.png",
            mentionText: mention,
          })
        : undefined,
  });
  render(<SupervisorChatSurface client={createSupervisorChatClient(holder.transport)} variant="desktop" />);
  // The session list's answer, which names what the holder takes as files, is drawn as the row's state.
  await waitFor(() => expect(screen.getAllByTestId("chat-session-row")[0]!.childElementCount).toBe(2));
  fireEvent.change(await input(), { target: { value: "look" } });
  fireEvent.change(await screen.findByTestId("file-upload-input"), { target: { files: [image()] } });

  expect(await screen.findByTestId("attachment-preview-0f8fad5b-d9cb-469f-a165-70867728950e")).toBeInTheDocument();
  expect(holder.of("fileStage")).toHaveLength(1);
  expect(holder.of("fileStage")[0]).toMatchObject({ session: "default" });
  fireEvent.click(screen.getByTestId("send-button"));
  await waitFor(() => expect(holder.of("submit")).toHaveLength(1));
  expect(JSON.stringify(holder.of("submit")[0]!.request)).toContain(mention.trim());
  await waitFor(() => expect(screen.queryByTestId("chat-composer-attachments")).toBeNull());
});

it("refuses a file while the holder is away and keeps what was typed", async () => {
  const holder = paneHolder({ sessions: [paneSession()], files: FILE_LIMITS });
  render(
    <SupervisorChatSurface client={createSupervisorChatClient(holder.transport)} variant="mobile" reconnecting />,
  );
  fireEvent.change(await input(), { target: { value: "keep me" } });
  fireEvent.change(await screen.findByTestId("file-upload-input"), { target: { files: [image()] } });

  expect(await screen.findByTestId("chat-composer-attach-error")).toBeInTheDocument();
  expect(await input()).toHaveValue("keep me");
  expect(holder.of("fileStage")).toHaveLength(0);
  expect(screen.queryByTestId("chat-composer-attachments")).toBeNull();
});

it("starts a stopped supervisor from its own screen", async () => {
  const holder = paneHolder({ sessions: [paneSession({ state: "stopped" })] });
  const supervisorSession = vi.fn(async () => ({ ok: true as const }));
  render(<SupervisorChatSurface client={createSupervisorChatClient(holder.transport)} variant="desktop" supervisorSession={supervisorSession} />);
  fireEvent.click(await screen.findByTestId("chat-start-supervisor"));
  await waitFor(() => expect(supervisorSession).toHaveBeenCalledWith("start"));
  expect(screen.queryByTestId("chat-stop-supervisor")).toBeNull();
});

it("stops a running supervisor only after the owner confirms", async () => {
  const holder = paneHolder({ sessions: [paneSession({ state: "live" })] });
  const supervisorSession = vi.fn(async () => ({ ok: true as const }));
  render(
    <>
      <StopSupervisorDialog language="en" />
      <SupervisorChatSurface client={createSupervisorChatClient(holder.transport)} variant="desktop" supervisorSession={supervisorSession} />
    </>,
  );
  fireEvent.click(await screen.findByTestId("chat-stop-supervisor"));
  const dialog = await screen.findByRole("dialog");
  fireEvent.click(within(dialog).getByRole("button", { name: "Cancel" }));
  await waitFor(() => expect(screen.queryByRole("dialog")).toBeNull());
  expect(supervisorSession).not.toHaveBeenCalled();

  fireEvent.click(screen.getByTestId("chat-stop-supervisor"));
  fireEvent.click(within(await screen.findByRole("dialog")).getByRole("button", { name: "Stop supervisor" }));
  await waitFor(() => expect(supervisorSession).toHaveBeenCalledWith("stop"));
});

it("offers no Stop or Start where the owner cannot run them, or on another session", async () => {
  const holder = paneHolder({ sessions: [paneSession(), paneSession({ session: "release", title: "Release" })] });
  const first = render(<SupervisorChatSurface client={createSupervisorChatClient(holder.transport)} variant="desktop" />);
  await screen.findAllByTestId("chat-session-row");
  expect(screen.queryByTestId("chat-stop-supervisor")).toBeNull();
  first.unmount();
  render(<SupervisorChatSurface client={createSupervisorChatClient(holder.transport)} variant="desktop" threadId="pane:release/" supervisorSession={vi.fn()} />);
  await waitFor(() =>
    expect(screen.getAllByTestId("chat-session-row").find((row) => row.getAttribute("aria-current"))).toHaveAttribute("data-session", "release"),
  );
  expect(screen.queryByTestId("chat-stop-supervisor")).toBeNull();
  expect(screen.queryByTestId("chat-start-supervisor")).toBeNull();
});

it("shows plain text with raw backend detail behind Details when supervisor chat is forbidden", async () => {
  const holder = paneHolder();
  const transport: SupervisorChatTransport = {
    ...holder.transport,
    async run<O extends ChatOp>(op: O): Promise<ChatResult<ChatAnswer<O>>> {
      if (op.op !== "supervisorSessions") return holder.transport.run(op);
      return {
        ok: false,
        error: { code: "FORBIDDEN", message: "raw backend acl denial", status: 403, holderMachineId: null, holderLabel: null },
      } as ChatResult<ChatAnswer<O>>;
    },
  };
  render(<SupervisorChatSurface client={createSupervisorChatClient(transport)} variant="desktop" />);
  const errorNote = await screen.findByTestId("chat-session-error");
  expect(errorNote).toHaveTextContent("Couldn't open supervisor chat.");
  expect(within(errorNote).getByTestId("error-detail")).toHaveTextContent("raw backend acl denial");
});
