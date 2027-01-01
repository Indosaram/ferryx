// Deleting a worktree: what stands in the way, and what the computer answers.
import { randomUUID } from "expo-crypto";

import { ConnectionError, faultOf } from "../../connection/faults";
import { strings } from "../../strings";
import type { Computer } from "./computer";
import type { Json } from "./requests";
import { receiptOf } from "./worktreeActions";

export type DeleteTarget = { readonly workspaceId: string; readonly wsId: string; readonly slug: string; readonly label: string };

export type Preview = {
  readonly revision: unknown;
  readonly dirty: number;
  readonly open: readonly string[];
  readonly supervisorWork: boolean;
  /** Null when the computer does not say. */
  readonly branchMerged: boolean | null;
};

/** What the person decides, and what the computer can do. */
export type Choice = { readonly deleteBranch: boolean; readonly confirmed: boolean; readonly retires: boolean; readonly sshPanes: boolean };

export type DeleteResult =
  | { readonly kind: "deleted"; readonly note: string | null; readonly receipt: string | null }
  /** The computer asks again, because something would be lost. */
  | { readonly kind: "confirm" }
  | { readonly kind: "refused"; readonly message: string };

const isSsh = ({ workspaceId }: DeleteTarget) => workspaceId.startsWith("ssh:");
const routeOf = (target: DeleteTarget) => (isSsh(target) ? "/api/v1/workspace/ssh-worktrees" : "/api/v1/workspace/worktrees");
const textOf = <Key extends string>(texts: Readonly<Record<Key, string>>, code: string): string | undefined => (Object.hasOwn(texts, code) ? texts[code as Key] : undefined);

function previewOf({ revision, dirtyCount, liveSessionIds, supervisorWork, branchDeletion }: Json): Preview {
  const merged = (branchDeletion as { merged?: unknown } | null | undefined)?.merged;
  return {
    revision: revision ?? null,
    dirty: typeof dirtyCount === "number" ? dirtyCount : 0,
    open: Array.isArray(liveSessionIds) ? liveSessionIds.filter((id): id is string => typeof id === "string") : [],
    supervisorWork: supervisorWork === true,
    branchMerged: typeof merged === "boolean" ? merged : null,
  };
}

/** Null when the computer could not look; a worktree of its own can be deleted all the same. */
export async function readPreview(computer: Computer, target: DeleteTarget): Promise<Preview | null> {
  const query = `workspaceId=${encodeURIComponent(target.workspaceId)}&wsId=${encodeURIComponent(target.wsId)}&slug=${encodeURIComponent(target.slug)}`;
  try {
    return previewOf(await computer.requests.call(`${routeOf(target)}/status?${query}`));
  } catch (error) {
    console.warn("A worktree could not be checked", faultOf(error).code);
    return null;
  }
}

/** Why it cannot be deleted now; null when it can. */
export function blockerOf(target: DeleteTarget, preview: Preview | null, retires: boolean): "supervisor" | "terminals" | "changes" | "unchecked" | null {
  if (!preview) return isSsh(target) ? "unchecked" : null;
  if (preview.supervisorWork) return "supervisor";
  if (isSsh(target)) return null;
  if (preview.open.length > 0) return "terminals";
  return preview.dirty > 0 && !retires ? "changes" : null;
}

/** Something would be lost or archived, so the person is asked twice. */
export function asksTwice(target: DeleteTarget, preview: Preview | null, { deleteBranch, retires }: Choice): boolean {
  const dirty = (preview?.dirty ?? 0) > 0;
  return isSsh(target) ? dirty : retires && (dirty || (deleteBranch && preview?.branchMerged === false));
}

function requestOf(target: DeleteTarget, preview: Preview | null, { deleteBranch, confirmed, retires, sshPanes }: Choice): object {
  const { workspaceId, wsId, slug } = target;
  if (isSsh(target)) return { workspaceId, wsId, slug, destructive: confirmed, ...(sshPanes ? { sessionIds: preview?.open ?? [] } : {}) };
  return {
    requestId: randomUUID(), workspaceId, worktree: { wsId, slug }, deleteBranch,
    ...(confirmed ? { destructive: true } : {}),
    ...(retires ? { receipt: true } : {}),
    ...(preview && preview.revision !== null ? { expectedRevision: preview.revision } : {}),
  };
}

export async function deleteWorktree(computer: Computer, name: string, target: DeleteTarget, preview: Preview | null, choice: Choice): Promise<DeleteResult> {
  const say = strings.worktrees.remove;
  try {
    const answer = await computer.requests.call(routeOf(target), { method: "DELETE", body: requestOf(target, preview, choice) });
    void computer.refresh();
    return { kind: "deleted", note: null, receipt: receiptOf(answer) };
  } catch (error) {
    if (!(error instanceof ConnectionError) || error.status === undefined) return { kind: "refused", message: say.unreachable(name) };
    const { code } = error;
    if ((isSsh(target) || choice.retires) && (code === "DIRTY_WORKTREE" || code === "UNMERGED_BRANCH") && !choice.confirmed) return { kind: "confirm" };
    console.warn("A worktree was not deleted", error.status, code);
    void computer.refresh();
    const note = textOf(say.partial, code);
    if (note) return { kind: "deleted", note, receipt: null };
    return { kind: "refused", message: (isSsh(target) ? textOf(say.sshRefused, code) : undefined) ?? textOf(say.refused, code) ?? say.failed };
  }
}
