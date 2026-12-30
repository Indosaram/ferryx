import { extractNormalizedProviderSession, getAgentReconnectAffordance } from "./agentResumeAffordance";
import { safeRandomUUID } from "./uuid";
import { switchDebug } from "./switchDebug";
import { closeTerminal, spawnTerminalDetailed, toIpcError } from "./tauri";
import type { SpawnTerminalRequest, SpawnTerminalResult } from "./tauri";
import type { StructuredIpcError, TerminalSession } from "./types";
import { closeUnusedSession, type UnusedSessionOptions } from "./unusedSession";

type ReconnectAction =
  | { type: "SET_RECONNECT_LIFECYCLE"; sessionId: string; lifecycle: "validating" | "spawning" | "binding" | "failed"; error?: StructuredIpcError | null; requestId?: string | null }
  | { type: "REBIND_SESSION_BACKEND"; sessionId: string; backendSessionId: string; cwd?: string; daemonEpoch?: string | null; incarnation?: string | null; clearAgent?: boolean };

export type AgentReconnectDependencies = {
  getSessions: () => Readonly<Record<string, TerminalSession>>;
  dispatch: (action: ReconnectAction) => void;
  spawn?: typeof spawnTerminalDetailed;
  attach: (result: SpawnTerminalResult, localSession: TerminalSession) => Promise<void>;
  close?: (backendSessionId: string) => Promise<void>;
  persist?: (result: SpawnTerminalResult, localSession: TerminalSession) => void | Promise<void>;
  createRequestId?: () => string;
  inSharedLayout?: UnusedSessionOptions["inSharedLayout"];
  /** Overall budget for spawn + attach + persist; defaults to AGENT_RECONNECT_DEADLINE_MS. */
  deadlineMs?: number;
};

/** Overall deadline for one reconnect attempt so a hung stage lands on Retry instead of spinning forever. */
export const AGENT_RECONNECT_DEADLINE_MS = 30_000;

type ReconnectStage = "spawn" | "attach" | "persist";

const inFlightReconnects = new Map<string, Promise<SpawnTerminalResult>>();

type UnclaimedSession = { backendSessionId: string; options: UnusedSessionOptions };

// A retry repeats its request id, and the daemon keeps one session per conversation, so several
// attempts can hold the same session. What an attempt gives up is closed only once no attempt on
// that conversation is left, and then only if nothing else uses it.
const runningAttempts = new Map<string, number>();
const unclaimedSessions = new Map<string, UnclaimedSession[]>();
const closingUnclaimed = new Map<string, Promise<void>>();

function giveUpSession(conversation: string, session: UnclaimedSession): void {
  unclaimedSessions.set(conversation, [...(unclaimedSessions.get(conversation) ?? []), session]);
}

function closeUnclaimed(conversation: string): Promise<void> {
  const closing = closingUnclaimed.get(conversation);
  if (closing) return closing;
  if (runningAttempts.has(conversation) || !unclaimedSessions.has(conversation)) return Promise.resolve();
  const work = (async () => {
    try {
      while (!runningAttempts.has(conversation)) {
        const [next, ...rest] = unclaimedSessions.get(conversation) ?? [];
        if (!next) return;
        if (rest.length > 0) unclaimedSessions.set(conversation, rest);
        else unclaimedSessions.delete(conversation);
        await closeUnusedSession(next.backendSessionId, next.options);
        // An attempt that began meanwhile may be handed this session; it decides at its end.
        if (runningAttempts.has(conversation)) giveUpSession(conversation, next);
      }
    } finally {
      closingUnclaimed.delete(conversation);
    }
  })();
  closingUnclaimed.set(conversation, work);
  return work;
}

export type ConversationAttempt = {
  /** A close already under way, which must end before the daemon is asked for that session again. */
  closing: Promise<void> | undefined;
  /** Leaves a session unbound; it is closed once no attempt is left and nothing else uses it. */
  giveUp: (backendSessionId: string, options: UnusedSessionOptions) => Promise<void>;
  finish: () => Promise<void>;
};

/** Counts a spawn as an attempt on the conversation it resumes; any other spawn stands alone. */
export function beginConversationAttempt(startup: SpawnTerminalRequest["startup"]): ConversationAttempt {
  if (startup?.kind !== "agentResume") {
    return { closing: undefined, giveUp: closeUnusedSession, finish: () => Promise.resolve() };
  }
  const conversation = conversationKey(startup.providerSession);
  const closing = closingUnclaimed.get(conversation);
  runningAttempts.set(conversation, (runningAttempts.get(conversation) ?? 0) + 1);
  return {
    closing,
    giveUp: (backendSessionId, options) => {
      giveUpSession(conversation, {
        backendSessionId,
        options: { ...options, isClaimed: () => runningAttempts.has(conversation) },
      });
      return closeUnclaimed(conversation);
    },
    finish: () => {
      const left = (runningAttempts.get(conversation) ?? 1) - 1;
      if (left > 0) runningAttempts.set(conversation, left);
      else runningAttempts.delete(conversation);
      return closeUnclaimed(conversation);
    },
  };
}

function conversationKey(session: { key: string; id: string }): string {
  return `${session.key}:${session.id}`;
}

function defaultRequestId(): string {
  return `agent-reconnect-${safeRandomUUID()}`;
}

function invalidReconnect(message: string): StructuredIpcError {
  return { code: "AGENT_RESUME_INVALID", message };
}

export function reconnectAgentSession(
  localSessionId: string,
  dependencies: AgentReconnectDependencies,
): Promise<SpawnTerminalResult> {
  const existing = inFlightReconnects.get(localSessionId);
  if (existing) return existing;

  const attempt = (async () => {
    const initial = dependencies.getSessions()[localSessionId];
    let spawned: SpawnTerminalResult | null = null;
    let conversation: ConversationAttempt | null = null;
    const startedAt = Date.now();
    const deadlineMs = dependencies.deadlineMs ?? AGENT_RECONNECT_DEADLINE_MS;
    const close = dependencies.close ?? closeTerminal;
    const unused: UnusedSessionOptions = {
      place: initial,
      getSessions: dependencies.getSessions,
      close,
      ...(dependencies.inSharedLayout ? { inSharedLayout: dependencies.inSharedLayout } : {}),
    };
    // Race one stage against the remaining attempt budget; the timer is always cleared.
    const runStage = async <T>(stage: ReconnectStage, work: Promise<T>, onTimeout?: () => void): Promise<T> => {
      const log = (phase: "begin" | "end" | "timeout" | "failure", errorCode: string | null) => switchDebug("agent.reconnect.stage", {
        sessionId: localSessionId, stage, phase, elapsedMs: Date.now() - startedAt, errorCode,
      });
      const timeoutError: StructuredIpcError = {
        code: "SPAWN_ATTEMPT_TIMEOUT",
        message: "Agent reconnect did not finish in time. Retry to reconnect.",
        details: { stage, delivery: spawned ? "confirmed" : "ambiguous" },
      };
      let timer: ReturnType<typeof setTimeout> | undefined;
      log("begin", null);
      try {
        const value = await Promise.race([
          work,
          new Promise<never>((_, reject) => {
            timer = setTimeout(() => reject(timeoutError), Math.max(0, deadlineMs - (Date.now() - startedAt)));
          }),
        ]);
        log("end", null);
        return value;
      } catch (error) {
        if (error === timeoutError) {
          onTimeout?.();
          log("timeout", timeoutError.code);
        } else {
          log("failure", toIpcError(error).code);
        }
        throw error;
      } finally {
        clearTimeout(timer);
      }
    };
    try {
      if (!initial) throw invalidReconnect("Terminal session no longer exists");
      // Local, SSH and paired panes share this path. The spawn request carries the pane's own
      // workspace, so the backend starts the resumed agent on the host that owns that workspace
      // (the remote host for SSH and paired panes), never on this machine.
      dependencies.dispatch({ type: "SET_RECONNECT_LIFECYCLE", sessionId: localSessionId, lifecycle: "validating" });
      const affordance = getAgentReconnectAffordance(initial, dependencies.getSessions());
      const { agentType, providerSession } = affordance;
      if (!affordance.canReconnect || !agentType || !providerSession) {
        throw invalidReconnect(affordance.reason ?? "Agent session cannot reconnect");
      }
      const startup = { kind: "agentResume" as const, agentType, providerSession };
      const claim = beginConversationAttempt(startup);
      conversation = claim;

      const requestId = initial.reconnectRequestId ?? (dependencies.createRequestId ?? defaultRequestId)();
      dependencies.dispatch({ type: "SET_RECONNECT_LIFECYCLE", sessionId: localSessionId, lifecycle: "spawning", requestId });
      const spawn = dependencies.spawn ?? spawnTerminalDetailed;
      const requestSpawn = () => spawn({
        workspaceId: initial.workspaceId,
        worktree: initial.worktree,
        cwd: initial.cwd,
        clientRequestId: requestId,
        startup,
      });
      const rawSpawn = claim.closing ? claim.closing.then(requestSpawn) : Promise.resolve(requestSpawn());
      let spawnAbandoned = false;
      // A spawn that settles after the deadline never rebinds the pane.
      void rawSpawn.then((late) => {
        if (spawnAbandoned) void claim.giveUp(late.sessionId, unused);
      }, () => undefined);
      spawned = await runStage("spawn", rawSpawn, () => { spawnAbandoned = true; });
      const requireCurrentIdentity = (): TerminalSession => {
        const current = dependencies.getSessions()[localSessionId];
        const currentProviderSession = current ? extractNormalizedProviderSession(current) : null;
        if (
          !current
          || current.workspaceId !== initial.workspaceId
          || current.backendSessionId !== initial.backendSessionId
          || current.incarnation !== initial.incarnation
          || current.cwd !== initial.cwd
          || current.agentType !== initial.agentType
          || currentProviderSession?.key !== providerSession.key
          || currentProviderSession.id !== providerSession.id
          || currentProviderSession.launcher !== providerSession.launcher
          || currentProviderSession.transcriptPath !== providerSession.transcriptPath
        ) {
          throw invalidReconnect("Terminal session changed while reconnecting");
        }
        return current;
      };
      let current = requireCurrentIdentity();
      dependencies.dispatch({ type: "SET_RECONNECT_LIFECYCLE", sessionId: localSessionId, lifecycle: "binding" });
      await runStage("attach", dependencies.attach(spawned, current));
      current = requireCurrentIdentity();
      if (dependencies.persist) await runStage("persist", Promise.resolve(dependencies.persist(spawned, current)));
      current = requireCurrentIdentity();
      dependencies.dispatch({
        type: "REBIND_SESSION_BACKEND",
        sessionId: localSessionId,
        backendSessionId: spawned.sessionId,
        cwd: spawned.session.cwd ?? current.cwd,
        daemonEpoch: spawned.daemonEpoch,
        incarnation: spawned.session.incarnation ?? null,
        // The resumed agent is the same conversation: a remote backend change must keep it.
        clearAgent: false,
      });
      const bound = spawned.sessionId;
      const key = conversationKey(providerSession);
      const others = (unclaimedSessions.get(key) ?? []).filter((session) => session.backendSessionId !== bound);
      if (others.length > 0) unclaimedSessions.set(key, others);
      else unclaimedSessions.delete(key);
      void claim.finish();
      return spawned;
    } catch (error) {
      if (conversation) {
        if (spawned) void conversation.giveUp(spawned.sessionId, unused);
        await conversation.finish();
      }
      const structured = toIpcError(error);
      dependencies.dispatch({
        type: "SET_RECONNECT_LIFECYCLE",
        sessionId: localSessionId,
        lifecycle: "failed",
        error: structured,
      });
      throw structured;
    }
  })();

  inFlightReconnects.set(localSessionId, attempt);
  void attempt.finally(() => {
    if (inFlightReconnects.get(localSessionId) === attempt) inFlightReconnects.delete(localSessionId);
  }).catch(() => undefined);
  return attempt;
}

export function clearAgentReconnectInflightForTests(): void {
  inFlightReconnects.clear();
  runningAttempts.clear();
  unclaimedSessions.clear();
  closingUnclaimed.clear();
}
