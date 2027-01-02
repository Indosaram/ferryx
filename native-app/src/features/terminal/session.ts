// One terminal as its screen needs it: what it shows, what was typed, and what it asks the computer for.
import type { InputPorts } from "../../connection/input";
import type { Link } from "../../connection/link";
import type { SocketPorts, SocketState } from "../../connection/sockets";
import { createTerminalSocket, type TerminalSocket, type TerminalTarget } from "../../connection/terminal";
import type { TerminalGeometry } from "../../../modules/ferryx-terminal";
import { parseInputControlMessage, parseSearchMessage, type SearchResult, type SearchView } from "./shared";
import { isGrid, type Json, parseJson, tapped } from "./tap";

/** Text typed while the terminal took none, which waits for the person to send it. */
export const MAX_HELD = 1_024;
const MAX_SCROLL_ROWS = 120;
export const NOTICE_MS = 4_000;
/** Long enough to be read after the connection is back. */
export const DOUBT_MS = 15_000;

/** Why a terminal is not shown live and will not be by itself. */
export type Outcome =
  | { readonly kind: "exited"; readonly code: number | null }
  | { readonly kind: "blocked"; readonly reason: string; readonly holder: string | null; readonly canTakeOver: boolean };

export type TerminalView = {
  readonly status: "connecting" | "live" | "reconnecting" | "ended";
  /** Set while the status is "ended". */
  readonly outcome: Outcome | null;
  /** Output was lost a moment ago. */
  readonly skipped: boolean;
  /** Input is on its way to the computer. */
  readonly sending: boolean;
  readonly held: string;
  /** More was typed than is kept in `held`. */
  readonly dropped: boolean;
  /** Text that may or may not have reached the program. */
  readonly unknown: string;
  /** The connection ended right after Enter, before the computer showed anything more. */
  readonly doubted: boolean;
};

export type SessionHandlers = {
  /** A `grid` or `gridDiff` message, as the host sent it. */
  onGrid(message: string): void;
  onSearch(message: SearchResult | SearchView): void;
  /** Takes `search` and `searchJump` from now on: another socket knows nothing of earlier ones. */
  onReady(): void;
};

export type TerminalSession = ReturnType<typeof createTerminalSession>;

const START: TerminalView = { status: "connecting", outcome: null, skipped: false, sending: false, held: "", dropped: false, unknown: "", doubted: false };

/** Whether the text makes a program act, which a pasted line end does not. */
const submits = (text: string) => /[\r\n]/.test(text) && !text.startsWith("\u001b[200~");

const isGeneration = (value: unknown): value is string | number => typeof value === "string" || typeof value === "number";

/** What a refusal says about who holds the terminal. */
function holderOf(error: unknown): string | null {
  const { detail, details } = (error ?? {}) as { detail?: unknown; details?: Json };
  for (const name of [detail, details?.detail, details?.holder]) if (typeof name === "string" && name.trim()) return name;
  return null;
}

export function createTerminalSession(link: Link, target: TerminalTarget, handlers: SessionHandlers, ports: SocketPorts & InputPorts, options: { followsHost?: boolean } = {}) {
  const listeners = new Set<() => void>();
  let view = START;
  let refusal: unknown = null;
  /** Of a paired computer; an account computer's is known to the socket. */
  let generation: string | number | null = null;
  let reattaches = false;
  let geometry: TerminalGeometry | null = null;
  /** The size this phone asked for last, which a new socket of the computer may still have. */
  let reported: TerminalGeometry | null = null;
  /** The size the open socket was told. */
  let told: TerminalGeometry | null = null;
  let scrolled = 0;
  let onScreen = true;
  let acknowledges = false;
  let sentSeq = 0;
  let cancelSkipped = () => {};
  let cancelDoubted = () => {};
  /** Enter went out without a number, and nothing was shown since. */
  let unanswered = false;
  let socket: TerminalSocket;
  let opened = 0;
  let over = false;

  function set(change: Partial<TerminalView>): void {
    if (over) return;
    view = { ...view, ...change };
    for (const listener of [...listeners]) listener();
  }

  const ready = () => socket?.state().name === "ready";

  function skip(): void {
    cancelSkipped();
    set({ skipped: true });
    cancelSkipped = ports.clock.after(NOTICE_MS, () => set({ skipped: false }));
  }

  /** A computer that does not number its input never says whether the last of it arrived. */
  function doubt(): void {
    if (!unanswered) return;
    unanswered = false;
    cancelDoubted();
    set({ doubted: true });
    cancelDoubted = ports.clock.after(DOUBT_MS, () => set({ doubted: false }));
  }

  /** Tells the computer the size of this screen, once per socket and change. */
  function resize(): void {
    if (!geometry || options.followsHost || !ready()) return;
    if (told && told.cols === geometry.cols && told.rows === geometry.rows) return;
    const { cols, rows } = geometry;
    // A new socket that repeats the known size must not take it from someone at the desktop.
    const again = reattaches && told === null && reported?.cols === cols && reported.rows === rows;
    const sent = socket.control(
      target.kind === "account" ? { type: "resize", cols, rows, ...(again ? { reattach: true } : {}) }
      : generation === null ? { type: "resize", cols, rows }
      : { type: "remoteResize", generation, cols, rows },
    );
    if (sent) told = reported = geometry;
  }

  function acknowledge(): void {
    if (acknowledges && onScreen && ready() && socket.control({ type: "acknowledgeAgentOutcome" })) acknowledges = false;
  }

  function flushScroll(): void {
    if (scrolled !== 0 && socket.control({ type: "scroll", rows: scrolled })) scrolled = 0;
  }

  function heard(message: Json): void {
    if (message.type === "attached") {
      reattaches = message.reattachResize === true;
      return;
    }
    if (message.type === "remoteStatus") {
      if (!isGeneration(message.generation)) return;
      if (message.generation !== generation) told = null;
      generation = message.generation;
      sentSeq = 0;
      set({ sending: false });
      return resize();
    }
    const control = parseInputControlMessage(message);
    // What follows is numbered from the start.
    if (control?.type === "inputReset") sentSeq = 0;
    if (control) set({ sending: control.type === "inputAck" && control.committedSeq < sentSeq });
  }

  const isOurs = (named: unknown, { kind }: TerminalTarget = target) => {
    const { sessionId, daemonEpoch } = (named ?? {}) as Json;
    return sessionId === target.sessionId && (kind === "paired" || daemonEpoch === (target as { daemonEpoch?: string }).daemonEpoch);
  };

  function resetSocketState(): void {
    generation = null;
    reattaches = false;
    told = null;
    sentSeq = 0;
  }

  /** Nothing will change by asking again, so the socket is not opened again. */
  function end(outcome: Outcome): void {
    opened += 1;
    socket.close();
    resetSocketState();
    set({ status: "ended", outcome, sending: false });
  }

  function onMessage(message: Json): void {
    const search = parseSearchMessage(message);
    if (search) return handlers.onSearch(search);
    switch (message.type) {
      case "agent_state":
        if (message.outcome && isOurs(message)) {
          acknowledges = true;
          acknowledge();
        }
        return;
      case "error":
        if (message.code === "STALE_GENERATION") socket.restart();
        return;
      case "exit": {
        if (!isOurs(message.target)) return;
        const code = (message.exit as Json | undefined)?.code;
        return end({ kind: "exited", code: Number.isInteger(code) ? (code as number) : null });
      }
      case "terminalOutcome": {
        if (!isOurs(message.target)) return;
        if (message.state === "affirmative_exit") return end({ kind: "exited", code: Number.isInteger(message.exitCode) ? (message.exitCode as number) : null });
        if (message.state !== "blocked") return;
        // A late attempt of this phone can push out its own socket: asking again tells whether someone else holds it.
        if (message.blockedReason === "SESSION_OWNERSHIP_CHANGED") return socket.restart();
        return end({
          kind: "blocked",
          reason: typeof message.blockedReason === "string" ? message.blockedReason : "",
          holder: typeof message.blockedDetail === "string" ? message.blockedDetail : null,
          canTakeOver: false,
        });
      }
      default:
    }
  }

  function onState(state: SocketState): void {
    if (state.name !== "ready") {
      resetSocketState();
      doubt();
    }
    switch (state.name) {
      case "ready":
        refusal = null;
        set({ status: "live", outcome: null });
        resize();
        // Whoever opens a terminal has seen what its agent ended with.
        acknowledges = true;
        acknowledge();
        flushScroll();
        return handlers.onReady();
      case "stopped":
        return set({ status: "ended", sending: false, outcome: state.code === "EXITED" ? { kind: "exited", code: null } : { kind: "blocked", reason: state.code, holder: holderOf(refusal), canTakeOver: target.kind === "account" && (refusal as { takeoverSupported?: unknown } | null)?.takeoverSupported === true } });
      default:
        // The last screen stays visible meanwhile.
        return set({ status: view.status === "connecting" ? "connecting" : "reconnecting", outcome: null, sending: false });
    }
  }

  function open(): TerminalSocket {
    const id = ++opened;
    const active = () => !over && id === opened;
    return createTerminalSocket(
      tapped(link, {
        heard(message) {
          if (active()) heard(message);
        },
        sent(message) {
          if (!active() || message.type !== "remoteWrite" || typeof message.inputSeq !== "number") return;
          unanswered = false;
          sentSeq = Math.max(sentSeq, message.inputSeq);
          set({ sending: true });
        },
        refused(error) {
          if (active()) refusal = error;
        },
      }),
      target,
      {
        onFrame(data) {
          if (!active() || typeof data !== "string") return;
          if (isGrid(data)) {
            unanswered = false;
            return handlers.onGrid(data);
          }
          const message = parseJson(data);
          if (message) onMessage(message);
        },
        onGap() {
          if (active()) skip();
        },
        onState(state) {
          if (active()) onState(state);
        },
        onHeld(text) {
          if (!active()) return;
          const held = view.held + text;
          set({ held: held.slice(0, MAX_HELD), dropped: view.dropped || held.length > MAX_HELD });
        },
        onUnknown(text) {
          if (active()) set({ unknown: view.unknown + text });
        },
      },
      ports,
    );
  }

  socket = open();

  return {
    view: () => view,
    subscribe(listener: () => void) {
      listeners.add(listener);
      return () => void listeners.delete(listener);
    },
    send(text: string) {
      // First, because the socket may end while it sends.
      if (ready() && submits(text)) unanswered = true;
      socket.send(text);
    },
    /** What Ctrl+C does. A computer that numbers its input takes it in order with the other keys. */
    interrupt() {
      if (generation !== null) socket.send("\u0003");
      else socket.control({ type: "signal", signal: "interrupt" });
    },
    /**
     * The cells that fit on the screen. A keyboard, or a bar above it, only borrows rows: the program
     * keeps its size meanwhile, so it does not draw everything anew each time.
     */
    fit(next: TerminalGeometry, borrowed: boolean) {
      if (borrowed && reported && next.cols === reported.cols && next.rows < reported.rows) return;
      geometry = next;
      resize();
    },
    /** What the program was given, or will be. */
    size: () => geometry,
    /** Negative for earlier output. Waits for a socket, but does not pile up. */
    scroll(rows: number) {
      scrolled = Math.max(-MAX_SCROLL_ROWS, Math.min(MAX_SCROLL_ROWS, scrolled + rows));
      flushScroll();
    },
    search: (id: number, query: string) => socket.control({ type: "search", id, query, caseSensitive: false }),
    /** Shows a row that a search found; null returns to the newest output. */
    jump: (match: { row: number; text: string } | null) => socket.control({ type: "searchJump", row: match?.row ?? null, text: match?.text ?? "" }),
    setVisible(visible: boolean) {
      onScreen = visible;
      acknowledge();
    },
    sendHeld() {
      const { held } = view;
      if (!held || !ready()) return;
      set({ held: "", dropped: false });
      socket.send(held);
    },
    forgetHeld: () => set({ held: "", dropped: false }),
    forgetUnknown: () => set({ unknown: "" }),
    retry() {
      if (view.status === "ended" && socket.state().name !== "stopped") {
        // It was closed for good when the terminal ended.
        set({ status: "connecting", outcome: null });
        socket = open();
      } else {
        socket.restart();
      }
    },
    takeOver: () => socket.takeOver(),
    close() {
      over = true;
      cancelSkipped();
      cancelDoubted();
      listeners.clear();
      socket.close();
    },
  };
}
