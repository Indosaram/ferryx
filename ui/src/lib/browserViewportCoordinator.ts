import { browserSessionOpening } from "../state/browserSessionHydration";
import { extractBrowserErrorCode, setBrowserBounds, setBrowserVisible } from "./browserTauri";
import type { LogicalRect } from "./types";

/**
 * Which native-surface operation failed, so a pane can keep reporting the same structured
 * `{ operation, code }` pair it reported before the coordinator existed.
 */
export type BrowserViewportOperation = "bounds" | "visibility";
export type BrowserViewportErrorHandler = (error: unknown, operation: BrowserViewportOperation) => void;
/** Told when a claim gains (`true`) or loses (`false`) the surface after the claim call itself. */
export type BrowserViewportOwnerListener = (owned: boolean) => void;

/**
 * The two host calls whose order and ownership decide whether an opaque child webview paints
 * over unrelated panes. Injectable so tests can hold each acknowledgement open.
 */
export interface BrowserViewportIpc {
  setBounds(browserId: string, bounds: LogicalRect): Promise<unknown>;
  setVisible(browserId: string, visible: boolean): Promise<unknown>;
  /**
   * The create of `browserId`'s session still in flight, if any (a launch restore or a first
   * show): until it lands the host answers BROWSER_NOT_FOUND for a session the pane already drives.
   */
  sessionOpening?(browserId: string): Promise<unknown> | undefined;
}

export interface BrowserViewportOwner {
  surfaceId: string;
  priority: number;
}

export interface BrowserViewportClaimOptions {
  visible?: boolean;
}

export interface BrowserViewportHandle {
  readonly browserId: string;
  readonly surfaceId: string;
  readonly priority: number;
  /** The handles on screen own this browser's native surface at the same time. */
  isOwner(): boolean;
  /** Updates visibility/priority for an active claim without releasing and re-claiming. */
  setClaimState(next: { visible?: boolean; priority?: number }): void;
  /**
   * Applies `bounds`, then reveals the surface only when the host acknowledged that frame and
   * this handle still owns `browserId` at the newest sequence. Resolves `true` when the reveal
   * was issued and acknowledged by this call.
   */
  syncBoundsAndShow(bounds: LogicalRect, onError?: BrowserViewportErrorHandler): Promise<boolean>;
  /** Hides the surface. Ignored when this handle no longer owns it. */
  hide(onError?: BrowserViewportErrorHandler): Promise<void>;
  /**
   * The host replaced the surface under the same browser id (an engine switch reopened the tab
   * as a new, hidden webview): forgets what the old one acknowledged, so the next
   * `syncBoundsAndShow` pushes its frame and reveals it instead of skipping both as unchanged.
   */
  surfaceReplaced(): void;
  /**
   * Gives up the claim. A superseded claim's release says nothing: a handoff (new claim -> push
   * bounds -> show -> old release) emits no hide. The owner's release hides the surface and, when
   * another pane still holds a claim on the browser, makes that pane the owner and tells it, so it
   * places and shows the surface again.
   */
  release(): void;
}

export interface BrowserViewportCoordinator {
  claim(
    browserId: string,
    surfaceId: string,
    priority?: number,
    onOwnerChange?: BrowserViewportOwnerListener,
    options?: BrowserViewportClaimOptions,
  ): BrowserViewportHandle;
  getOwner(browserId: string): BrowserViewportOwner | null;
  hasActiveClaims(): boolean;
  subscribeClaims(listener: () => void): () => void;
  reset(): void;
}

type OwnerState = BrowserViewportOwner & {
  token: symbol;
  order: number;
  visible: boolean;
  onOwnerChange?: BrowserViewportOwnerListener;
};

type BrowserState = {
  /** Monotonic per browser, shared by every claim and handoff of that browser. */
  seq: number;
  owner: OwnerState | null;
  /** Every claim not yet released, the owner included: the candidates when the owner leaves. */
  claims: OwnerState[];
  /**
   * What the host last acknowledged for this surface, so a repeated reveal skips the calls that
   * would change nothing. `null` means unknown: every claim, release, hide and failure resets it,
   * because the host may have changed the surface on its own since (an engine crash hides it).
   */
  ackBounds: LogicalRect | null;
  ackVisible: boolean;
};

// The bindings are read at call time (not captured), so a test that spies on
// `browserTauri` still intercepts the coordinator's IPC exactly as it did when the pane
// called these functions itself.
const defaultIpc: BrowserViewportIpc = {
  setBounds: (browserId, bounds) => setBrowserBounds(browserId, bounds),
  setVisible: (browserId, visible) => setBrowserVisible(browserId, visible),
  sessionOpening: (browserId) => browserSessionOpening(browserId),
};

function copyBounds(bounds: LogicalRect): LogicalRect {
  return { x: bounds.x, y: bounds.y, width: bounds.width, height: bounds.height };
}

function sameBounds(a: LogicalRect | null, b: LogicalRect): boolean {
  return a !== null && a.x === b.x && a.y === b.y && a.width === b.width && a.height === b.height;
}

function forgetAck(state: BrowserState): void {
  state.ackBounds = null;
  state.ackVisible = false;
}

function outranks(candidate: OwnerState, current: OwnerState): boolean {
  if (candidate.visible !== current.visible) return candidate.visible;
  if (candidate.priority !== current.priority) return candidate.priority > current.priority;
  return candidate.order > current.order;
}

function pickBestClaim(claims: OwnerState[]): OwnerState | null {
  return claims.reduce<OwnerState | null>((best, claim) => (!best || outranks(claim, best) ? claim : best), null);
}

/**
 * Single owner per native browser surface.
 *
 * Several panes can render the same `browserId` over a session (a worktree split, then browser
 * fullscreen, then the transient mini pane). The native webview is one OS surface, so exactly one
 * of them may move and reveal it: the visible claim with the highest priority, the latest one on a
 * tie. Once it leaves, the best remaining claim takes over (see `release`). Every geometry request also carries a
 * per-browser monotonic sequence, so an acknowledgement that arrives after a newer request (or
 * from a surface that already lost ownership) is dropped instead of revealing the webview at a
 * stale frame.
 */
export function createBrowserViewportCoordinator(ipc: BrowserViewportIpc = defaultIpc): BrowserViewportCoordinator {
  const states = new Map<string, BrowserState>();

  const stateFor = (browserId: string): BrowserState => {
    let state = states.get(browserId);
    if (!state) {
      state = { seq: 0, owner: null, claims: [], ackBounds: null, ackVisible: false };
      states.set(browserId, state);
    }
    return state;
  };

  /**
   * Makes one host call for `browserId`. A BROWSER_NOT_FOUND while the session's create is still
   * in flight is not a failure of the surface: the call is made again once that create landed,
   * provided `current()` still holds (no newer request or owner took over meanwhile). Resolves
   * `false` when it gave up for that reason; a create that failed leaves the call's own error.
   */
  const callOnSession = async (browserId: string, call: () => Promise<unknown>, current: () => boolean): Promise<boolean> => {
    try {
      await call();
      return true;
    } catch (error) {
      const opening = extractBrowserErrorCode(error) === "BROWSER_NOT_FOUND" ? ipc.sessionOpening?.(browserId) : undefined;
      if (!opening) throw error;
      try {
        await opening;
      } catch {
        throw error;
      }
      if (!current()) return false;
      await call();
      return true;
    }
  };

  let nextOrder = 0;
  const claimListeners = new Set<() => void>();
  const notifyClaimListeners = () => {
    for (const listener of claimListeners) listener();
  };

  return {
    claim(browserId, surfaceId, priority = 0, onOwnerChange, options) {
      const state = stateFor(browserId);
      const token = Symbol(`${browserId}:${surfaceId}`);
      const visible = options?.visible ?? true;
      const entry: OwnerState = { surfaceId, priority, token, order: nextOrder++, visible, onOwnerChange };
      state.claims.push(entry);
      if (!state.owner || outranks(entry, state.owner)) {
        const previous = state.owner;
        state.owner = entry;
        // A new owner supersedes every in-flight request of the previous one: its bounds and its
        // pending reveal must not land on the surface this claim now drives.
        state.seq += 1;
        forgetAck(state);
        previous?.onOwnerChange?.(false);
      }
      notifyClaimListeners();
      let released = false;
      const ownsNow = () => !released && state.owner?.token === token;

      return {
        browserId,
        surfaceId,
        get priority() {
          return entry.priority;
        },
        isOwner: ownsNow,
        setClaimState(next) {
          if (released) return;
          const nextVisible = next.visible ?? entry.visible;
          const nextPriority = next.priority ?? entry.priority;
          if (nextVisible === entry.visible && nextPriority === entry.priority) return;
          const becameVisible = !entry.visible && nextVisible;
          entry.visible = nextVisible;
          entry.priority = nextPriority;
          if (becameVisible) {
            entry.order = nextOrder++;
          }
          const best = pickBestClaim(state.claims);
          if (best && best.token !== state.owner?.token) {
            const previous = state.owner;
            state.owner = best;
            state.seq += 1;
            forgetAck(state);
            previous?.onOwnerChange?.(false);
            best.onOwnerChange?.(true);
          }
        },
        async syncBoundsAndShow(bounds, onError) {
          // Ownership is checked before the sequence moves: a stale handle must not invalidate
          // the live owner's in-flight reveal.
          if (!ownsNow()) return false;
          const seq = ++state.seq;
          const current = () => ownsNow() && state.seq === seq;
          const frame = copyBounds(bounds);
          if (!sameBounds(state.ackBounds, frame)) {
            try {
              if (!(await callOnSession(browserId, () => ipc.setBounds(browserId, frame), current))) return false;
            } catch (error) {
              if (ownsNow() && state.seq === seq) {
                forgetAck(state);
                onError?.(error, "bounds");
              }
              return false;
            }
            // Only the reveal that belongs to the newest acknowledged frame is allowed to run.
            if (!ownsNow() || state.seq !== seq) return false;
            state.ackBounds = frame;
          }
          if (state.ackVisible) return true;
          try {
            if (!(await callOnSession(browserId, () => ipc.setVisible(browserId, true), current))) return false;
          } catch (error) {
            if (ownsNow() && state.seq === seq) {
              forgetAck(state);
              onError?.(error, "visibility");
            }
            return false;
          }
          if (!ownsNow() || state.seq !== seq) return false;
          state.ackVisible = true;
          return true;
        },
        async hide(onError) {
          if (!ownsNow()) return;
          const seq = ++state.seq;
          forgetAck(state);
          try {
            // A launch restore can still be creating the session (and may create it shown), so a
            // hide that finds no session yet is applied again once the session exists.
            await callOnSession(browserId, () => ipc.setVisible(browserId, false), () => ownsNow() && state.seq === seq);
          } catch (error) {
            if (ownsNow()) onError?.(error, "visibility");
          }
        },
        surfaceReplaced() {
          if (!ownsNow()) return;
          // In-flight requests addressed the old surface; none of them may mark the new one shown.
          ++state.seq;
          forgetAck(state);
        },
        release() {
          if (released) return;
          released = true;
          state.claims = state.claims.filter((claim) => claim.token !== token);
          // A successor already owns the surface: saying anything here would hide its webview,
          // which is the split <-> fullscreen <-> mini flicker this coordinator exists to remove.
          if (state.owner?.token !== token) {
            notifyClaimListeners();
            return;
          }
          // Another pane still renders this browser (the Worktrees layout behind Browser mode):
          // it becomes the owner, or the surface would stay hidden and its pane blank and deaf to
          // chords until it remounted. Visibility, highest priority, then latest claim wins.
          const successor = pickBestClaim(state.claims);
          state.owner = successor;
          state.seq += 1;
          forgetAck(state);
          // Hidden first, so the surface never shows at the leaving pane's frame over whatever
          // replaced it; the successor places it and shows it again once told.
          // Nothing is left listening for a failure here (the pane is unmounting), so a rejected
          // hide is dropped instead of surfacing as an unhandled rejection in React's cleanup.
          void ipc.setVisible(browserId, false).catch(() => undefined);
          successor?.onOwnerChange?.(true);
          notifyClaimListeners();
        },
      };
    },
    getOwner(browserId) {
      const owner = states.get(browserId)?.owner;
      return owner ? { surfaceId: owner.surfaceId, priority: owner.priority } : null;
    },
    hasActiveClaims() {
      for (const state of states.values()) {
        if (state.claims.length > 0) return true;
      }
      return false;
    },
    subscribeClaims(listener) {
      claimListeners.add(listener);
      return () => {
        claimListeners.delete(listener);
      };
    },
    reset() {
      // Detach every live handle first: a cleared map alone would leave an old owner believing
      // it still drives a surface that no longer exists in this coordinator.
      for (const state of states.values()) {
        state.owner = null;
        state.claims = [];
        state.seq += 1;
      }
      states.clear();
      notifyClaimListeners();
    },
  };
}

/** The process-wide owner of every native browser surface. Panes claim from it; tests build
 * their own instance with `createBrowserViewportCoordinator`. */
export const browserViewportCoordinator = createBrowserViewportCoordinator();
