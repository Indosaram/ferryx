// The socket of one terminal: where it continues after a break, when it is taken over, and when
// it stops. What a frame draws is for the screen that owns the grid.
import { createInput, type InputHandlers, type InputPorts } from "./input";
import type { Link } from "./link";
import { createResumingSocket, type SocketEnd, type SocketPorts, type SocketState } from "./sockets";
import type { SocketLike } from "./types";

export type TerminalTarget =
  | { kind: "account"; sessionId: string; daemonEpoch: string }
  | { kind: "paired"; sessionId: string; size?: { cols: number; rows: number } };

export type TerminalStop = "UNAUTHORIZED" | "CONTROL_CONFLICT" | "STALE_EPOCH" | "SESSION_EXPIRED" | "SESSION_OWNERSHIP_CHANGED" | "EXITED";

export interface TerminalHandlers extends InputHandlers {
  /** A frame for the grid, as it came. A new socket starts with a full one. */
  onFrame(data: Uint8Array | string): void;
  /** The computer could not replay everything since the last frame. */
  onGap(): void;
  onState(state: SocketState): void;
}

const LASTING = new Set<string>(["CONTROL_CONFLICT", "STALE_EPOCH", "SESSION_EXPIRED", "SESSION_OWNERSHIP_CHANGED"] satisfies TerminalStop[]);
const ADMITTED_AGAIN = new Set(["STALE_GENERATION", "MACHINE_SERVICE_UNAVAILABLE"]);
const QUICK_ATTEMPTS = 6;

type Json = Record<string, unknown>;

function parse(data: Uint8Array | string): Json | null {
  if (typeof data !== "string" || !data.startsWith("{")) return null;
  try {
    return JSON.parse(data) as Json;
  } catch {
    return null;
  }
}

export interface TerminalSocket {
  state(): SocketState;
  send(text: string): void;
  /** A control message such as a resize; false when the terminal is not ready for one. */
  control(message: Json): boolean;
  /** Takes the terminal from the device that holds it. Only the person asks for this. */
  takeOver(): void;
  restart(): void;
  close(): void;
}

export function createTerminalSocket(link: Link, target: TerminalTarget, handlers: TerminalHandlers, ports: SocketPorts & InputPorts): TerminalSocket {
  const input = createInput(ports, handlers);
  const base = `/api/v1/terminal/${encodeURIComponent(target.sessionId)}`;
  let resumeAfter: string | null = null;
  let takeover = false;
  let shown = false;
  let generation: string | number | null = null;

  function path(): string {
    if (target.kind === "paired") {
      const { size } = target;
      return `${base}?render=grid${size ? `&cols=${size.cols}&rows=${size.rows}` : ""}&inputAck=1`;
    }
    const asked = takeover;
    takeover = false;
    return `${base}?daemonEpoch=${encodeURIComponent(target.daemonEpoch)}&render=grid${asked ? "&takeover=1" : ""}${resumeAfter ? `&afterSequence=${resumeAfter}` : ""}`;
  }

  /** Whether an `attached` message is about this very terminal. */
  function isOurs({ target: named, generation: of }: Json): boolean {
    if (target.kind !== "account" || (typeof of !== "number" && typeof of !== "string")) return false;
    const { sessionId, daemonEpoch } = (named ?? {}) as Json;
    return sessionId === target.sessionId && daemonEpoch === target.daemonEpoch;
  }

  const sendNow = (data: Uint8Array | string) => {
    if (open?.readyState !== 1) throw new Error("the terminal's socket is not open");
    open.send(data);
  };

  function onMessage(data: Uint8Array | string, ready: () => void): void {
    const message = parse(data);
    if (message?.type === "replayGap" || message?.kind === "replayGap") return handlers.onGap();
    if (message?.type === "attached") {
      if (!isOurs(message)) return;
      generation = message.generation as string | number;
      if (typeof message.endSequence === "string" && /^[1-9]\d*$/.test(message.endSequence)) resumeAfter = message.endSequence;
      if (message.replayGap || message.replay_gap) handlers.onGap();
      become(ready);
      return;
    }
    if (message && input.receive(message, sendNow)) return;
    if (target.kind === "paired" && message?.type === "grid") become(ready);
    handlers.onFrame(data);
  }

  function become(ready: () => void): void {
    shown = true;
    input.bind(sendNow);
    ready();
  }

  function stopsWith({ code, status }: SocketEnd): TerminalStop | null {
    if (status === 401 || status === 403) return "UNAUTHORIZED";
    // An open socket is also pushed out by a late attempt of this phone. Asking again tells: another device that holds
    // the terminal, or a terminal that really moved, is then named by a refusal.
    if (code === "SESSION_OWNERSHIP_CHANGED" && status === undefined) return null;
    if (code && LASTING.has(code)) return code === "SESSION_EXPIRED" && shown ? "EXITED" : (code as TerminalStop);
    return status === 409 && !(code && ADMITTED_AGAIN.has(code)) ? "CONTROL_CONFLICT" : null;
  }

  let open: SocketLike | null = null;
  const socket = createResumingSocket(
    link,
    {
      path,
      readyOnOpen: false,
      onOpen: (opened) => void (open = opened),
      onMessage,
      onEnd() {
        open = null;
        generation = null;
        input.unbind();
      },
      onState(state) {
        // No later socket will settle what the computer never confirmed.
        if (state.name === "stopped") input.giveUp();
        handlers.onState(state);
      },
      stopsWith,
      // Quick at first, then steady for as long as it takes.
      delayMs: (attempt) => (attempt >= QUICK_ATTEMPTS ? 10_000 : Math.min(30_000, 1_000 * 2 ** attempt) * (1 - 0.5 * ports.random())),
    },
    ports,
  );

  return {
    state: socket.state,
    send: (text) => input.send(text, socket.socket() !== null),
    control(message) {
      const ready = socket.socket();
      if (!ready) return false;
      ready.send(JSON.stringify(generation === null ? message : { ...message, generation }));
      return true;
    },
    takeOver() {
      takeover = true;
      socket.restart();
    },
    restart: () => socket.restart(),
    close: () => socket.close(),
  };
}
