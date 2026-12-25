import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";

/** Emitted by the backend whenever the pending approval list changes. */
export const BROWSER_AGENT_APPROVALS_EVENT = "browser_agent_approvals_changed";

/** Emitted when an agent hands a tab to the human with an optional reason. */
export const BROWSER_AGENT_HELP_REQUESTED_EVENT = "browser-agent:help-requested";

/** Payload of {@link BROWSER_AGENT_HELP_REQUESTED_EVENT}. */
export type HandoffRequestPayload = {
  browserId: string;
  reason?: string | null;
  /**
   * The backend's id for this one handoff, when it sends one. The help bar addresses Complete /
   * Cancel by it so two handoffs on two tabs can never be answered by the wrong button; a host
   * that does not send one leaves the bar addressing the request by its tab id.
   */
  requestId?: string | null;
};

export type GrantScope = "read" | "interact" | "eval";

/**
 * How wide a grant is: one exact origin, a domain with every subdomain (`https://*.example.com:443`),
 * or every website (`*`). Backend `GrantBreadth`; older backends omit it, which means exact.
 */
export type GrantBreadth = "exact" | "domain" | "allSites";

/** One pending consent request (backend `PendingApproval`, kind flattened in). */
export type BrowserAgentApproval =
  | { id: string; kind: "pairController"; controller: string; label: string; expiresInMs: number }
  | {
      id: string;
      kind: "originGrant";
      controller: string;
      /** Canonical target: an exact origin, `https://*.<domain>:<port>` or `*`. */
      origin: string;
      breadth?: GrantBreadth;
      scopes: GrantScope[];
      expiresInMs: number;
    }
  | { id: string; kind: "fileCapability"; controller: string; tool: string; path: string; expiresInMs: number }
  | { id: string; kind: "nativeCapability"; controller: string; tool: string; expiresInMs: number };

/** `scopes` holds every scope on the origin; `persistentScopes` the ones kept across restarts. */
export type BrowserAgentGrant = {
  /** Canonical target; pass it back unchanged to revoke the grant. */
  origin: string;
  breadth?: GrantBreadth;
  scopes: GrantScope[];
  persistent: boolean;
  persistentScopes?: GrantScope[];
};

export type BrowserAgentController = {
  id: string;
  label: string;
  revoked: boolean;
  grants: BrowserAgentGrant[];
  /** A process of the controller (`ferryx browser mcp|pipe|repl`) is connected to the app now.
   * Absent from an older app, which is read as not live. */
  live?: boolean;
};

/** A tab a controller is acting on now: its live lease, which lapses shortly after its last act. */
export type BrowserAgentLease = {
  browserId: string;
  controllerId: string;
  expiresInMs: number;
};

export type BrowserAgentSettings = { requirePairing: boolean };

export type BrowserAgentOverview = {
  settings: BrowserAgentSettings;
  pending: BrowserAgentApproval[];
  controllers: BrowserAgentController[];
  /** Absent from an older app. */
  leases?: BrowserAgentLease[];
};

/** A controller that can act now: paired, not revoked, and with a process connected. */
export function isLiveBrowserAgentController(controller: BrowserAgentController): boolean {
  return !controller.revoked && controller.live === true;
}

/** `approveForSession` is accepted only for native capabilities (focus, tab activate) and lasts
 * until the controller is revoked or pairs again. */
export type ApprovalResolution = "approveOnce" | "approvePersistent" | "approveForSession" | "deny";

export function getBrowserAgentOverview(): Promise<BrowserAgentOverview> {
  return invoke<BrowserAgentOverview>("cmd_browser_agent_overview");
}

/** The backend's answer to an approval that is no longer open (expired, answered elsewhere). */
export const BROWSER_APPROVAL_CLOSED = "BROWSER_APPROVAL_CLOSED";

/**
 * Answers a pending approval. One that is no longer open needs no answer: its requester was
 * already told it expired, so the call settles like an answer and the caller's card closes
 * instead of keeping Approve and Deny that can only fail.
 */
export async function resolveBrowserAgentApproval(approvalId: string, resolution: ApprovalResolution): Promise<void> {
  try {
    await invoke("cmd_browser_agent_resolve", { approvalId, resolution });
  } catch (failure) {
    if (isApprovalClosed(failure)) return;
    throw failure;
  }
}

function isApprovalClosed(failure: unknown): boolean {
  return typeof failure === "object" && failure !== null && (failure as { code?: unknown }).code === BROWSER_APPROVAL_CLOSED;
}

/** Revokes one origin grant, or the whole controller when `origin` is omitted. */
export function revokeBrowserAgent(controllerId: string, origin?: string): Promise<boolean> {
  return invoke<boolean>("cmd_browser_agent_revoke", { controllerId, origin: origin ?? null });
}

export function setBrowserAgentSettings(settings: BrowserAgentSettings): Promise<void> {
  return invoke("cmd_browser_agent_set_settings", { settings });
}

/**
 * Takes a tab back from agents (`reclaim: true`, the lease ends) or hands it back
 * (`false`). Neither closes nor reloads the page.
 */
export function reclaimBrowserAgent(browserId: string, reclaim: boolean): Promise<void> {
  return invoke("cmd_browser_agent_reclaim", { browserId, reclaim });
}

/** What `cmd_browser_agent_attach` answers: the controller paired for an agent about to spawn. */
export type BrowserAgentAttachReply = {
  controllerId: string;
  label: string;
  /** The exact origin the grant card asks for; null for a page no grant can name. */
  origin: string | null;
  approvalId: string | null;
};

/**
 * "Attach agent to this tab": pairs a controller on this click (no pairing card), stores its
 * credential for `--controller <id>`, hands it the tab's lease and opens the origin grant card.
 */
export function attachBrowserAgentController(browserId: string, label: string): Promise<BrowserAgentAttachReply> {
  return invoke<BrowserAgentAttachReply>("cmd_browser_agent_attach", { browserId, label });
}

/** A bounded (16 KiB), redacted page extract read host-side through the text observe. */
export type BrowserPageContext = {
  browserId: string;
  url: string;
  title: string;
  selection: string | null;
  text: string;
  truncated: boolean;
};

/**
 * Reads a tab's page context. A private tab is refused (`PERMISSION_DENIED`, details
 * `{ reason: "privateTab" }`) unless `allowPrivate` records the user's explicit ask.
 */
export function getBrowserPageContext(browserId: string, allowPrivate = false): Promise<BrowserPageContext> {
  return invoke<BrowserPageContext>("cmd_browser_page_context", { browserId, allowPrivate });
}

export function onBrowserAgentHelpRequest(listener: (request: HandoffRequestPayload) => void): Promise<UnlistenFn> {
  return listen<HandoffRequestPayload>(BROWSER_AGENT_HELP_REQUESTED_EVENT, (event) => listener(event.payload));
}

export function onBrowserAgentApprovals(listener: (pending: BrowserAgentApproval[]) => void): Promise<UnlistenFn> {
  return listen<BrowserAgentApproval[]>(BROWSER_AGENT_APPROVALS_EVENT, (event) => listener(event.payload));
}

/** Short label of the controller an approval belongs to, from the known controllers. */
export function controllerName(controllers: BrowserAgentController[], id: string): string {
  return controllers.find((controller) => controller.id === id)?.label ?? `controller ${id.slice(0, 8)}`;
}

const SCOPE_TEXT: Record<GrantScope, string> = {
  read: "read pages",
  interact: "click and type",
  eval: "run scripts",
};

export function describeScopes(scopes: GrantScope[]): string {
  return scopes.map((scope) => SCOPE_TEXT[scope]).join(", ");
}

/** Drops the scheme default port, which the canonical spelling always carries. */
function withoutDefaultPort(target: string): string {
  return target.replace(/^(https:\/\/[^/]+):443$/, "$1").replace(/^(http:\/\/[^/]+):80$/, "$1");
}

/** What a grant target covers, in words: `every website`, `example.com and all its subdomains`, or the origin. */
export function describeGrantTarget(origin: string, breadth: GrantBreadth | undefined): string {
  switch (breadth ?? "exact") {
    case "allSites":
      return "every website";
    case "domain": {
      const shown = withoutDefaultPort(origin);
      const insecure = shown.startsWith("http://");
      const domain = shown.replace(/^https?:\/\/\*\./, "");
      return `${domain} and all its subdomains${insecure ? " (http)" : ""}`;
    }
    case "exact":
      return withoutDefaultPort(origin);
  }
}

/**
 * Risk tier of a grant: `evalAll` (scripts on every website) gets the strongest warning,
 * `broad` (any domain or all-sites grant) a caution, `normal` none.
 */
export function grantRisk(breadth: GrantBreadth | undefined, scopes: GrantScope[]): "evalAll" | "broad" | "normal" {
  if (breadth === "allSites" && scopes.includes("eval")) return "evalAll";
  if (breadth === "allSites" || breadth === "domain") return "broad";
  return "normal";
}

/** One agent's `ferryx-browser` MCP registration (backend `AgentRegistrationStatus`). */
export type BrowserMcpRegistration = {
  agent: string;
  enabled: boolean;
  supported: boolean;
  state: "enabled" | "disabled" | "user-modified";
  configPath?: string;
  /** Config file that still holds an entry an older Ferryx wrote; unregistering removes it. */
  legacyConfigPath?: string;
  errorCode?: string;
  errorMessage?: string;
};

/** Registration state of the browser MCP server for every agent Ferryx knows. */
export function getBrowserMcpRegistrations(): Promise<BrowserMcpRegistration[]> {
  return invoke<BrowserMcpRegistration[]>("cmd_browser_mcp_list");
}

/** Registers (or removes) `ferryx-cli browser mcp` in one agent's MCP config. Pairing stays separate. */
export function setBrowserMcpRegistration(
  agent: string,
  enabled: boolean,
): Promise<{ agent: string; enabled: boolean; state: BrowserMcpRegistration["state"]; configPath: string }> {
  return invoke("cmd_browser_mcp_set", { agent, enabled });
}
