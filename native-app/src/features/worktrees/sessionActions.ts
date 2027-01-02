// Starting, closing and repairing a session on its computer. Each says what became of it in words
// for the person; a request whose end is unknown is never sent again by itself.
import { randomUUID } from "expo-crypto";

import { ConnectionError, faultOf } from "../../connection/faults";
import { strings } from "../../strings";
import { recordOf } from "../machines/agents";
import type { Computer } from "./computer";
import { buildRemoteSessionCreateRequest, buildSessionAgentLaunchStartup, type SessionEntry, type WorktreeNode } from "./shared";

/** Enough to find a session again: it is another one once its daemon was restarted without it. */
export type SessionRef = { readonly sessionId: string; readonly daemonEpoch: string | null };

/** The session in an answer of the computer. */
function refOf(row: Readonly<Record<string, unknown>>): SessionRef | null {
  const target = recordOf(row.target);
  const sessionId = target?.sessionId ?? row.sessionId;
  const epoch = target?.daemonEpoch ?? row.daemonEpoch;
  return typeof sessionId === "string" ? { sessionId, daemonEpoch: epoch === undefined || epoch === null ? null : String(epoch) } : null;
}
export type Outcome<Value = null> = { readonly ok: true; readonly value: Value } | { readonly ok: false; readonly message: string };

const done = <Value>(value: Value): Outcome<Value> => ({ ok: true, value });
const failed = (message: string): { readonly ok: false; readonly message: string } => ({ ok: false, message });
/** No answer, a timeout and a broken computer leave open whether the request was carried out. */
const isUnknown = ({ status, code }: ConnectionError) => code === "OPERATION_OUTCOME_UNKNOWN" || status === undefined || status < 400 || status === 408 || status >= 500;
const codeOf = (error: unknown) => (error instanceof ConnectionError ? error.code : faultOf(error).code);
const pathOf = ({ sessionId }: SessionRef) => `/api/v1/sessions/${encodeURIComponent(sessionId)}`;

function startRefusal(error: unknown, { agent, external, computer }: { agent: string | null; external: boolean; computer: string }): string {
  const say = strings.sessions.startFailed;
  if (!(error instanceof ConnectionError)) return say.unreachable(computer);
  if (isUnknown(error)) return error.code === "MACHINE_OFFLINE" ? say.unreachable(computer) : agent ? say.chatUnknown : say.terminalUnknown;
  if (agent && error.code === "AGENT_NOT_INSTALLED") return say.notInstalled(agent, computer);
  if (agent && error.code === "AGENT_LAUNCH_UNSUPPORTED") return say.launchUnsupported(agent);
  if (external && error.status === 400 && error.code === "INVALID_REQUEST") return say.externalUnsupported(computer);
  return say.other;
}

export type NewSession = {
  readonly computer: Computer;
  /** The computer's name, for what goes wrong. */
  readonly name: string;
  readonly node: WorktreeNode;
  /** The agent of a new chat; null starts a terminal. */
  readonly agent: string | null;
};

export async function startSession({ computer, name, node, agent }: NewSession): Promise<Outcome<SessionRef>> {
  const say = strings.sessions.startFailed;
  const { capabilities } = computer.state();
  const external = node.worktreeSlug === null && !node.root;
  if (node.workspaceId.startsWith("ssh:")) return failed(say.ssh(name));
  const startup = agent === null ? ({ kind: "shell" } as const) : buildSessionAgentLaunchStartup({ agentType: agent });
  if (!startup) return failed(say.launchUnsupported(agent ?? ""));
  if (agent !== null && !capabilities.includes("sessionAgentLaunchV1")) return failed(say.updateForChat(name));
  if (external && !capabilities.includes("externalWorktreeSpawnV1")) return failed(say.externalUnsupported(name));
  try {
    const row = await computer.requests.call("/api/v1/sessions", {
      method: "POST",
      body: buildRemoteSessionCreateRequest({
        requestId: randomUUID(), workspaceId: node.workspaceId, worktreeSlug: node.worktreeSlug, startup, capabilities,
        ...(node.worktreeSlug === null ? { worktreePath: node.path } : {}),
      }),
    });
    const started = refOf(row);
    if (!started) return failed(agent ? say.chatUnknown : say.terminalUnknown);
    computer.started(row);
    return done(started);
  } catch (error) {
    console.warn("A session was not started", codeOf(error));
    return failed(startRefusal(error, { agent, external, computer: name }));
  }
}

const GONE = ["SESSION_NOT_FOUND", "SESSION_EXPIRED", "STALE_EPOCH", "NOT_FOUND"];

/** Ends the session on its computer, for every device. Nothing else is changed. */
export async function closeSession(computer: Computer, name: string, session: SessionRef): Promise<Outcome> {
  const say = strings.sessions.closeFailed;
  try {
    await computer.requests.call(pathOf(session), { method: "DELETE", body: { requestId: randomUUID(), daemonEpoch: session.daemonEpoch } });
  } catch (error) {
    const code = codeOf(error);
    if (!GONE.includes(code)) {
      console.warn("A session was not closed", code);
      await computer.refresh();
      return failed(error instanceof ConnectionError && error.status !== undefined ? say.other : say.unreachable(name));
    }
  }
  computer.ended(session.sessionId);
  await computer.refresh();
  return done(null);
}

/** Starts an ended session again, as its computer kept it. */
export async function restoreSession(computer: Computer, name: string, session: SessionRef): Promise<Outcome<SessionRef>> {
  const say = strings.sessions.restoreFailed;
  try {
    const row = await computer.requests.call(`${pathOf(session)}/restore`, { method: "POST" });
    computer.started(row);
    await computer.refresh();
    // A computer that was started again runs the session under a new epoch, never under the old one.
    return done(refOf(row) ?? { sessionId: session.sessionId, daemonEpoch: null });
  } catch (error) {
    const code = codeOf(error);
    console.warn("A session was not restored", code);
    if (code === "AGENT_SESSION_CONFLICT") return failed(say.conflict);
    if (code === "PANE_NOT_RESTORABLE") return failed(say.notRestorable);
    return failed(error instanceof ConnectionError && error.status !== undefined ? say.other : say.unreachable(name));
  }
}

/** Forgets a state that an agent is stuck in. */
export async function resetAgents(computer: Computer, sessions: readonly SessionEntry[]): Promise<Outcome> {
  const results = await Promise.allSettled(
    sessions.map(({ sessionId }) => computer.requests.call(`/api/v1/workspace/sessions/${encodeURIComponent(sessionId)}/agent-state/reset`, { method: "POST" })),
  );
  const missed = results.filter(({ status }) => status === "rejected").length;
  await computer.refresh();
  return missed === 0 ? done(null) : failed(strings.sessions.resetFailed(missed, sessions.length));
}
