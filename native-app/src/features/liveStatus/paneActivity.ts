export interface PaneActivityState {
  readonly claims: readonly string[];
  readonly nextId: number;
}

export type PaneActivityAction =
  | { readonly type: "CLAIM"; readonly claimId: string }
  | { readonly type: "RELEASE"; readonly claimId: string };

export function createInitialPaneActivityState(): PaneActivityState {
  return {
    claims: [],
    nextId: 1,
  };
}

/**
 * Pure LIFO reducer for active pane claims.
 * Re-claiming the already-active tail pane is a no-op returning the exact same state.
 */
export function reducePaneActivity(
  state: PaneActivityState,
  action: PaneActivityAction,
): PaneActivityState {
  switch (action.type) {
    case "CLAIM": {
      if (
        state.claims.length > 0 &&
        state.claims[state.claims.length - 1] === action.claimId
      ) {
        return state;
      }
      const nextClaims = state.claims.filter((existing) => existing !== action.claimId);
      nextClaims.push(action.claimId);
      return { ...state, claims: nextClaims };
    }

    case "RELEASE": {
      if (!state.claims.includes(action.claimId)) {
        return state;
      }
      return {
        ...state,
        claims: state.claims.filter((existing) => existing !== action.claimId),
      };
    }
  }
}

export function isActivePaneClaim(state: PaneActivityState, claimId: string): boolean {
  return state.claims.length > 0 && state.claims[state.claims.length - 1] === claimId;
}

export interface PaneActivityHandle {
  readonly claimId: string;
  setVisible(visible: boolean): void;
  focus(): void;
  isActive(): boolean;
  dispose(): void;
}

export interface PaneActivityRegistry {
  registerPane(initialVisible?: boolean): PaneActivityHandle;
  getState(): PaneActivityState;
  getActiveClaimId(): string | null;
}

/**
 * Encapsulated pane activity registry for native screen/pane focus lifecycles.
 * Avoids module-level render mutation and web DOM pointer/keydown assumptions.
 */
export function createPaneActivityRegistry(): PaneActivityRegistry {
  let state = createInitialPaneActivityState();

  return {
    registerPane(initialVisible = false): PaneActivityHandle {
      const claimId = `pane-claim-${state.nextId}`;
      state = { ...state, nextId: state.nextId + 1 };
      let visible = initialVisible;
      let disposed = false;

      if (visible) {
        state = reducePaneActivity(state, { type: "CLAIM", claimId });
      }

      return {
        claimId,
        setVisible(nextVisible: boolean): void {
          if (disposed || visible === nextVisible) {
            return;
          }
          visible = nextVisible;
          state = reducePaneActivity(state, {
            type: visible ? "CLAIM" : "RELEASE",
            claimId,
          });
        },
        focus(): void {
          if (disposed || !visible) {
            return;
          }
          state = reducePaneActivity(state, { type: "CLAIM", claimId });
        },
        isActive(): boolean {
          return !disposed && visible && isActivePaneClaim(state, claimId);
        },
        dispose(): void {
          if (disposed) {
            return;
          }
          disposed = true;
          visible = false;
          state = reducePaneActivity(state, { type: "RELEASE", claimId });
        },
      };
    },

    getState(): PaneActivityState {
      return state;
    },

    getActiveClaimId(): string | null {
      return state.claims.length > 0
        ? (state.claims[state.claims.length - 1] ?? null)
        : null;
    },
  };
}
