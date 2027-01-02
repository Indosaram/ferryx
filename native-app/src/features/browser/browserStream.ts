// The live picture of one browser tab: a socket to the computer, a subscription, and one frame at a
// time. The computer sends the next frame once the last one is on the screen.
import type { LiveConnection } from "../../connection/types";
import { BrowserClient, type Frame, type Hello, type PageState } from "./reference";

const READY_MS = 10_000;
const SHOWN_MS = 10_000;
const HEARTBEAT_MS = 5_000;

export type StreamState = Readonly<{
  /** `closed` ends the stream; a new one must be opened. */
  status: "opening" | "streaming" | "paused" | "closed";
  client: BrowserClient | null;
  hello: Hello | null;
  subscriptionId: string | null;
  page: PageState | null;
  frame: Frame | null;
}>;

export const OPENING: StreamState = { status: "opening", client: null, hello: null, subscriptionId: null, page: null, frame: null };

export type Stream = Readonly<{
  /** The frame is on the screen, or cannot be drawn at all. Either way the next one may come. */
  shown: (frame: Frame) => void;
  /** Stops the frames while the app is not in front. */
  setVisible: (visible: boolean) => void;
  stop: () => void;
}>;

export function openStream(live: Pick<LiveConnection, "openSocket">, browserId: string, onState: (state: StreamState) => void): Stream {
  let state = OPENING;
  let ended = false;
  let visible = true;
  let streamId: number | null = null;
  let seq = -1;
  let shownTimer: ReturnType<typeof setTimeout> | undefined;
  let beat: ReturnType<typeof setInterval> | undefined;
  const set = (change: Partial<StreamState>) => {
    state = { ...state, ...change };
    onState(state);
  };
  const end = (reason: unknown, tell: boolean) => {
    if (ended) return;
    ended = true;
    clearTimeout(readyTimer);
    clearTimeout(shownTimer);
    clearInterval(beat);
    const { client } = state;
    if (tell) {
      console.warn("the browser view ended", reason);
      set({ status: "closed", client: null, subscriptionId: null });
    }
    client?.close().catch((error: unknown) => console.warn("the browser socket did not close", error));
  };
  const fail = (reason: unknown) => end(reason, true);
  const readyTimer = setTimeout(() => fail("no picture stream in time"), READY_MS);

  const onFrame = (frame: Frame) => {
    if (!visible || frame.metadata.streamId !== streamId || frame.seq <= seq) return;
    seq = frame.seq;
    clearTimeout(shownTimer);
    shownTimer = setTimeout(() => fail("the picture was never drawn"), SHOWN_MS);
    set({ frame, status: "streaming" });
  };
  const start = async () => {
    const socket = await live.openSocket(`/api/v1/browser/${encodeURIComponent(browserId)}`);
    if (ended) return socket.close();
    const client = new BrowserClient(socket);
    set({ client });
    client.onClose(() => fail("the socket closed"));
    client.onState((page) => set({ page, ...(streamId === null ? {} : { status: page.paused ? "paused" : "streaming" }) }));
    client.onFrame(onFrame);
    client.onError((error) => console.warn("the browser sent something unreadable", error));
    const hello = await client.waitForHello();
    if (ended) return;
    set({ hello });
    const subscription = await client.subscribe({ format: "jpeg", quality: 70 });
    if (ended) return;
    clearTimeout(readyTimer);
    streamId = subscription.streamId;
    if (visible) startBeat();
    else client.pause(browserId, streamId);
    set({ status: state.page?.paused ? "paused" : "streaming", subscriptionId: subscription.subscriptionId });
  };
  const startBeat = () => {
    clearInterval(beat);
    beat = setInterval(() => state.client?.heartbeat().catch(fail), HEARTBEAT_MS);
  };
  start().catch(fail);

  return {
    shown(frame) {
      if (ended || !visible || streamId === null || frame.seq !== seq) return;
      clearTimeout(shownTimer);
      state.client?.ackFrame(streamId, frame.seq);
    },
    setVisible(next) {
      if (next === visible) return;
      visible = next;
      // A hidden app draws nothing, so nobody waits for the frame that was on its way.
      clearTimeout(shownTimer);
      clearInterval(beat);
      beat = undefined;
      if (ended || streamId === null) return;
      if (next) {
        state.client?.resume(browserId, streamId);
        startBeat();
      } else state.client?.pause(browserId, streamId);
    },
    stop: () => end("left", false),
  };
}
