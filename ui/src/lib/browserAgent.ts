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

/** One pending consent request (backend `PendingApproval`, kind flattened in). */
export type BrowserAgentApproval =
  | { id: string; kind: "pairController"; controller: string; label: string; expiresInMs: number }
  | { id: string; kind: "originGrant"; controller: string; origin: string; scopes: GrantScope[]; expiresInMs: number }
  | { id: string; kind: "fileCapability"; controller: string; tool: string; path: string; expiresInMs: number }
  | { id: string; kind: "nativeCapability"; controller: string; tool: string; expiresInMs: number };

/** `scopes` holds every scope on the origin; `persistentScopes` the ones kept across restarts. */
export type BrowserAgentGrant = {
  origin: string;
  scopes: GrantScope[];
  persistent: boolean;
  persistentScopes?: GrantScope[];
};

export type BrowserAgentController = {
  id: string;
  label: string;
  revoked: boolean;
  grants: BrowserAgentGrant[];
};

export type BrowserAgentSettings = { requirePairing: boolean };

export type BrowserAgentOverview = {
  settings: BrowserAgentSettings;
  pending: BrowserAgentApproval[];
  controllers: BrowserAgentController[];
};

/** `approveForSession` is accepted only for native capabilities (focus, tab activate) and lasts
 * until the controller is revoked or pairs again. */
export type ApprovalResolution = "approveOnce" | "approvePersistent" | "approveForSession" | "deny";

export function getBrowserAgentOverview(): Promise<BrowserAgentOverview> {
  return invoke<BrowserAgentOverview>("cmd_browser_agent_overview");
}

export function resolveBrowserAgentApproval(approvalId: string, resolution: ApprovalResolution): Promise<void> {
  return invoke("cmd_browser_agent_resolve", { approvalId, resolution });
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
