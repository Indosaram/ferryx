// installed by ferryx
// managed by ferryx; reinstalling or updating the integration overwrites this file.
// FERRYX_INTEGRATION_ID=omo
// FERRYX_INTEGRATION_VERSION=1
// @ts-nocheck

import net from "node:net";

const AGENT_ID = "omo";

// omo and pi run the same senpi engine and load the same `<agentDir>/extensions`: omo's launcher
// points senpi at ~/.omo/agent, and a bare senpi given SENPI_CODING_AGENT_DIR=~/.omo/agent loads
// omo's directory too. The file's declared id therefore cannot tell them apart, so within that
// family the identity comes from the process itself. omo always launches the engine with
// `--extension <omo-ai>/plugin` (measured argv), and argv, unlike the environment, is not
// inherited by a pi started from an omo shell. Any other declared id (omp) is reported as declared.
function reportedAgentId(): string {
  if (AGENT_ID !== "omo" && AGENT_ID !== "pi") return AGENT_ID;
  const argv: string[] = typeof process !== "undefined" && Array.isArray(process.argv) ? process.argv : [];
  const execPath = typeof process !== "undefined" && typeof process.execPath === "string" ? process.execPath : "";
  const base = (value: string) => value.split(/[\\/]/).pop()?.toLowerCase() ?? "";
  const omoPlugin = argv.some((arg, index) => {
    const value = arg.startsWith("--extension=") ? arg.slice("--extension=".length) : arg;
    const flagged = value !== arg || ((argv[index - 1] === "--extension" || argv[index - 1] === "-e") && index > 0);
    return flagged && /(^|[\\/])omo-ai[\\/]plugin[\\/]?$/i.test(value);
  });
  const omoBinary = ["omo", "omo.exe"].includes(base(execPath));
  return omoPlugin || omoBinary ? "omo" : "pi";
}

const socketPath = process.env.FERRYX_AGENT_STATE_SOCKET;
const statePort = Number(process.env.FERRYX_AGENT_STATE_PORT);
const stateToken = process.env.FERRYX_AGENT_STATE_TOKEN;
const tcpEnabled = Number.isInteger(statePort) && statePort > 0 && statePort <= 65535 && !!stateToken;
const sessionId = process.env.FERRYX_SESSION_ID;

function enabled() {
  return (!!socketPath || tcpEnabled) && !!sessionId;
}

type AgentState = "idle" | "working" | "blocked";

let sendChain: Promise<void> = Promise.resolve();

// Why: the agent awaits extension handlers, so state delivery must never block a
// turn. Failures are swallowed on purpose: a missing or stalled Ferryx receiver
// must not surface as an agent-visible error.
// A context the agent retired (after a reload or a session switch) throws on every read; the
// identity then comes from the pane's environment, as when no session manager is handed over.
function providerSessionFromContext(ctx): unknown {
  try {
    return providerSessionFromLiveContext(ctx);
  } catch {
    return providerSessionFromLiveContext(undefined);
  }
}

// Whether `ctx` belongs to the interactive TUI session; a retired context answers no.
function isTuiContext(ctx): boolean {
  try {
    return ctx?.mode === "tui";
  } catch {
    return false;
  }
}

function contextIsIdle(ctx): boolean | undefined {
  try {
    return ctx?.isIdle?.();
  } catch {
    return undefined;
  }
}

function providerSessionFromLiveContext(ctx): unknown {
  const explicit = ctx?.providerSession ?? ctx?.session?.providerSession;
  if (explicit && typeof explicit === "object") return explicit;
  // The real pi runtime exposes the agent's own session identity only through
  // the session manager; ctx.providerSession exists solely in mocked shapes.
  const sessionManager = ctx?.sessionManager;
  const id = sessionManager?.getSessionId?.();
  if (typeof id !== "string" || id.length === 0) {
    // The pi runtime does not always hand the session manager to extensions, so fall back to the
    // identity the agent's own PTY carries. Without this the daemon receives no provider session
    // and every session in a workspace resolves to the same transcript.
    const envId = typeof process !== "undefined" ? process.env?.PI_SESSION_ID : undefined;
    if (typeof envId !== "string" || envId.length === 0) return undefined;
    const envFile = typeof process !== "undefined" ? process.env?.PI_SESSION_FILE : undefined;
    return {
      key: "session_id",
      id: envId,
      ...(typeof envFile === "string" && envFile.length > 0 ? { transcriptPath: envFile } : {}),
    };
  }
  const transcriptPath = sessionManager?.getSessionFile?.();
  return {
    key: "session_id",
    id,
    ...(typeof transcriptPath === "string" && transcriptPath.length > 0 ? { transcriptPath } : {}),
  };
}

function send(state: AgentState, providerSession?: unknown, detail?: string, permissions?: unknown[]): void {
  if (!enabled()) return;
  const payload = `${JSON.stringify({ type: "agentState", sessionId, state, agent: reportedAgentId(), providerSession, detail, permissions, token: tcpEnabled ? stateToken : undefined })}\n`;
  sendChain = sendChain.then(
    () =>
      new Promise<void>((resolve) => {
        let settled = false;
        const done = () => {
          if (settled) return;
          settled = true;
          socket.destroy();
          resolve();
        };
        const socket = tcpEnabled
          ? net.createConnection({ host: "127.0.0.1", port: statePort })
          : net.createConnection(socketPath as string);
        socket.setTimeout(1000);
        socket.on("connect", () => socket.write(payload, () => done()));
        socket.on("timeout", done);
        socket.on("error", done);
      }),
  );
}

export default function (pi): void {
  if (!enabled()) return;

  let agentActive = false;
  let lastState: AgentState | undefined;
  let lastProviderSession: unknown;
  let rootSession = false;

  // Questions the user must answer, keyed by request id, valued by the text to show.
  // `herdr:blocked` fires for every question, including ones the agent keeps working through,
  // so the count comes from `ask-user:asked` (which carries `waitForAnswer`) and only the
  // release comes from `herdr:blocked`, whose `active: false` is emitted for answered,
  // timed-out, and cancelled questions alike.
  const blockingQuestions = new Map<string, string | undefined>();
  const nonBlockingIds = new Set<string>();
  // Each open permission request with its full tool input: the only source an approval card is
  // built from, so it is sent whole on every report.
  const permissions = new Map<string, Record<string, unknown>>();

  function desiredState(): AgentState {
    if (blockingQuestions.size > 0) return "blocked";
    if (agentActive) return "working";
    return "idle";
  }

  function blockedDetail(): string | undefined {
    for (const label of blockingQuestions.values()) {
      if (typeof label === "string" && label.length > 0) return label;
    }
    return undefined;
  }

  function questionLabel(request: unknown): string | undefined {
    const questions = (request as { questions?: unknown } | undefined)?.questions;
    const first = Array.isArray(questions) ? questions[0] : undefined;
    const header = typeof first?.header === "string" ? first.header.trim() : "";
    const question = typeof first?.question === "string" ? first.question.trim() : "";
    if (header.length > 0 && question.length > 0) return `${header} — ${question}`;
    return question.length > 0 ? question : header.length > 0 ? header : undefined;
  }

  function publishState(force = false, ctx?: unknown): void {
    const next = desiredState();
    // Question events carry no context. The conversation they belong to is the one last reported:
    // a report that names none makes Ferryx forget it and read another transcript in the cwd.
    const providerSession = ctx === undefined && lastProviderSession ? lastProviderSession : providerSessionFromContext(ctx);
    const providerSessionId = (providerSession as { id?: string } | undefined)?.id;
    // Starting a new conversation (`/new`) leaves the activity state untouched, so a rotated
    // session id is news in its own right. Suppressing it here leaves Ferryx resuming the
    // conversation this pane opened with, whatever the rest of the pipeline does.
    const rotated = typeof providerSessionId === "string" && providerSessionId !== (lastProviderSession as { id?: string } | undefined)?.id;
    if (!force && !rotated && next === lastState) return;
    lastState = next;
    if (typeof providerSessionId === "string") lastProviderSession = providerSession;
    send(next, providerSession, blockedDetail(), [...permissions.values()]);
  }

  pi.on("session_start", (_event, ctx) => {
    // Only an interactive TUI session owns a pane Ferryx can decorate; RPC and
    // print modes are headless yet still report hasUI=true, so gate on mode.
    // A reload (`reason: "reload"`) starts this instance inside a running session: it reports
    // the state it finds at once, so the daemon never keeps a reading the retired copy left.
    if (!isTuiContext(ctx)) return;
    rootSession = true;
    agentActive = contextIsIdle(ctx) === false;
    publishState(true, ctx);
  });

  // An instance loaded after the session started (a reload whose `session_start` it did not see)
  // takes the session from the first run event of the TUI session.
  function joinsSession(ctx): boolean {
    if (rootSession) return true;
    if (!isTuiContext(ctx)) return false;
    rootSession = true;
    return true;
  }

  pi.on("agent_start", (_event, ctx) => {
    if (!joinsSession(ctx)) return;
    agentActive = true;
    publishState(false, ctx);
  });

  // An aborted turn dismisses its permission dialog without a reply.
  function dropPermissions(): void {
    for (const key of blockingQuestions.keys()) {
      if (key.startsWith("permission:")) blockingQuestions.delete(key);
    }
    permissions.clear();
  }

  // The run is over at `agent_settled`, so the agent takes typed input: idle. `isIdle()` still
  // reads false here while background work the run started (a command moved to the background,
  // a monitor) can wake the agent later; that wake starts a run of its own (`agent_start`). Gating
  // on it left a finished or stopped turn reading working until the background work ended, and
  // every message in the daemon's queue waited that long.
  pi.on("agent_settled", (_event, ctx) => {
    if (!joinsSession(ctx)) return;
    agentActive = false;
    dropPermissions();
    publishState(false, ctx);
  });

  // omp never emits `agent_settled`; its run ends with `agent_end`, whose `willContinue` says
  // whether another run follows. Only an explicit `false` settles, so a runtime that sends
  // `agent_end` without the field keeps relying on `agent_settled`. Both reaching idle is
  // harmless: publishState drops a repeated state.
  pi.on("agent_end", (event, ctx) => {
    if (!joinsSession(ctx) || event?.willContinue !== false) return;
    agentActive = false;
    dropPermissions();
    publishState(false, ctx);
  });

  // omp's tool approval dialog (`Allow tool: <name>`) waits on the user without going through the
  // question tool, so it is tracked alongside questions under its own key namespace.
  pi.on("tool_approval_requested", (event, ctx) => {
    if (!rootSession) return;
    const callId = typeof event?.toolCallId === "string" ? event.toolCallId : undefined;
    if (callId === undefined) return;
    const toolName = typeof event?.toolName === "string" ? event.toolName : undefined;
    blockingQuestions.set(`tool-approval:${callId}`, toolName ? `Allow tool: ${toolName}` : undefined);
    publishState(false, ctx);
  });

  pi.on("tool_approval_resolved", (event, ctx) => {
    if (!rootSession) return;
    const callId = typeof event?.toolCallId === "string" ? event.toolCallId : undefined;
    if (callId === undefined) return;
    if (blockingQuestions.delete(`tool-approval:${callId}`)) publishState(false, ctx);
  });

  // senpi's permission system (omo, maho) emits these instead of the omp events above. Its dialog
  // is open while the agent loop still counts as running, so without them the pane reads working.
  pi.events?.on?.("permission_asked", (data) => {
    if (!rootSession) return;
    const request = data as
      | { id?: unknown; sessionID?: unknown; permission?: unknown; metadata?: { command?: unknown; filepath?: unknown; toolName?: unknown } }
      | undefined;
    if (typeof request?.id !== "string") return;
    const permission = typeof request.permission === "string" ? request.permission : "tool";
    const subject = request.metadata?.command ?? request.metadata?.filepath;
    blockingQuestions.set(
      `permission:${request.id}`,
      typeof subject === "string" ? `Allow ${permission}: ${subject}` : `Allow ${permission}`,
    );
    permissions.set(request.id, {
      id: request.id,
      sessionId: typeof request.sessionID === "string" ? request.sessionID : "",
      permission,
      tool: typeof request.metadata?.toolName === "string" ? request.metadata.toolName : permission,
      input: request.metadata ?? {},
    });
    // A second request changes no state, but the card must stop being answerable.
    publishState(true);
  });

  pi.events?.on?.("permission_replied", (data) => {
    if (!rootSession) return;
    const id = (data as { requestID?: unknown } | undefined)?.requestID;
    if (typeof id !== "string") return;
    permissions.delete(id);
    if (blockingQuestions.delete(`permission:${id}`)) publishState(true);
  });

  pi.events?.on?.("ask-user:asked", (data) => {
    if (!rootSession) return;
    const request = (data as { request?: { requestId?: unknown; waitForAnswer?: unknown } } | undefined)?.request;
    const id = typeof request?.requestId === "string" ? request.requestId : undefined;
    if (id === undefined) return;
    // `waitForAnswer: false` means the question stays open while the agent keeps working, so it
    // is not a request for the user to act now.
    if (request?.waitForAnswer === false) {
      nonBlockingIds.add(id);
      return;
    }
    blockingQuestions.set(id, questionLabel(request));
    publishState();
  });

  pi.events?.on?.("herdr:blocked", (data) => {
    if (!rootSession) return;
    const payload = data as { active?: unknown; id?: unknown; label?: unknown } | undefined;
    const id = typeof payload?.id === "string" ? payload.id : undefined;
    if (id === undefined) return;
    if (payload?.active) {
      if (nonBlockingIds.has(id) || blockingQuestions.has(id)) return;
      // Host dialogs raise this without going through the question tool, so it is the only signal.
      blockingQuestions.set(id, typeof payload.label === "string" ? payload.label : undefined);
      publishState();
      return;
    }
    const wasBlocking = blockingQuestions.delete(id);
    nonBlockingIds.delete(id);
    if (wasBlocking) publishState();
  });
}
