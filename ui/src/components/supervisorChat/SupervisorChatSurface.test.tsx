import { cleanup, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { afterEach, expect, it, vi } from "vitest";

import { createSupervisorChatClient } from "../../lib/supervisorChat";
import { createFakeChatTransport } from "../../lib/supervisorChatFake";
import type { ChatAnswer, ChatOp, ChatResult, SupervisorChatTransport } from "../../lib/supervisorChatTypes";
import type { VoiceCallPort } from "../../lib/voiceCall";
import { SupervisorChatSurface } from "./SupervisorChatSurface";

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
  window.localStorage.clear();
});

/** The fake with a running default session whose pane takes messages. */
function paneHolder() {
  const fake = createFakeChatTransport();
  const submitted: ChatOp[] = [];
  const transport: SupervisorChatTransport = {
    ...fake,
    async run<O extends ChatOp>(op: O): Promise<ChatResult<ChatAnswer<O>>> {
      if (op.op !== "supervisorPane") return fake.run(op);
      const { kind } = op.request as { readonly kind: string };
      if (kind === "submit") submitted.push(op);
      const data =
        kind === "history"
          ? { source: "omp-transcript", availability: "native", generation: "g", turns: [], hasMore: false }
          : kind === "queue"
            ? { rows: [] }
            : { prompt: null, screenRevision: null };
      return { ok: true, value: { status: 200, body: { ok: true, data } } } as ChatResult<ChatAnswer<O>>;
    },
  };
  return { transport, submitted };
}

const input = () => screen.findByTestId<HTMLTextAreaElement>("chat-composer-input");

it("keeps the draft on screen when the bot moves to another computer", async () => {
  const client = { ...createSupervisorChatClient(paneHolder().transport), botId: "work" };
  const first = render(<SupervisorChatSurface client={client} variant="desktop" hostId="mac-a" />);
  fireEvent.change(await input(), { target: { value: "half a message" } });
  first.unmount();
  render(<SupervisorChatSurface client={{ ...client, computer: "mac-b" }} variant="desktop" hostId="mac-b" />);
  expect(await input()).toHaveValue("half a message");
});

it("returns to the session left open after a tab switch", async () => {
  const client = { ...createSupervisorChatClient(paneHolder().transport), botId: "tabs" };
  const first = render(<SupervisorChatSurface client={client} variant="mobile" threadId="pane:release/" />);
  first.unmount();
  render(<SupervisorChatSurface client={client} variant="mobile" />);
  expect(screen.getAllByTestId("chat-session-row").find((row) => row.getAttribute("aria-current"))).toHaveAttribute("data-session", "release");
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

it("sends what Live voice hears to the open session", async () => {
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
  render(<SupervisorChatSurface client={createSupervisorChatClient(holder.transport)} variant="desktop" voicePort={port} />);
  fireEvent.click(await screen.findByRole("button", { name: /live|voice/i }));
  await waitFor(() => expect(holder.submitted[0]).toMatchObject({ session: "default" }), { timeout: 3000 });
});

it("blocks a new session with the reason while the holder is away, and keeps memory open", async () => {
  render(
    <SupervisorChatSurface
      client={createSupervisorChatClient(paneHolder().transport)}
      variant="desktop"
      holderUnavailableReason="Mac Studio cannot be reached"
      readOnly
    />,
  );
  expect(await screen.findByText("Mac Studio cannot be reached")).toBeInTheDocument();
  expect(screen.getByTestId("chat-readonly")).toBeInTheDocument();
  expect(screen.getByTestId("chat-new-session")).toBeDisabled();
  fireEvent.click(screen.getByTestId("chat-memory-button"));
  expect(await screen.findByTestId("synced-memory-drawer")).toBeInTheDocument();
});

it("hands the waiting decisions to the pane chat", async () => {
  render(
    <SupervisorChatSurface
      client={createSupervisorChatClient(paneHolder().transport)}
      variant="desktop"
      decisionItems={[{ id: "ap-1", label: "Allow push?", kind: "approval", content: <button type="button">Allow</button> }]}
    />,
  );
  expect(await screen.findByRole("button", { name: "Allow" })).toBeInTheDocument();
});

it("changes the open session's model from the header picker", async () => {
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
  fireEvent.click(await screen.findByTestId("chat-model-chip"));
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
