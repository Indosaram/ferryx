import type { Clock } from "./ports";

export const SWIPE_ACTIVATE_PX = 10;
export const SWIPE_COMMIT_THRESHOLD_PX = 80;
export const SWIPE_MAX_OFFSET_PX = 160;
export const SWIPE_SNAP_BACK_MS = 200;
export const POST_SWIPE_CLICK_SUPPRESS_MS = 250;

export type SwipeLeftAction = "archive" | "delete";
export type SwipeRightAction = "read" | "unread";
export type SwipeDirection = "left" | "right";
export type SwipePhase = "idle" | "tracking" | "swiping" | "cancelled";

export interface SwipeConfig {
  readonly disabled?: boolean;
  readonly hasLeftAction: boolean;
  readonly hasRightAction: boolean;
  readonly leftAction?: SwipeLeftAction;
  readonly rightAction?: SwipeRightAction;
}

export interface SwipeFeedback {
  readonly side: SwipeDirection | "none";
  readonly progress: number;
  readonly pastThreshold: boolean;
  readonly iconOpacity: number;
  readonly iconScale: number;
  readonly action: SwipeLeftAction | SwipeRightAction | null;
}

export function computeSwipeFeedback(
  offset: number,
  config: Pick<SwipeConfig, "leftAction" | "rightAction">,
): SwipeFeedback {
  if (offset === 0) {
    return {
      side: "none",
      progress: 0,
      pastThreshold: false,
      iconOpacity: 0.45,
      iconScale: 0.9,
      action: null,
    };
  }
  const abs = Math.abs(offset);
  const progress = Math.min(1, abs / SWIPE_COMMIT_THRESHOLD_PX);
  // CHECK: Contract uses strict `>` (`|offset| > 80` and `offset < -80` / `offset > 80`)
  // rather than `>= 80`. Kept strict to match the contract.
  const pastThreshold = abs > SWIPE_COMMIT_THRESHOLD_PX;
  const side: SwipeDirection = offset < 0 ? "left" : "right";
  return {
    side,
    progress,
    pastThreshold,
    iconOpacity: 0.45 + progress * 0.55,
    iconScale: 0.9 + progress * 0.15,
    action:
      side === "left"
        ? (config.leftAction ?? "archive")
        : (config.rightAction ?? "read"),
  };
}

export interface SwipeState {
  readonly phase: SwipePhase;
  readonly pointerId: number | null;
  readonly startX: number;
  readonly startY: number;
  readonly offset: number;
  readonly suppressClick: boolean;
  readonly feedback: SwipeFeedback;
}

export interface PointerDownInput {
  readonly pointerId: number;
  readonly pointerType: string;
  readonly x: number;
  readonly y: number;
}

export interface PointerMoveInput {
  readonly pointerId: number;
  readonly x: number;
  readonly y: number;
}

export interface PointerEndInput {
  readonly pointerId: number;
}

export interface SwipeController {
  getState(): SwipeState;
  subscribe(listener: () => void): () => void;
  updateConfig(config: SwipeConfig): void;
  onPointerDown(input: PointerDownInput): void;
  onPointerMove(input: PointerMoveInput): void;
  /** Returns the committed swipe direction, or `null` if threshold was not exceeded. */
  onPointerUp(input: PointerEndInput): SwipeDirection | null;
  /** Cancels the gesture without ever triggering a swipe action. */
  onPointerCancel(input: PointerEndInput): void;
  shouldSuppressClick(): boolean;
  dispose(): void;
}

function isSwipeEnabled(config: SwipeConfig): boolean {
  return !config.disabled && (config.hasLeftAction || config.hasRightAction);
}

function clampOffset(dx: number, config: SwipeConfig): number {
  const clamped = Math.max(-SWIPE_MAX_OFFSET_PX, Math.min(SWIPE_MAX_OFFSET_PX, dx));
  // Fixes contract defect: reversing into a disabled direction clamps to 0 instead of
  // leaving the previous offset stuck.
  if (!config.hasRightAction && clamped > 0) return 0;
  if (!config.hasLeftAction && clamped < 0) return 0;
  return clamped;
}

export function createSwipeController(
  initialConfig: SwipeConfig,
  clock: Clock,
): SwipeController {
  let config = initialConfig;
  let cancelSuppressTimer: () => void = () => {};
  let disposed = false;
  const listeners = new Set<() => void>();

  let state: SwipeState = {
    phase: "idle",
    pointerId: null,
    startX: 0,
    startY: 0,
    offset: 0,
    suppressClick: false,
    feedback: computeSwipeFeedback(0, config),
  };

  function setState(next: SwipeState): void {
    state = next;
    for (const listener of [...listeners]) listener();
  }

  function scheduleClickSuppression(): void {
    cancelSuppressTimer();
    cancelSuppressTimer = clock.after(POST_SWIPE_CLICK_SUPPRESS_MS, () => {
      if (disposed) return;
      if (state.suppressClick) {
        setState({ ...state, suppressClick: false });
      }
    });
  }

  return {
    getState: () => state,
    subscribe(listener) {
      listeners.add(listener);
      return () => listeners.delete(listener);
    },
    updateConfig(nextConfig) {
      config = nextConfig;
      if (!isSwipeEnabled(config) && state.phase !== "idle") {
        setState({
          ...state,
          phase: "idle",
          pointerId: null,
          offset: 0,
          feedback: computeSwipeFeedback(0, config),
        });
      }
    },
    onPointerDown({ pointerId, pointerType, x, y }) {
      if (disposed || !isSwipeEnabled(config)) return;
      if (pointerType === "mouse") return;
      setState({
        ...state,
        phase: "tracking",
        pointerId,
        startX: x,
        startY: y,
        offset: 0,
        feedback: computeSwipeFeedback(0, config),
      });
    },
    onPointerMove({ pointerId, x, y }) {
      if (disposed || state.pointerId !== pointerId) return;
      if (state.phase !== "tracking" && state.phase !== "swiping") return;

      const dx = x - state.startX;
      const dy = y - state.startY;

      if (state.phase === "tracking") {
        if (Math.abs(dy) > Math.abs(dx) && Math.abs(dy) >= SWIPE_ACTIVATE_PX) {
          setState({
            ...state,
            phase: "cancelled",
            offset: 0,
            feedback: computeSwipeFeedback(0, config),
          });
          return;
        }
        if (Math.abs(dx) < SWIPE_ACTIVATE_PX) {
          return;
        }
      }

      const nextOffset = clampOffset(dx, config);
      setState({
        ...state,
        phase: "swiping",
        offset: nextOffset,
        feedback: computeSwipeFeedback(nextOffset, config),
      });
    },
    onPointerUp({ pointerId }) {
      if (disposed || state.pointerId !== pointerId) return null;

      let committed: SwipeDirection | null = null;
      const wasSwiping = state.phase === "swiping";

      if (wasSwiping) {
        // Uses synchronous state offset (fixes stale React state defect on fast flicks).
        if (state.offset < -SWIPE_COMMIT_THRESHOLD_PX && config.hasLeftAction) {
          committed = "left";
        } else if (state.offset > SWIPE_COMMIT_THRESHOLD_PX && config.hasRightAction) {
          committed = "right";
        }
      }

      setState({
        ...state,
        phase: "idle",
        pointerId: null,
        offset: 0,
        suppressClick: wasSwiping ? true : state.suppressClick,
        feedback: computeSwipeFeedback(0, config),
      });

      if (wasSwiping) {
        scheduleClickSuppression();
      }

      return committed;
    },
    onPointerCancel({ pointerId }) {
      if (disposed || state.pointerId !== pointerId) return;
      const wasSwiping = state.phase === "swiping";
      // Fixes contract defect: OS pointer cancel never fires swipe actions.
      setState({
        ...state,
        phase: "idle",
        pointerId: null,
        offset: 0,
        suppressClick: wasSwiping ? true : state.suppressClick,
        feedback: computeSwipeFeedback(0, config),
      });
      if (wasSwiping) {
        scheduleClickSuppression();
      }
    },
    shouldSuppressClick: () => state.suppressClick,
    dispose() {
      // Fixes contract defect: clears post-swipe click suppression timer on unmount.
      disposed = true;
      cancelSuppressTimer();
      cancelSuppressTimer = () => {};
      listeners.clear();
    },
  };
}
