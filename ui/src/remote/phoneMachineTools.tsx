// Phone wiring for the paired computer's tools: the Fleet destination's resource reads and
// account switches, the dev-server preview ticket, and the git confirmation sheet's HEAD read.
// Every request rides an authenticated machine route; nothing here names a filesystem path
// except the worktree path the computer itself listed, which only the approval request carries.
import { useCallback, useEffect, useState } from "react";

import type { GitHeadState, GitLandingAction } from "../lib/gitWriteTypes";
import type { AgentAccountProfile, HostAccountToggle } from "../lib/agentAccounts";
import type { UndoHandle } from "../lib/supervisorPanel/contract";
import { AGENT_CONTROL_API, parseMutationFailedEvent, type AgentControlRequest } from "../lib/supervisorPanel/model";
import type { AgentControlSendResult, SessionTriagePort } from "../lib/supervisorPanel/usePanelAttention";
import type { PairedInvoke } from "../lib/systemResources";
import { MobileSheet } from "./chat/MobileSheet";
import type { SupervisorFrameBus } from "./home/machineSupervisorSources";
import { PREVIEW_FORWARD_TARGET } from "./MobileDevPreviewSheet";
import { RemoteGitConfirmSheet } from "./RemoteGitConfirmSheet";
import { remoteFetchE2E } from "./relayE2E";
import { remoteFetch } from "./remoteClient";
import type { SupervisorFetch, SupervisorHttpResponse } from "./remoteSupervisor";
import { userFacingError } from "./userFacingError";

export const RESOURCES_PATH = "/api/v1/resources";
export const ACCOUNT_LIST_PATH = "/api/v1/agent-accounts";
export const ACCOUNT_TOGGLE_PATH = "/api/v1/agent-accounts/toggle";
export const WORKTREE_LIST_PATH = "/api/v1/workspace/worktrees";
export const SOCKET_TICKET_PATH = "/api/v1/socket-ticket";

type MachineFetchFor = (machineId: string) => SupervisorFetch | null;
type CodedError = { readonly code: string; readonly message: string };

function coded(code: string, message: string): CodedError {
  return { code, message };
}

function bodyJson(res: SupervisorHttpResponse): unknown {
  try {
    return JSON.parse(typeof res.body === "string" ? res.body : new TextDecoder().decode(res.body));
  } catch {
    return null;
  }
}

function refusalCode(data: unknown, status: number): string {
  const record = data && typeof data === "object" ? (data as { code?: unknown; error?: { code?: unknown } | null }) : null;
  const code = typeof record?.code === "string" ? record.code : record?.error?.code;
  return typeof code === "string" && code !== "" ? code : `HTTP_${status}`;
}

const ok = (status: number) => status >= 200 && status < 300;

function recordOf(value: unknown): Record<string, unknown> | null {
  return value && typeof value === "object" && !Array.isArray(value) ? (value as Record<string, unknown>) : null;
}

function textOf(value: unknown): string | null {
  return typeof value === "string" && value.trim() ? value : null;
}

/**
 * The host's answer to one agent-control team operation. A refusal keeps the daemon's wire code
 * (`REQUEST_CONFLICT`, `UNAUTHORIZED`, ...). The team route answers a mark with the session's new
 * triage (`{ session: { sessionId, triage } }`) and no undo field, so the Undo of a Done / Snooze
 * is the daemon's own undo contract: `open` fenced on the episode and revision the mark produced.
 */
export function agentControlSendResult(request: AgentControlRequest<unknown>, res: SupervisorHttpResponse): AgentControlSendResult {
  const reply = recordOf(bodyJson(res));
  if (!ok(res.status)) {
    const error = recordOf(reply?.error);
    const code = textOf(error?.code) ?? `HTTP_${res.status}`;
    // The host's own text is diagnostics; the phone shows one plain sentence for the refusal.
    return { ok: false, code, message: userFacingError({ code, status: res.status, message: textOf(error?.message) ?? "" }) };
  }
  if (reply && "undo" in reply) return { ok: true, undo: reply.undo as UndoHandle | null };
  if (request.op !== "triage" || recordOf(request.body)?.state === "open") return { ok: true };
  const session = recordOf(reply?.session);
  const triage = recordOf(session?.triage);
  const sessionId = textOf(session?.sessionId);
  const expectedEpisode = textOf(triage?.episode);
  const expectedRevision = triage?.triageRevision;
  if (!sessionId || !expectedEpisode || typeof expectedRevision !== "number") return { ok: true };
  return {
    ok: true,
    undo: {
      kind: "sessionTriage",
      payload: { sessionId, expectedEpisode, expectedRevision, previousSettledAtMs: null, previousSnoozeUntilMs: null },
    },
  };
}

/**
 * The phone panel's triage port: Done / Snooze / Undo, inbox answers and held-draft clears go to
 * the pinned panel host's `POST /api/v1/agent-control/team/{op}` through its authenticated fetch
 * (read at send time), and `mutation.failed` frames arrive on that machine's events bus.
 */
export function createSessionTriagePort(
  hostId: string,
  currentFetch: () => SupervisorFetch | null,
  bus: Pick<SupervisorFrameBus, "subscribe">,
): SessionTriagePort {
  return {
    send: async (request) => {
      const fetchLike = currentFetch();
      if (!fetchLike) return { ok: false, code: "UNAVAILABLE", message: "This computer is not reachable right now." };
      const res = await fetchLike(`${AGENT_CONTROL_API}/team/${request.op}`, {
        method: "POST",
        headers: { "Content-Type": "application/json" },
        body: JSON.stringify(request.body),
      });
      return agentControlSendResult(request, res);
    },
    subscribeMutationFailed: (handler) =>
      bus.subscribe(hostId, (frame) => {
        const event = parseMutationFailedEvent(frame);
        if (event) handler(event);
      }),
  };
}

/**
 * The Fleet view's `paired_host_operation` over the phone's per-machine fetch: `GET
 * /api/v1/resources` on the named machine, wrapped as the desktop IPC envelope. A machine without
 * the route is `PAIRED_HOST_CAPABILITY_UNAVAILABLE` (update needed); no fetch is unreachable.
 */
export function phoneFleetInvoke(fetchFor: MachineFetchFor): PairedInvoke {
  return async (_command, { request }) => {
    const hostId = (request as { hostId?: unknown } | null)?.hostId;
    if (typeof hostId !== "string") throw coded("INVALID_REQUEST", "No machine was named.");
    const fetchLike = fetchFor(hostId);
    if (!fetchLike) throw coded("UNREACHABLE", "This computer is not reachable right now.");
    const res = await fetchLike(RESOURCES_PATH);
    if (res.status === 404) throw coded("PAIRED_HOST_CAPABILITY_UNAVAILABLE", "This computer cannot report its resources yet.");
    if (!ok(res.status)) throw coded(refusalCode(bodyJson(res), res.status), "The computer refused the resource read.");
    return { hostId, result: { kind: "resources", data: bodyJson(res) } };
  };
}

/** One machine's account switch (`POST /api/v1/agent-accounts/toggle`); a refusal keeps its code. */
export function phoneAccountToggle(fetchFor: MachineFetchFor): HostAccountToggle {
  return async (hostId, _provider, accountId, enabled) => {
    const fetchLike = fetchFor(hostId);
    if (!fetchLike) throw coded("UNREACHABLE", "This computer is not reachable right now.");
    const res = await fetchLike(ACCOUNT_TOGGLE_PATH, {
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify({ accountId, enabled }),
    });
    if (!ok(res.status)) throw coded(refusalCode(bodyJson(res), res.status), "The computer refused the account switch.");
  };
}

/** One machine's account profiles (`GET /api/v1/agent-accounts`); a refusal keeps its code. */
export async function readPhoneAgentAccounts(fetchLike: SupervisorFetch): Promise<AgentAccountProfile[]> {
  const res = await fetchLike(ACCOUNT_LIST_PATH);
  if (!ok(res.status)) throw coded(refusalCode(bodyJson(res), res.status), "The computer refused the account list.");
  const profiles = recordOf(bodyJson(res))?.profiles;
  return Array.isArray(profiles) ? (profiles as AgentAccountProfile[]) : [];
}

/**
 * The account profiles the Fleet destination switches on every machine: each reachable machine's
 * list, one entry per account id (the first machine that lists it wins). A machine that cannot
 * be read adds nothing; the switch still reports it per machine.
 */
export function usePhoneFleetAccounts(fetchFor: MachineFetchFor, hostIds: readonly string[]): readonly AgentAccountProfile[] {
  const [accounts, setAccounts] = useState<readonly AgentAccountProfile[]>([]);
  const hostKey = hostIds.join("\n");
  useEffect(() => {
    let live = true;
    const reads = hostKey
      .split("\n")
      .filter(Boolean)
      .map((hostId) => {
        const fetchLike = fetchFor(hostId);
        return fetchLike ? readPhoneAgentAccounts(fetchLike) : Promise.resolve([]);
      });
    void Promise.allSettled(reads).then((results) => {
      if (!live) return;
      const byId = new Map<string, AgentAccountProfile>();
      for (const result of results) {
        if (result.status !== "fulfilled") continue;
        for (const profile of result.value) if (!byId.has(profile.id)) byId.set(profile.id, profile);
      }
      setAccounts([...byId.values()]);
    });
    return () => {
      live = false;
    };
  }, [fetchFor, hostKey]);
  return accounts;
}

/** A single-use socket ticket bound to the preview forward target, minted with the device bearer. */
export async function mintPreviewSocketTicket(baseUrl: string, token: string): Promise<string> {
  const res = await remoteFetch(baseUrl, SOCKET_TICKET_PATH, {
    method: "POST",
    headers: { Authorization: `Bearer ${token}`, "Content-Type": "application/json" },
    body: JSON.stringify({ target: PREVIEW_FORWARD_TARGET }),
  });
  if (!res.ok) throw coded("PREVIEW_TICKET_UNAVAILABLE", `The preview ticket was refused (HTTP ${res.status}).`);
  const ticket = ((await res.json().catch(() => null)) as { ticket?: unknown } | null)?.ticket;
  if (typeof ticket !== "string" || ticket === "") throw coded("PREVIEW_TICKET_UNAVAILABLE", "The computer answered without a ticket.");
  return ticket;
}

export interface RemoteWorktreeHead {
  readonly head: GitHeadState;
  readonly worktreePath: string;
}

/**
 * Reads one managed worktree's HEAD, short branch and checkout path from the computer's own
 * listing, over the paired end-to-end channel only.
 */
export async function readRemoteWorktreeHead(
  baseUrl: string,
  token: string,
  workspaceId: string,
  slug: string | null,
): Promise<RemoteWorktreeHead> {
  const res = await remoteFetchE2E(baseUrl, `${WORKTREE_LIST_PATH}?workspaceId=${encodeURIComponent(workspaceId)}`, {
    headers: { Authorization: `Bearer ${token}` },
  });
  const data = (await res.json().catch(() => null)) as { worktrees?: unknown } | null;
  if (!res.ok) throw { ...coded(refusalCode(data, res.status), "The worktree could not be read."), status: res.status };
  const listed = data?.worktrees;
  const rows: unknown[] = Array.isArray(listed) ? listed : [];
  for (const raw of rows) {
    const row = raw as { identity?: { wsId?: unknown; slug?: unknown } | null; root?: unknown; head?: unknown; branch?: unknown; path?: unknown };
    // The root checkout is the row the host marks `root: true` (hosts advertising
    // `gitRootCheckout`); a managed worktree is matched by its identity.
    const matches = slug === null
      ? row.root === true
      : row.identity?.wsId === workspaceId && row.identity?.slug === slug;
    if (!matches) continue;
    if (typeof row.head !== "string" || typeof row.path !== "string") break;
    const branch = typeof row.branch === "string" ? row.branch.replace(/^refs\/heads\//, "") : null;
    return { head: { head: row.head, branch }, worktreePath: row.path };
  }
  throw coded("NOT_FOUND", "This worktree is not on the computer anymore.");
}

export interface PhoneGitActionSheetProps {
  readonly baseUrl: string;
  readonly token: string;
  readonly workspaceId: string;
  /** Null for the repository root checkout. */
  readonly slug: string | null;
  readonly action: GitLandingAction;
  /** The computer accepts `stageAll` on a commit (`COMMIT_STAGE_ALL_CAPABILITY`). */
  readonly commitStageAllSupported?: boolean;
  readonly onClose: () => void;
}

/**
 * Reads the worktree first, then shows the confirmation sheet with that HEAD and checkout path,
 * so a PR write, merge or Land asks the computer for its approval receipt before it is sent.
 */
export function PhoneGitActionSheet({ baseUrl, token, workspaceId, slug, action, commitStageAllSupported = false, onClose }: PhoneGitActionSheetProps) {
  const [state, setState] = useState<
    { kind: "reading" } | { kind: "ready"; worktree: RemoteWorktreeHead } | { kind: "failed"; message: string }
  >({ kind: "reading" });
  const refreshGitState = useCallback(
    async () => (await readRemoteWorktreeHead(baseUrl, token, workspaceId, slug)).head,
    [baseUrl, slug, token, workspaceId],
  );

  useEffect(() => {
    let cancelled = false;
    setState({ kind: "reading" });
    readRemoteWorktreeHead(baseUrl, token, workspaceId, slug).then(
      (worktree) => {
        if (!cancelled) setState({ kind: "ready", worktree });
      },
      (error: unknown) => {
        console.warn("git sheet: the worktree could not be read", error);
        if (!cancelled) setState({ kind: "failed", message: userFacingError(error, { action: "read the worktree" }) });
      },
    );
    return () => {
      cancelled = true;
    };
  }, [baseUrl, slug, token, workspaceId]);

  if (state.kind === "ready") {
    return (
      <RemoteGitConfirmSheet
        baseUrl={baseUrl}
        token={token}
        workspaceId={workspaceId}
        slug={slug}
        action={action}
        commitStageAllSupported={commitStageAllSupported}
        head={state.worktree.head}
        worktreePath={state.worktree.worktreePath}
        refreshGitState={refreshGitState}
        onClose={onClose}
      />
    );
  }
  return (
    <MobileSheet open onOpenChange={(open) => (open ? undefined : onClose())} title="Git" ariaLabel="Git" testId="phone-git-action-loading">
      <p role={state.kind === "failed" ? "alert" : "status"} className="px-3 pb-4 text-sm text-chat-foreground-secondary">
        {state.kind === "failed" ? state.message : "Reading the worktree..."}
      </p>
    </MobileSheet>
  );
}
