import type { AgentContinueMode, AgentContinueStartup } from "./tauri";
import type { AgentProviderSession, AgentProviderSessionKey } from "./types";
export type ResumeCapability = "uuid" | "positional-index" | "chat-id" | "none";

export type AgentSessionRef = {
  readonly agentType: string;
  readonly providerSession?: AgentProviderSession | null;
  /** @deprecated Legacy fallback only */
  readonly sessionId?: string | null;
};

export const PROVIDER_SESSION_ID_MAX_LENGTH = 512;
export const PROVIDER_TRANSCRIPT_PATH_MAX_LENGTH = 4096;

export const RESUMABLE_TUI_AGENTS = [
  "claude", "codex", "antigravity", "opencode", "pi", "prime-agent",
  "mimo-code", "droid", "grok", "devin", "omp", "omo", "kimi", "gjc",
  "copilot", "cursor", "cursor-agent", "cline", "crush", "maho",
] as const;

export type ResumableTuiAgent = (typeof RESUMABLE_TUI_AGENTS)[number];

/// Agents a paired host may spawn a resume of, mirroring the host's own admission.
///
/// A host publishes only families it can discover, and refuses a spawn for one whose store cannot
/// prove the session belongs to the target cwd. A paired restart closes the live backend before it
/// spawns, so offering a resume this host would refuse destroys the conversation it meant to keep.
/// This is the Rust `MACHINE_RESUME_AGENTS` minus `MACHINE_RESUME_NO_CWD_PROOF` in
/// `src-tauri/src/terminal/resume_cwd.rs`, pinned by test. Not every resumable family is here:
/// antigravity, opencode and pi resume locally and over SSH, but their discovery falls back to
/// newest-transcript guessing, so no host admits them. SSH never consults this list: it forwards
/// the argv plan built from the same family table as a local resume.
export const MACHINE_SPAWN_ADMITTED_AGENTS = [
  "omo", "maho", "claude", "codex", "cursor", "cursor-agent", "kimi", "gjc", "omp", "grok",
  "droid", "cline", "crush",
] as const;

type ResumeArgvBuilder = {
  readonly key: AgentProviderSessionKey;
  readonly binary: string;
  readonly args: (id: string, s: AgentProviderSession, ompPath?: string) => string[];
};

/// Which launcher binary may carry a resume for an agent. `omo` and `maho` are separate agents
/// reading separate stores, but the native `mhc` binary is the launcher for both: a pre-split
/// `omo` pane resumes through it, and a corrected `maho` pane names it as its own launcher.
/// Only the single launcher the wire can carry today is listed; a second one would have to
/// derive both the normalization and this validation from one definition.
const LAUNCHER_PAIRS: Readonly<Record<string, readonly string[]>> = { omo: ["mhc"], maho: ["mhc"] };

const RESUME_BUILDERS: Readonly<Record<string, ResumeArgvBuilder>> = {
  claude: { key: "session_id", binary: "claude", args: (id) => ["--resume", id] },
  codex: { key: "session_id", binary: "codex", args: (id) => ["resume", id] },
  antigravity: { key: "session_id", binary: "agy", args: (id) => ["--conversation", id] },
  opencode: { key: "session_id", binary: "opencode", args: (id) => ["--session", id] },
  pi: { key: "session_id", binary: "pi", args: (_id, s) => (s.transcriptPath ? ["--session", s.transcriptPath] : []) },
  "prime-agent": { key: "session_id", binary: "prime-agent", args: (_id, s) => (s.transcriptPath ? ["--resume", s.transcriptPath] : []) },
  "mimo-code": { key: "session_id", binary: "mimo", args: (id) => ["--session", id] },
  droid: { key: "session_id", binary: "droid", args: (id) => ["--resume", id] },
  grok: { key: "session_id", binary: "grok", args: (id) => ["--resume", id] },
  devin: { key: "session_id", binary: "devin", args: (id) => ["--resume", id] },
  omp: { key: "session_id", binary: "omp", args: (id, _s, p) => ["--resume", p?.trim() || id] },
  omo: { key: "session_id", binary: "omo", args: (id) => ["--session", id] },
  // maho code is its own agent: the native mhc binary owns its conversations
  // (~/.maho/agent/sessions), so a resume spawns mhc rather than omo.
  maho: { key: "session_id", binary: "mhc", args: (id) => ["--session", id] },
  kimi: { key: "session_id", binary: "kimi", args: (id) => ["--session", id] },
  gjc: { key: "session_id", binary: "gjc", args: (id) => ["--resume", id] },
  copilot: { key: "session_id", binary: "copilot", args: (id) => ["--resume", id] },
  cursor: { key: "session_id", binary: "cursor-agent", args: (id) => ["--resume", id] },
  "cursor-agent": { key: "session_id", binary: "cursor-agent", args: (id) => ["--resume", id] },
  cline: { key: "session_id", binary: "cline", args: (id) => ["--id", id] },
  crush: { key: "session_id", binary: "crush", args: (id) => ["--session", id] },
};

export function providerSessionKeyForAgent(agentType: string): AgentProviderSessionKey | null {
  return RESUME_BUILDERS[agentType.trim().toLowerCase()]?.key ?? null;
}
export const AUTHORITATIVE_RECONNECT_AGENTS = [
  "claude",
  "codex",
  "copilot",
  "cursor",
  "cursor-agent",
  "kimi",
  "omo",
  "maho",
  "gjc",
  "antigravity",
  "opencode",
  "pi",
  "omp",
  "grok",
  "droid",
  "cline",
  "crush",
] as const;

export function canCaptureAuthoritativeProviderSession(agentType: string): boolean {
  return (AUTHORITATIVE_RECONNECT_AGENTS as readonly string[]).includes(agentType.trim().toLowerCase());
}

export function hasUnsafeProviderSessionIdChars(value: string): boolean {
  for (let i = 0; i < value.length; i += 1) {
    const code = value.charCodeAt(i);
    if (code <= 0x1f || code === 0x7f) return true;
  }
  return false;
}

export function normalizeSessionId(value: unknown): string | null {
  if (typeof value !== "string") return null;
  const trimmed = value.trim();
  if (
    trimmed.length === 0 ||
    trimmed.length > PROVIDER_SESSION_ID_MAX_LENGTH ||
    trimmed.startsWith("-") ||
    trimmed.toLowerCase() === "latest" ||
    hasUnsafeProviderSessionIdChars(trimmed)
  ) {
    return null;
  }
  return trimmed;
}

function readSessionId(record: Record<string, unknown>, keys: readonly string[]): string | null {
  for (const key of keys) {
    const normalized = normalizeSessionId(record[key]);
    if (normalized) return normalized;
  }
  return null;
}

function readTranscriptPath(record: Record<string, unknown>, keys: readonly string[]): string | undefined {
  for (const key of keys) {
    const raw = record[key];
    if (typeof raw !== "string") continue;
    const trimmed = raw.trim();
    if (
      trimmed.length > 0
      && trimmed.length <= PROVIDER_TRANSCRIPT_PATH_MAX_LENGTH
      && !trimmed.startsWith("-")
      && !hasUnsafeProviderSessionIdChars(trimmed)
      && (/^\//.test(trimmed) || /^[A-Za-z]:[\\/]/.test(trimmed) || /^\\\\[^\\]/.test(trimmed))
    ) return trimmed;
  }
  return undefined;
}

export function normalizeAgentProviderSession(raw: unknown): AgentProviderSession | null {
  if (typeof raw !== "object" || raw === null) return null;
  const record = raw as Record<string, unknown>;
  const key = record.key;
  if (key !== "session_id" && key !== "conversation_id") return null;
  const id = normalizeSessionId(record.id);
  if (!id) return null;
  const launcher = record.launcher;
  if (launcher !== undefined && launcher !== null && launcher !== "mhc") return null;
  const transcriptPath = readTranscriptPath(record, ["transcriptPath", "transcript_path"]);
  return { key, id, ...(transcriptPath ? { transcriptPath } : {}), ...(launcher ? { launcher } : {}) };
}

export function agentProviderSessionsEqual(
  agent: string,
  left?: AgentProviderSession | null,
  right?: AgentProviderSession | null,
): boolean {
  if (left === undefined || left === null || right === undefined || right === null) {
    return left === right;
  }
  const samePath = agent !== "pi" && agent !== "prime-agent" ? true : left.transcriptPath === right.transcriptPath;
  return left.key === right.key && left.id === right.id && samePath;
}

function normalizeAgentType(agentType?: string | null): string {
  return agentType ? agentType.trim().toLowerCase() : "";
}

/// True when an incoming report corrects a pane's identity from `omo` to `maho`.
///
/// The two are separate agents with separate stores, and a reloaded pane is the shape that
/// produces the mistake: the pane was typed `omo` before the split, and the report now carries
/// the derived `maho` with the `mhc` launcher that owns the conversation. `next` is the incoming
/// *resolved* identity, never the latched one, so a stale identity cannot re-certify itself, and
/// the launcher witness has to ride the same report, so the correction cannot outlive its
/// generation.
///
/// The reverse direction is deliberately absent: `maho` -> `omo` is a downgrade nothing derives.
export function isIdentityCorrection(
  previous: string | null,
  next: string | null,
  provider: AgentProviderSession | null | undefined,
): boolean {
  return normalizeAgentType(previous) === "omo"
    && normalizeAgentType(next) === "maho"
    && provider?.launcher === "mhc";
}

/// The agent family a name belongs to for identity tracking. `omo` and `maho` share the `mhc`
/// launcher (their relabel is `isIdentityCorrection`'s job), and cursor's launcher is reported as
/// `cursor-agent` or `agent`.
function agentFamily(agentType: string | null | undefined): string {
  const normalized = normalizeAgentType(agentType);
  if (normalized === "omo" || normalized === "maho") return "mhc";
  if (normalized === "cursor-agent" || normalized === "agent") return "cursor";
  return normalized;
}

/// True when a process-proven identity names a different agent than the one the pane latched.
///
/// A pane is not bound to its first agent: `claude` can quit and `codex` start in it. Only the
/// daemon's settled identity (`authoritativeIdentity`) is trusted to say so (the caller checks),
/// and a change inside one family is not a replacement.
export function isAgentReplacement(previous: string | null, next: string | null): boolean {
  const nextFamily = agentFamily(next);
  if (!nextFamily) return false;
  const previousFamily = agentFamily(previous);
  return previousFamily !== "" && previousFamily !== nextFamily;
}

/// Engines report their own name, not the agent running on top of them (mirrors
/// `agent_detect::is_engine_owned_identity` in the backend).
export function isEngineAgentType(agentType: string | null | undefined): boolean {
  const normalized = normalizeAgentType(agentType);
  return normalized === "omo" || normalized === "pi" || normalized === "ferryx-extension";
}

export function isResumableTuiAgent(value: unknown): value is ResumableTuiAgent {
  return typeof value === "string" && normalizeAgentType(value) in RESUME_BUILDERS;
}

export function agentResumeCapability(agentType: string): ResumeCapability {
  return isResumableTuiAgent(agentType) ? "uuid" : "none";
}

export function canResumeAgent(agentType: string): boolean {
  return isResumableTuiAgent(agentType);
}

export function extractAgentProviderSession(
  source: string,
  payload: Record<string, unknown>,
): AgentProviderSession | null {
  const norm = normalizeAgentType(source);
  if (norm === "pi" || norm === "prime-agent") {
    const id = readSessionId(payload, ["session_id"]);
    const transcriptPath = readTranscriptPath(payload, ["session_file", "transcript_path", "transcriptPath"]);
    return id && transcriptPath ? { key: "session_id", id, transcriptPath } : null;
  }
  if (norm in RESUME_BUILDERS) {
    const id = readSessionId(payload, ["session_id", "sessionId", "sessionID"]);
    if (!id) return null;
    const transcriptPath = readTranscriptPath(payload, ["transcript_path", "transcriptPath"]);
    return transcriptPath ? { key: "session_id", id, transcriptPath } : { key: "session_id", id };
  }
  return null;
}

/// Reconciles a stale persisted `agent` against an authoritative transcript directory (mirrors
/// `reconcile_resume_agent` in `src-tauri/src/terminal/shell.rs`) so panes whose agent switched
/// between Claude and native `mhc` still resume cleanly without weakening launcher checks when
/// transcript provenance is absent or points elsewhere. An `mhc` launcher on an `.omo` store
/// transcript names `maho`: `mhc` is maho's launcher and omo never had one (the same witness
/// `migrateOmoLaunchedByMhc` and `isIdentityCorrection` settle on), so resolving to `omo` would
/// undo the restore-time correction on every reconnect.
export function reconcileResumeAgentType(
  agent: string,
  providerSession?: AgentProviderSession | null,
): string {
  const normAgent = normalizeAgentType(agent);
  const rawTranscript = providerSession?.transcriptPath;
  if (!rawTranscript) return normAgent;
  const normalizedPath = rawTranscript.replaceAll("\\", "/");
  if (providerSession.launcher === "mhc" && normalizedPath.includes("/.omo/agent/sessions/")) {
    return "maho";
  }
  if (!providerSession.launcher && (normAgent === "omo" || normAgent === "maho") && normalizedPath.includes("/.claude/projects/")) {
    return "claude";
  }
  return normAgent;
}

export function getAgentResumeArgv(
  agent: string,
  providerSession: AgentProviderSession,
  ompResumeFilePath?: string,
): string[] | null {
  const normSession = normalizeAgentProviderSession(providerSession);
  if (!normSession) return null;
  const normAgent = reconcileResumeAgentType(agent, normSession);
  const builder = RESUME_BUILDERS[normAgent];
  if (!builder || builder.key !== normSession.key) return null;
  if (normSession.launcher && !(LAUNCHER_PAIRS[normAgent] ?? []).includes(normSession.launcher)) return null;
  const args = builder.args(normSession.id, normSession, ompResumeFilePath);
  return args.length > 0 ? [normSession.launcher ?? builder.binary, ...args] : null;
}

export function buildResumeArgv(ref: AgentSessionRef): string[] | null {
  if (!ref) return null;
  const normAgent = normalizeAgentType(ref.agentType);
  if (!normAgent) return null;

  let session = ref.providerSession ? normalizeAgentProviderSession(ref.providerSession) : null;
  if (!ref.providerSession && typeof ref.sessionId === "string") {
    session = normalizeAgentProviderSession({ key: "session_id", id: ref.sessionId });
  }
  if (!session) return null;

  const argv = getAgentResumeArgv(normAgent, session);
  if (!argv) return null;

  return argv;
}

const FORK_VERIFIED_AGENTS = ["claude", "codex"] as const;

/**
 * Modes the owning host will build itself. Claude and Codex are fork+resume.
 * Every other verified resume builder is resume-only; fork stays hidden.
 * This does not build argv and it does not stop a source pane.
 */
export function verifiedContinuationModes(agentType: string): readonly AgentContinueMode[] {
  const norm = normalizeAgentType(agentType);
  const modes: AgentContinueMode[] = [];
  if ((FORK_VERIFIED_AGENTS as readonly string[]).includes(norm)) modes.push("fork");
  if (norm in RESUME_BUILDERS) modes.push("resume");
  return modes;
}

/** Startup DTO for a verified mode. Null when the provider or provenance cannot support it. */
export function buildAgentContinueStartup(
  agentType: string,
  providerSession: AgentProviderSession,
  mode: AgentContinueMode,
): AgentContinueStartup | null {
  if (!verifiedContinuationModes(agentType).includes(mode)) return null;
  const session = normalizeAgentProviderSession(providerSession);
  if (!session) return null;
  if (mode === "resume" && !getAgentResumeArgv(agentType, session)) return null;
  return {
    kind: "agentContinue",
    agentType: normalizeAgentType(agentType),
    providerSession: session,
    mode,
  };
}

const continuationUnknownHolds = new Set<string>();

export function continuationRequestKey(startup: AgentContinueStartup): string {
  return `${startup.mode}\0${startup.agentType}\0${startup.providerSession.key}\0${startup.providerSession.id}`;
}

export function holdContinuationUnknown(startup: AgentContinueStartup): void {
  continuationUnknownHolds.add(continuationRequestKey(startup));
}

export function continuationUnknownHeld(startup: AgentContinueStartup): boolean {
  return continuationUnknownHolds.has(continuationRequestKey(startup));
}

/** An unknown create is not a settled rejection. Callers must not replay it. */
export function continuationOutcomeUnknown(error: unknown): boolean {
  if (!error || typeof error !== "object") return true;
  const code = (error as { code?: unknown }).code;
  if (code === undefined || code === "UNKNOWN" || code === "OPERATION_OUTCOME_UNKNOWN") return true;
  const delivery = (error as { details?: { delivery?: unknown } }).details?.delivery;
  return delivery === "ambiguous";
}
