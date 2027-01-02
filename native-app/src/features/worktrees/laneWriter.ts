// Tells a computer that a worktree was pinned or put away.
import { faultOf } from "../../connection/faults";
import type { Computer } from "./computer";
import type { LanePorts, LaneTarget, Written } from "./lanes";
import type { LaneAction, LaneState } from "./shared";
import { recordOf } from "../machines/agents";

const STATES: readonly LaneState[] = ["active", "pinned", "settled", "snoozed", "archived"];

/** The workspace that a lane key names: `w:<workspace>/<name>` or `p:<workspace>/<path>`. */
export const laneWorkspaceId = (key: string): string => key.slice(2, key.startsWith("w:") ? key.lastIndexOf("/") : key.indexOf("/"));

const requestOf = ({ node }: LaneTarget, action: LaneAction, expectedRevision: number | undefined) => ({
  worktreeKey: node.lifecycleKey,
  workspaceId: laneWorkspaceId(node.lifecycleKey),
  path: node.path,
  action,
  ...(action === "pin" ? { pinned: true } : {}),
  ...(expectedRevision === undefined ? {} : { expectedRevision }),
});

export function laneWriter(computerOf: (machineId: string) => Computer, onRefused: (name: string, error: unknown) => void): LanePorts["write"] {
  return async (target, action, expectedRevision): Promise<Written | null> => {
    try {
      const computer = computerOf(target.machineId);
      try {
        const row = recordOf((await computer.requests.call("/api/v1/workspace/worktrees/lane", { method: "POST", body: requestOf(target, action, expectedRevision) })).row);
        const state = STATES.find((known) => known === row?.effectiveState);
        return state && typeof row?.revision === "number" ? { state, revision: row.revision } : null;
      } finally {
        // The list shows what the computer stored, also when it refused.
        void computer.refresh();
      }
    } catch (error) {
      console.warn("A worktree was not pinned or put away", faultOf(error).code);
      onRefused(target.node.worktreeSlug ?? target.node.label, error);
      return null;
    }
  };
}
