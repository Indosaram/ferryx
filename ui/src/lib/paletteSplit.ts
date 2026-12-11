import { collectLeafIds, isRedundantSplit, type PaneDirection, type PaneNode } from "../state/paneTree";

type SplitPosition = "first" | "second";
type TargetPane = { tabId: string; leafId: string };

/** Signature of the workspace store's `moveTabToSplit`; the palette never edits the pane tree itself. */
export type MoveTabToSplit = (
  sourceTabId: string,
  targetGroupId: string,
  direction: PaneDirection,
  position?: SplitPosition,
  targetPane?: TargetPane,
) => void;

export type PaletteSplitOptions = {
  direction?: PaneDirection;
  position?: SplitPosition;
  /** Forwarded to `moveTabToSplit`; the store resolves the group from `targetPane` when it is set. */
  targetGroupId?: string;
  /** A leaf of `root` that already shows the source tab, checked with `isRedundantSplit`. */
  sourceLeafId?: string;
};

export type PaletteSplitPlan =
  | {
      ok: true;
      sourceTabId: string;
      targetGroupId: string;
      direction: PaneDirection;
      position: SplitPosition;
      targetPane: TargetPane;
    }
  | { ok: false; reason: "missing-target-leaf" | "redundant" };

/**
 * Decides whether the palette may move `sourceTabId` into a split beside `targetLeafId` of
 * `targetTabId` (whose pane tree is `root`). A tab split against itself, or against the
 * sibling it already sits next to, is refused so nothing is moved and no PTY is touched.
 */
export function planPaletteOpenInSplit(
  root: PaneNode,
  sourceTabId: string,
  targetTabId: string,
  targetLeafId: string,
  options: PaletteSplitOptions = {},
): PaletteSplitPlan {
  const direction = options.direction ?? "horizontal";
  const position = options.position ?? "second";
  const leafIds = collectLeafIds(root);
  if (!leafIds.includes(targetLeafId)) return { ok: false, reason: "missing-target-leaf" };
  const sourceLeafId = sourceTabId === targetTabId ? targetLeafId : options.sourceLeafId;
  if (
    sourceLeafId !== undefined &&
    leafIds.includes(sourceLeafId) &&
    isRedundantSplit(root, sourceLeafId, targetLeafId, direction, position)
  ) {
    return { ok: false, reason: "redundant" };
  }
  return {
    ok: true,
    sourceTabId,
    targetGroupId: options.targetGroupId ?? "",
    direction,
    position,
    targetPane: { tabId: targetTabId, leafId: targetLeafId },
  };
}

/** Applies an accepted plan through the store's `moveTabToSplit`; returns whether it moved anything. */
export function executePaletteOpenInSplit(plan: PaletteSplitPlan, moveTabToSplit: MoveTabToSplit): boolean {
  if (!plan.ok) return false;
  moveTabToSplit(plan.sourceTabId, plan.targetGroupId, plan.direction, plan.position, plan.targetPane);
  return true;
}
