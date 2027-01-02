// Creating a worktree, and taking a project off its computer's list.
import { randomUUID } from "expo-crypto";

import { ConnectionError, faultOf } from "../../connection/faults";
import { strings } from "../../strings";
import { recordOf } from "../machines/agents";
import type { Computer } from "./computer";
import type { Outcome } from "./sessionActions";

const ROUTE = "/api/v1/workspace/worktrees";
const PROJECTS = "/api/v1/workspace/projects";

/** The name a worktree gets from what was typed: small letters, digits and single dashes. */
export const slugFrom = (typed: string): string => typed.trim().toLowerCase().replace(/[^a-z0-9-]+/g, "-").replace(/-{2,}/g, "-").replace(/^-+|-+$/g, "");

const answered = (error: unknown): error is ConnectionError & { readonly status: number } => error instanceof ConnectionError && error.status !== undefined;

export type NewWorktree = { readonly computer: Computer; readonly name: string; readonly workspaceId: string; readonly slug: string; readonly requestId: string };

/** `requestId` stays the same for one sheet, so that a second press cannot create a second worktree. */
export async function createWorktree({ computer, name, workspaceId, slug, requestId }: NewWorktree): Promise<Outcome> {
  const say = strings.worktrees.create;
  try {
    await computer.requests.call(ROUTE, { method: "POST", body: { requestId, workspaceId, worktree: { wsId: workspaceId, slug } } });
    await computer.refresh();
    return { ok: true, value: null };
  } catch (error) {
    console.warn("A worktree was not created", faultOf(error).code);
    await computer.refresh();
    if (!answered(error) || error.code === "OPERATION_OUTCOME_UNKNOWN" || error.status === 408 || error.status >= 500) return { ok: false, message: say.unreachable(name) };
    return { ok: false, message: error.status === 409 ? say.exists(slug) : say.failed };
  }
}

/** Takes a project off the list. Its files stay. */
export async function removeProject(computer: Computer, name: string, workspaceId: string): Promise<Outcome> {
  const say = strings.worktrees.project;
  try {
    const { revision } = await computer.requests.call(PROJECTS);
    await computer.requests.call(`${PROJECTS}/${encodeURIComponent(workspaceId)}`, { method: "DELETE", body: { requestId: randomUUID(), expectedRevision: revision } });
  } catch (error) {
    console.warn("A project was not removed", faultOf(error).code);
    await computer.refresh();
    if (!answered(error)) return { ok: false, message: say.unreachable(name) };
    return { ok: false, message: error.code === "PROJECT_BUSY" ? say.busy : error.code === "PROJECT_NOT_FOUND" ? say.notFound : say.failed };
  }
  await computer.refresh();
  return { ok: true, value: null };
}

/** Brings back a worktree that was archived with a receipt. */
export async function restoreWorktree(computer: Computer, workspaceId: string, receiptId: string): Promise<boolean> {
  try {
    await computer.requests.call(`${ROUTE}/restore`, { method: "POST", body: { workspaceId, receiptId } });
    return true;
  } catch (error) {
    console.warn("A worktree was not restored", faultOf(error).code);
    return false;
  } finally {
    await computer.refresh();
  }
}

export const receiptOf = (answer: Record<string, unknown>): string | null => {
  const id = recordOf(answer.receipt)?.id;
  return typeof id === "string" && id !== "" ? id : null;
};
