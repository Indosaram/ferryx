/**
 * Chat launch wire contracts and per-agent launch capabilities for `sessionAgentLaunchV1`.
 * Every agent in `LAUNCHABLE_CHAT_AGENTS` reports an explicit `idle` state in
 * `crates/ferryx-agent-detect/src/manifests/*.toml` (`droid` is excluded: no idle rule), and
 * option tables strictly mirror confirmed CLI flags so the host never refuses with
 * `AGENT_LAUNCH_UNSUPPORTED`.
 */

export const SESSION_AGENT_LAUNCH_CAPABILITY = "sessionAgentLaunchV1";
/** Capability of a host that takes `opener` with a new session; an older one refuses the key. */
const SESSION_OPENER_CAPABILITY = "sessionOpenerV1";

/** Tells a host that a phone opens this session, so that its desktops give it a tab at once. */
export function phoneOpener(capabilities: readonly string[] | undefined): { opener?: "viewer" } {
  return capabilities?.includes(SESSION_OPENER_CAPABILITY) ? { opener: "viewer" } : {};
}

export type ChatPermissionMode = "supervised" | "auto-accept-edits" | "auto" | "full-access";

export const CHAT_PERMISSION_MODES: readonly ChatPermissionMode[] = [
  "supervised",
  "auto-accept-edits",
  "auto",
  "full-access",
];

export function isChatPermissionMode(value: unknown): value is ChatPermissionMode {
  return CHAT_PERMISSION_MODES.some((mode) => mode === value);
}

export interface ChatModelInfo {
  readonly id: string;
  readonly label: string;
  readonly efforts: readonly string[];
}

export interface SessionAgentLaunchStartup {
  readonly kind: "agentLaunch";
  readonly agentType: string;
  readonly model?: string | null;
  readonly effort?: string | null;
  readonly permissionMode?: ChatPermissionMode | null;
}

export type SessionCreateStartup =
  | { readonly kind: "shell" }
  | SessionAgentLaunchStartup;

export type ChatLaunchHarnessId =
  | "omo"
  | "maho"
  | "claude"
  | "codex"
  | "opencode"
  | "cline"
  | "antigravity"
  | "cursor"
  | "copilot"
  | "kimi";

export type BareLaunchableChatAgentId =
  | "aider"
  | "crush"
  | "gjc"
  | "grok"
  | "omp"
  | "pi";

export type LaunchableChatAgentId = ChatLaunchHarnessId | BareLaunchableChatAgentId;

export interface ChatAgentLaunchCapabilities<Id extends LaunchableChatAgentId = LaunchableChatAgentId> {
  readonly id: Id;
  readonly label: string;
  readonly explicitIdle: true;
  readonly supportsModel: boolean;
  readonly supportedEfforts: readonly string[];
  readonly supportedPermissionModes: readonly ChatPermissionMode[];
}

const AGENT_ID_ALIASES: Readonly<Record<string, string>> = {
  mhc: "maho",
  "omo-agent": "omo",
  "claude-code": "claude",
  "codex-cli": "codex",
  "open-code": "opencode",
  agy: "antigravity",
  "antigravity-cli": "antigravity",
  "cursor-agent": "cursor",
  "github-copilot": "copilot",
  ghcs: "copilot",
  "kimi-code": "kimi",
  "aider-chat": "aider",
  "charm-crush": "crush",
  gajaessi: "gjc",
  gajae: "gjc",
  "grok-build": "grok",
  "oh-my-pi": "omp",
  senpi: "pi",
};

export function normalizeLaunchAgentId(agentType: string | null | undefined): string {
  const norm = (agentType ?? "").trim().toLowerCase();
  if (!norm) return "";
  return AGENT_ID_ALIASES[norm] ?? norm;
}

export const CHAT_LAUNCH_HARNESS_SPECS: readonly ChatAgentLaunchCapabilities<ChatLaunchHarnessId>[] = [
  {
    id: "omo",
    label: "OmO",
    explicitIdle: true,
    supportsModel: true,
    supportedEfforts: ["off", "minimal", "low", "medium", "high", "xhigh", "max"],
    supportedPermissionModes: [],
  },
  {
    id: "maho",
    label: "mhc",
    explicitIdle: true,
    supportsModel: true,
    supportedEfforts: ["off", "minimal", "low", "medium", "high", "xhigh", "max"],
    supportedPermissionModes: [],
  },
  {
    id: "claude",
    label: "Claude",
    explicitIdle: true,
    supportsModel: true,
    supportedEfforts: ["low", "medium", "high", "xhigh", "max"],
    supportedPermissionModes: ["supervised", "auto-accept-edits", "auto", "full-access"],
  },
  {
    id: "codex",
    label: "Codex",
    explicitIdle: true,
    supportsModel: true,
    supportedEfforts: ["low", "medium", "high", "xhigh"],
    supportedPermissionModes: ["supervised", "full-access"],
  },
  {
    id: "opencode",
    label: "OpenCode",
    explicitIdle: true,
    supportsModel: true,
    supportedEfforts: [],
    supportedPermissionModes: ["supervised", "full-access"],
  },
  {
    id: "cline",
    label: "Cline",
    explicitIdle: true,
    supportsModel: true,
    supportedEfforts: ["none", "low", "medium", "high", "xhigh"],
    supportedPermissionModes: ["supervised", "full-access"],
  },
  {
    id: "antigravity",
    label: "Antigravity",
    explicitIdle: true,
    supportsModel: true,
    supportedEfforts: ["none", "low", "medium", "high", "xhigh", "max"],
    supportedPermissionModes: ["supervised", "auto-accept-edits", "auto", "full-access"],
  },
  {
    id: "cursor",
    label: "Cursor",
    explicitIdle: true,
    supportsModel: true,
    supportedEfforts: [],
    supportedPermissionModes: ["supervised", "full-access"],
  },
  {
    id: "copilot",
    label: "Copilot",
    explicitIdle: true,
    supportsModel: true,
    supportedEfforts: [],
    supportedPermissionModes: [],
  },
  {
    id: "kimi",
    label: "Kimi",
    explicitIdle: true,
    supportsModel: true,
    supportedEfforts: [],
    supportedPermissionModes: ["supervised", "full-access"],
  },
];

const BARE_LAUNCHABLE_CHAT_SPECS: readonly ChatAgentLaunchCapabilities[] = [
  { id: "aider", label: "Aider", explicitIdle: true, supportsModel: false, supportedEfforts: [], supportedPermissionModes: [] },
  { id: "crush", label: "Crush", explicitIdle: true, supportsModel: false, supportedEfforts: [], supportedPermissionModes: [] },
  { id: "gjc", label: "GJC", explicitIdle: true, supportsModel: false, supportedEfforts: [], supportedPermissionModes: [] },
  { id: "grok", label: "Grok", explicitIdle: true, supportsModel: false, supportedEfforts: [], supportedPermissionModes: [] },
  { id: "omp", label: "omp", explicitIdle: true, supportsModel: false, supportedEfforts: [], supportedPermissionModes: [] },
  { id: "pi", label: "pi", explicitIdle: true, supportsModel: false, supportedEfforts: [], supportedPermissionModes: [] },
];

export const CHAT_AGENT_LAUNCH_CAPABILITIES: Readonly<Record<LaunchableChatAgentId, ChatAgentLaunchCapabilities>> =
  Object.fromEntries(
    [...CHAT_LAUNCH_HARNESS_SPECS, ...BARE_LAUNCHABLE_CHAT_SPECS].map((spec) => [spec.id, spec]),
  ) as Readonly<Record<LaunchableChatAgentId, ChatAgentLaunchCapabilities>>;

export const LAUNCHABLE_CHAT_AGENTS: ReadonlySet<string> = new Set(
  Object.keys(CHAT_AGENT_LAUNCH_CAPABILITIES),
);

export const LAUNCHABLE_CHAT_HARNESSES: ReadonlySet<string> = new Set(
  CHAT_LAUNCH_HARNESS_SPECS.map((spec) => spec.id),
);

export function getChatAgentLaunchCapabilities(
  agentType: string | null | undefined,
): ChatAgentLaunchCapabilities | null {
  const normalized = normalizeLaunchAgentId(agentType);
  if (!normalized || !Object.prototype.hasOwnProperty.call(CHAT_AGENT_LAUNCH_CAPABILITIES, normalized)) {
    return null;
  }
  return CHAT_AGENT_LAUNCH_CAPABILITIES[normalized as LaunchableChatAgentId];
}

export function isLaunchableChatAgent(agentType: string | null | undefined): boolean {
  return getChatAgentLaunchCapabilities(agentType) !== null;
}

export function supportedLaunchPermissionModes(
  agentType: string | null | undefined,
): readonly ChatPermissionMode[] {
  return getChatAgentLaunchCapabilities(agentType)?.supportedPermissionModes ?? [];
}

export function supportsLaunchEffort(agentType: string | null | undefined): boolean {
  return (getChatAgentLaunchCapabilities(agentType)?.supportedEfforts.length ?? 0) > 0;
}

export function supportsLaunchModel(agentType: string | null | undefined): boolean {
  return getChatAgentLaunchCapabilities(agentType)?.supportsModel === true;
}

export function resolveLaunchEffort(
  agentType: string | null | undefined,
  effort: string | null | undefined,
): string | null {
  const spec = getChatAgentLaunchCapabilities(agentType);
  if (!spec || spec.supportedEfforts.length === 0) return null;
  const normalized = (effort ?? "").trim().toLowerCase();
  if (!normalized || normalized === "standard") return null;
  if (spec.supportedEfforts.includes(normalized)) return normalized;
  if (normalized === "max" && spec.supportedEfforts.includes("xhigh")) return "xhigh";
  return null;
}

/**
 * The mode a launch applies: the requested one, or `supervised` for an agent that does not offer
 * it. The host adds approval flags only for a mode it receives, so the sheet shows this same value.
 */
export function resolveLaunchPermissionMode(
  agentType: string | null | undefined,
  permissionMode: ChatPermissionMode | null | undefined,
): ChatPermissionMode | null {
  if (!permissionMode) return null;
  const supported = supportedLaunchPermissionModes(agentType);
  if (supported.includes(permissionMode)) return permissionMode;
  return supported.includes("supervised") ? "supervised" : null;
}

const MAX_LAUNCH_MODEL_BYTES = 256;
const SAFE_LAUNCH_MODEL_RE = /^[A-Za-z0-9._/:@+,=[\]-]+$/;

export function resolveLaunchModel(
  agentType: string | null | undefined,
  model: string | null | undefined,
): string | null {
  const spec = getChatAgentLaunchCapabilities(agentType);
  if (!spec || !spec.supportsModel) return null;
  const trimmed = (model ?? "").trim();
  if (!trimmed || trimmed.length > MAX_LAUNCH_MODEL_BYTES) return null;
  if (trimmed.startsWith("-") || trimmed.includes("..")) return null;
  if (!SAFE_LAUNCH_MODEL_RE.test(trimmed)) return null;
  return trimmed;
}

export function buildSessionAgentLaunchStartup(input: {
  readonly agentType: string;
  readonly model?: string | null;
  readonly effort?: string | null;
  readonly permissionMode?: ChatPermissionMode | null;
}): SessionAgentLaunchStartup | null {
  const spec = getChatAgentLaunchCapabilities(input.agentType);
  if (!spec) return null;
  const resolvedModel = resolveLaunchModel(spec.id, input.model);
  const resolvedEffort = resolveLaunchEffort(spec.id, input.effort);
  const resolvedPermissionMode = resolveLaunchPermissionMode(spec.id, input.permissionMode);
  return {
    kind: "agentLaunch",
    agentType: spec.id,
    ...(resolvedModel ? { model: resolvedModel } : {}),
    ...(resolvedEffort ? { effort: resolvedEffort } : {}),
    ...(resolvedPermissionMode ? { permissionMode: resolvedPermissionMode } : {}),
  };
}
