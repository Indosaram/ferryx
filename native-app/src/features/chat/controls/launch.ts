// Starting a chat with a chosen agent, model and access, and continuing a conversation in a new
// session. Each asks the computer once: without an answer nothing is started a second time.
import { randomUUID } from "expo-crypto";

import { ConnectionError } from "../../../connection/faults";
import { strings } from "../../../strings";
import { recordOf } from "../../machines/agents";
import type { Computer } from "../../worktrees/computer";
import type { SessionRef } from "../../worktrees/sessionActions";
import type { SessionEntry, WorktreeNode } from "../../worktrees/shared";
import {
  agentDisplayNameForType, buildRemoteSessionCreateRequest, buildSessionAgentLaunchStartup, type ContinuationSession, type ContinueMode,
  getContinuationAffordance, type PermissionMode, type Startup, TERMINAL_CONTINUE_V1,
} from "./shared";

export type Launched =
  | { readonly state: "started"; readonly session: SessionRef }
  /** Nothing was started: the same can be tried again. */
  | { readonly state: "failed"; readonly message: string }
  /** It may run: the sessions of the worktree tell. */
  | { readonly state: "unknown"; readonly message: string };

export type Where = { readonly computer: Computer; readonly name: string; readonly node: WorktreeNode };

async function create({ computer, node }: Where, startup: Startup, say: { readonly unknown: string; refused(code: string): string }): Promise<Launched> {
  const { capabilities } = computer.state();
  try {
    const row = await computer.requests.call("/api/v1/sessions", {
      method: "POST",
      body: buildRemoteSessionCreateRequest({
        requestId: randomUUID(), workspaceId: node.workspaceId, worktreeSlug: node.worktreeSlug, startup, capabilities,
        ...(node.worktreeSlug === null ? { worktreePath: node.path } : {}),
      }),
    });
    const target = recordOf(row.target);
    const [sessionId, epoch] = [target?.sessionId ?? row.sessionId, target?.daemonEpoch ?? row.daemonEpoch];
    if (typeof sessionId !== "string") return { state: "unknown", message: say.unknown };
    computer.started(row);
    return { state: "started", session: { sessionId, daemonEpoch: epoch === undefined || epoch === null ? null : String(epoch) } };
  } catch (error) {
    const known = error instanceof ConnectionError ? error : null;
    console.warn("A chat was not started", known?.code ?? "");
    if (known?.code === "MACHINE_OFFLINE" && known.status === undefined) return { state: "failed", message: say.refused(known.code) };
    if (!known || known.code === "OPERATION_OUTCOME_UNKNOWN" || known.status === undefined || known.status === 408 || known.status >= 500) {
      void computer.refresh();
      return { state: "unknown", message: say.unknown };
    }
    return { state: "failed", message: say.refused(known.code) };
  }
}

export type ChatOptions = { readonly agent: string; readonly model: string | null; readonly effort: string | null; readonly access: PermissionMode | null };

export async function startChat(where: Where, options: ChatOptions): Promise<Launched> {
  const say = strings.sessions.startFailed;
  const { capabilities } = where.computer.state();
  const agent = agentDisplayNameForType(options.agent) ?? options.agent;
  // What the agent does not take is left out.
  const startup = buildSessionAgentLaunchStartup({ agentType: options.agent, model: options.model, effort: options.effort, permissionMode: options.access });
  if (!startup) return { state: "failed", message: say.launchUnsupported(agent) };
  if (where.node.workspaceId.startsWith("ssh:")) return { state: "failed", message: say.ssh(where.name) };
  if (!capabilities.includes("sessionAgentLaunchV1")) return { state: "failed", message: say.updateForChat(where.name) };
  return create(where, startup, {
    unknown: strings.chatWriting.newChat.unknown,
    refused: (code) => (code === "MACHINE_OFFLINE" ? say.unreachable(where.name) : code === "AGENT_NOT_INSTALLED" ? say.notInstalled(agent, where.name) : code === "AGENT_LAUNCH_UNSUPPORTED" ? say.launchUnsupported(agent) : say.other),
  });
}

type Kept = SessionEntry & { readonly providerSession?: unknown };

const asContinuation = ({ sessionId, agentType, activityState, running, providerSession }: Kept, workspaceId: string): ContinuationSession => ({
  id: sessionId, workspaceId, agentType, backendSessionId: running ? sessionId : null, providerSession: providerSession ?? null,
  lifecycle: running ? (activityState === "working" ? "working" : "idle") : "exited",
});

/** How this conversation can go on in a session of its own. Empty where its computer or agent cannot. */
export function continuationOf(session: Kept, others: readonly SessionEntry[], workspaceId: string, capabilities: readonly string[]) {
  return getContinuationAffordance(asContinuation(session, workspaceId), {
    sessions: others.map((other) => asContinuation(other, workspaceId)),
    remoteOwner: true,
    terminalContinueV1: capabilities.includes(TERMINAL_CONTINUE_V1),
    ...(session.activityState ? { activityState: session.activityState } : {}),
  });
}

export function continueChat(where: Where, affordance: ReturnType<typeof continuationOf>, mode: ContinueMode): Promise<Launched> {
  const say = strings.chatWriting.continueChat;
  const startup = affordance.startup(mode);
  if (!startup) return Promise.resolve({ state: "failed", message: say.failed });
  return create(where, startup, { unknown: say.unknown, refused: (code) => (code === "AGENT_SESSION_CONFLICT" ? strings.sessions.restoreFailed.conflict : say.failed) });
}
