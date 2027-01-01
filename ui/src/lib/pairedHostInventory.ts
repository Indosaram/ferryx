import { invoke, isTauri } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { getPairedHostReachability, subscribePairedHostReachability } from "./pairedHostReachability";
import { bootTrace } from "./tauri";
import { remoteHostKey, remoteHostStore, REMOTE_HOST_STORAGE_KEY, type HostEndpoint, type RemoteHostStore } from "../state/remoteHostStore";

// The built-in relay is the product default. Existing legacy identities remain on their
// original relay.
export const DEFAULT_RELAY_ORIGIN = "https://relay.ferryx.dev";
export const DEFAULT_MACHINE_LABEL = "Machine";

export interface HostView {
  hostId: string;
  relayOrigin: string;
  machineId: string;
  displayLabel: string;
  grantScope: "mirror" | "machine";
  generation: string;
  authStatus: "paired" | "needsMachineGrant" | "revoked" | "unknown";
  online: boolean;
  sshHostId?: string | null;
  /** Further saved SSH hosts of the same machine; only the host list carries them. */
  sshAliasHostIds?: string[];
  publishedOrigins?: { kind: string; origin: string; observedAt: number }[];
}
export interface MigrationReceipt { hostId: string; generation: string }
export interface LegacyCredentialRequest { relayOrigin: string; machineId: string; displayLabel: string; deviceToken: string }
/** Account grant redeemed inside the daemon's own encrypted tunnel; the device key never leaves Rust. */
export interface RedeemGrantRequest {
  relayOrigin: string;
  machineId: string;
  displayLabel: string;
  pairingToken: string;
  machineAttachPublicKey: string;
  enrollmentEpoch: string;
  accountSessionToken: string;
}
export interface PairedHostCapabilities {
  pairedHostInventoryV1: boolean;
  pairedDaemonProxyV1: boolean;
  /** The daemon redeems grants and carries relay traffic end-to-end encrypted. */
  pairedHostE2EV1?: boolean;
}

export interface PairedHostError {
  code: string;
  message: string;
  details?: Record<string, string>;
  retryable: boolean;
}

export interface InventoryChangeEvent {
  type: "update" | "forget" | "reset" | "reconnect" | "pair" | "migrate" | "revoke";
  host?: HostView;
  hostId?: string;
  generation?: string;
}

export type InventoryUnlisten = () => void;

export function extractPairedHostError(err: unknown): PairedHostError {
  if (err && typeof err === "object") {
    const obj = err as Record<string, unknown>;
    if (typeof obj.code === "string") {
      const code = obj.code;
      const rawMessage = typeof obj.message === "string" ? obj.message : code;
      // Sanitize: ensure credentials (pairing codes, tokens) are never leaked in message
      const message = rawMessage
        .replace(/[0-9a-fA-F]{32,}/g, "[REDACTED]")
        .replace(/\b[0-9]{6}\b/g, "[REDACTED]");
      const details = sanitizeErrorDetails(obj.details);
      const retryable = typeof obj.retryable === "boolean"
        ? obj.retryable
        : isRetryableCode(code);
      return { code, message, details, retryable };
    }
  }
  if (typeof err === "string" && /^[A-Z0-9_]+$/.test(err)) {
    return {
      code: err,
      message: err,
      retryable: isRetryableCode(err),
    };
  }
  return {
    code: "PAIRED_HOST_UNAVAILABLE",
    message: "PAIRED_HOST_UNAVAILABLE",
    retryable: true,
  };
}

function isRetryableCode(code: string): boolean {
  switch (code) {
    case "WRONG_RELAY":
    case "INVALID_RELAY_ORIGIN":
    case "MACHINE_GRANT_REQUIRED":
    case "UNAUTHORIZED":
      return false;
    case "TIMEOUT":
    case "HOST_UNAVAILABLE":
    case "PAIRED_HOST_UNAVAILABLE":
    case "DAEMON_UNAVAILABLE":
    case "PAIRED_HOST_STALE_GENERATION":
    default:
      return true;
  }
}

function sanitizeErrorDetails(value: unknown): Record<string, string> | undefined {
  if (!value || typeof value !== "object" || Array.isArray(value)) return undefined;
  const out: Record<string, string> = {};
  for (const [key, entry] of Object.entries(value)) {
    if (typeof entry !== "string") return undefined; // fail closed on unexpected shapes
    const sanitized = entry
      .replace(/[0-9a-fA-F]{32,}/g, "[REDACTED]")
      .replace(/\b[0-9]{6}\b/g, "[REDACTED]");
    out[key] = sanitized;
  }
  return out;
}

export interface PairedHostCommands {
  list(): Promise<HostView[]>;
  capabilities(): Promise<PairedHostCapabilities>;
  forget(request: MigrationReceipt): Promise<void>;
  migrate(request: LegacyCredentialRequest): Promise<MigrationReceipt>;
  read(request: MigrationReceipt): Promise<HostView>;
  /** Present only on daemons reporting pairedHostE2EV1. */
  redeemGrant?(request: RedeemGrantRequest): Promise<HostView>;
  clientAttachPublicKey?(): Promise<string>;
  /**
   * Hand the account session to the daemon: signing in pairs every machine of the account.
   * Pass `sessionToken: null` on sign-out. This is the only trigger the UI needs; there is no
   * per-machine connect action.
   */
  adoptAccountSession?(request: AccountSessionHandoff): Promise<ReconcileReport>;
}

export interface AccountSessionHandoff {
  accountOrigin: string;
  sessionToken: string | null;
  forgetAccountHosts?: boolean;
}

/** What one pairing pass did. Every field is a count or a sanitized code, never free text. */
export interface ReconcileReport {
  paired: string[];
  alreadyUsable: string[];
  skipped: { machineId: string; code: string }[];
  blocked: string | null;
  /** Inventory hosts the daemon forgot because the account no longer lists their machine. */
  forgotten: string[];
}
// No raw native exception crosses this boundary: it may contain request credentials.
// Structured error fields {code, message, details, retryable} are sanitized and preserved.
async function command<T>(name: string, request?: object): Promise<T> {
  try { return await invoke<T>(name, request ? { request } : undefined); }
  catch (err) {
    const structured = extractPairedHostError(err);
    const error = new Error(structured.message) as Error & PairedHostError;
    error.code = structured.code;
    error.details = structured.details;
    error.retryable = structured.retryable;
    throw error;
  }
}
export const nativePairedHostCommands: PairedHostCommands = {
  list: () => command("paired_host_list"),
  capabilities: async () => {
    const answer = await command<PairedHostCapabilities>("paired_host_capabilities");
    return { ...answer, pairedHostE2EV1: typeof answer.pairedHostE2EV1 === "boolean" ? answer.pairedHostE2EV1 : false };
  },
  forget: request => command("paired_host_forget", request),
  migrate: request => command("paired_host_migrate_legacy", request),
  read: request => command("paired_host_read", request),
  redeemGrant: request => command("paired_host_redeem_grant", request),
  // Separate arguments, not a wrapped request object: the command takes accountOrigin and
  // sessionToken directly, so this one bypasses the shared `command` shaper.
  adoptAccountSession: async (request) => {
    try {
      const payload: {
        accountOrigin: string;
        sessionToken: string | null;
        forgetAccountHosts?: boolean;
      } = {
        accountOrigin: request.accountOrigin,
        sessionToken: request.sessionToken,
      };
      if (request.forgetAccountHosts) {
        payload.forgetAccountHosts = true;
      }
      return await invoke<ReconcileReport>("paired_host_adopt_account_session", payload);
    } catch (err) {
      const structured = extractPairedHostError(err);
      const error = new Error(structured.message) as Error & PairedHostError;
      error.code = structured.code;
      error.details = structured.details;
      error.retryable = structured.retryable;
      throw error;
    }
  },
  clientAttachPublicKey: async () => {
    const answer = await command<string | { publicKey: string }>("paired_host_client_attach_public_key");
    return typeof answer === "string" ? answer : answer.publicKey;
  },
};
function validGeneration(value: unknown): value is string {
  return typeof value === "string" && /^(0|[1-9][0-9]*)$/.test(value) && BigInt(value) <= 18446744073709551615n;
}

export function normalizeRelayOrigin(value: string): string {
  if (typeof value !== "string") throw new Error("INVALID_RELAY_ORIGIN");
  const trimmed = value.trim();
  if (!trimmed) throw new Error("INVALID_RELAY_ORIGIN");
  try {
    const url = new URL(trimmed);
    const isLoopback = url.hostname === "localhost" || url.hostname === "127.0.0.1" || url.hostname === "::1" || url.hostname === "[::1]";
    const validProtocol = url.protocol === "https:" || (url.protocol === "http:" && isLoopback);
    if (!validProtocol || url.username || url.password || (url.pathname !== "/" && url.pathname !== "") || url.search || url.hash) {
      throw new Error("INVALID_RELAY_ORIGIN");
    }
    return url.origin;
  } catch (err) {
    if (err instanceof Error && err.message === "INVALID_RELAY_ORIGIN") throw err;
    throw new Error("INVALID_RELAY_ORIGIN");
  }
}

function origin(value: string): string {
  return normalizeRelayOrigin(value);
}
function endpoint(view: HostView): HostEndpoint {
  if (!view || typeof view.machineId !== "string" || !view.machineId || typeof view.displayLabel !== "string"
    || !validGeneration(view.generation) || view.hostId !== remoteHostKey(origin(view.relayOrigin), view.machineId)
    || !["mirror", "machine"].includes(view.grantScope)
    || !["paired", "needsMachineGrant", "revoked", "unknown"].includes(view.authStatus) || typeof view.online !== "boolean") throw new Error("INVALID_HOST_VIEW");
  return {
    hostId: view.hostId, relayOrigin: view.relayOrigin, machineId: view.machineId,
    name: view.displayLabel, displayName: view.displayLabel, address: view.relayOrigin, transport: "relay",
    generation: view.generation, grantScope: view.grantScope, authStatus: view.authStatus, online: view.online,
    ...(typeof view.sshHostId === "string" && view.sshHostId ? { sshHostId: view.sshHostId } : {}),
    ...(view.sshAliasHostIds?.length ? { sshAliasHostIds: view.sshAliasHostIds } : {}),
    ...(Array.isArray(view.publishedOrigins) && view.publishedOrigins.length > 0 ? { publishedOrigins: view.publishedOrigins } : {}),
  };
}

const ALLOWED_FAILURE_CODES = new Set([
  "DAEMON_UNAVAILABLE", "PAIRED_HOST_UNAVAILABLE", "HOST_UNAVAILABLE", "TIMEOUT",
  "UNAUTHORIZED", "MACHINE_GRANT_REQUIRED", "INVALID_RELAY_ORIGIN", "WRONG_RELAY",
  "GRANT_EXPIRED", "INVALID_GRANT", "PAIRED_HOST_STALE_GENERATION",
  "STALE_HOST_GENERATION", "PAIRED_HOST_INVALID_RESPONSE", "INVENTORY_UNAVAILABLE",
  "INVALID_HOST_VIEW", "MALFORMED_CAPABILITIES", "MALFORMED_INVENTORY",
  "MIGRATION_PENDING",
]);

function sanitizeFailureCode(err: unknown): string {
  if (err && typeof err === "object") {
    const code = (err as { code?: unknown }).code;
    if (typeof code === "string" && ALLOWED_FAILURE_CODES.has(code)) return code;
    if (err instanceof Error && ALLOWED_FAILURE_CODES.has(err.message)) return err.message;
  }
  if (typeof err === "string" && ALLOWED_FAILURE_CODES.has(err)) return err;
  return "PAIRED_HOST_UNAVAILABLE";
}

function recordInventoryUnavailable(operation: "list" | "capabilities", err: unknown): void {
  recordInventoryDiagnostic("paired.inventory.unavailable", { operation, code: sanitizeFailureCode(err) });
}

/** Best-effort diagnostic carrying only an allowlisted error code, never the raw error. */
export function recordInventoryDiagnostic(stage: string, details: Record<string, unknown>): void {
  try {
    void bootTrace(stage, details)
      ?.catch(() => {
        // Best-effort diagnostic logging; swallow rejection when backend/Tauri is unavailable
      });
  } catch {
    // Best-effort diagnostic logging; swallow synchronous exceptions
  }
}

/** Native owns credentials and transport cancellation; this adapter fences renderer callbacks. */
export function createPairedHostInventory(store: RemoteHostStore, commands = nativePairedHostCommands, storage?: Storage) {
  let revision = 0;
  let refreshRequest = 0;
  let appWideUnlisten: InventoryUnlisten | null = null;
  const fencedGenerations = new Map<string, bigint>();
  const tombstones = new Map<string, bigint>();
  const revokedGenerations = new Map<string, bigint>();

  // Machine features follow native inventory readiness alone; there is no
  // user-facing rollout gate. A local inventory failure fails closed below.
  let projectsEnabled = true;
  let proxyAvailable = true;
  function setProjectsEnabled(enabled: boolean) {
    projectsEnabled = enabled;
    store.setState(s => ({ ...s, machineFeaturesEnabled: enabled && s.nativeStatus === "ready" }));
  }
  function getProjectsEnabled() { return projectsEnabled; }
  function hasProxyCapability() { return proxyAvailable; }
  function unavailable() {
    proxyAvailable = false;
    store.setState(s => ({ ...s, nativeStatus: "unavailable", machineFeaturesEnabled: false,
      hosts: Object.fromEntries(Object.entries(s.hosts).map(([id, host]) => [id, { ...host, online: false }])) }));
  }
  function capture(hostId: string) {
    const generation = store.getState().hosts[hostId]?.generation;
    const requestRevision = revision;
    return () => generation !== undefined && requestRevision === revision && store.getState().hosts[hostId]?.generation === generation;
  }

  function updateHostWithFence(view: HostView): boolean {
    // Validate before fencing: endpoint() rejects a malformed generation, so BigInt below is safe
    // and a rejected view never advances the fence.
    const host = endpoint(view);
    const incomingGen = BigInt(view.generation);
    const hostId = view.hostId;
    const currentFenced = fencedGenerations.get(hostId);
    if (currentFenced !== undefined && incomingGen < currentFenced) {
      return false; // older generation rejected
    }
    const tombstoneGen = tombstones.get(hostId);
    if (tombstoneGen !== undefined && incomingGen <= tombstoneGen) {
      return false; // forgotten at equal or newer generation
    }
    const revokedGen = revokedGenerations.get(hostId);
    if (revokedGen !== undefined) {
      // R5-N4: same-generation or older cached events/lists must not resurrect
      // paired state after a definitive revocation.
      if (incomingGen <= revokedGen && view.authStatus !== "revoked") return false;
      if (incomingGen > revokedGen && view.authStatus === "paired") revokedGenerations.delete(hostId);
    }
    fencedGenerations.set(hostId, incomingGen);
    tombstones.delete(hostId);
    store.upsertHost(host);
    return true;
  }

  function forgetHostWithFence(hostId: string, generationStr: string): boolean {
    if (!validGeneration(generationStr)) return false;
    const gen = BigInt(generationStr);
    const currentFenced = fencedGenerations.get(hostId);
    if (currentFenced !== undefined && gen < currentFenced) {
      return false;
    }
    fencedGenerations.set(hostId, gen);
    tombstones.set(hostId, gen);
    store.removeHost(hostId);
    return true;
  }

  async function handleNativeEvent(event: InventoryChangeEvent): Promise<void> {
    if (!event || typeof event !== "object") return;
    ++revision; // Invalidate any in-flight refresh!
    if (event.type === "update" || event.type === "pair") {
      if (event.host) {
        updateHostWithFence(event.host);
      }
    } else if (event.type === "forget") {
      if (event.hostId && event.generation) {
        forgetHostWithFence(event.hostId, event.generation);
      }
    } else if (event.type === "reconnect" || event.type === "reset" || event.type === "migrate") {
      if (event.host) {
        updateHostWithFence(event.host);
      } else {
        await refresh();
      }
    } else if (event.type === "revoke") {
      if (event.hostId) {
        const existing = store.getState().hosts[event.hostId];
        const eventGen = event.host?.generation ?? event.generation;
        if (existing && eventGen && existing.generation) {
          try {
            if (BigInt(eventGen) < BigInt(existing.generation)) {
              // R3-N4: stale revoke event for an older generation; ignore
              return;
            }
          } catch {}
        }
        // Only the daemon's own revoke carries the post-revoke host view, and only that
        // confirmed revoke may fence the generation: a barrier from anything else would keep
        // rejecting the paired rows the daemon still lists, with nothing left to lift it.
        const confirmed = event.host?.authStatus === "revoked";
        const barrierGen = eventGen ?? existing?.generation;
        if (confirmed && barrierGen) {
          try {
            const gen = BigInt(barrierGen);
            const current = revokedGenerations.get(event.hostId);
            if (current === undefined || gen > current) revokedGenerations.set(event.hostId, gen);
          } catch {}
        }
        if (event.host) {
          updateHostWithFence(event.host);
        } else if (existing) {
          store.upsertHost({ ...existing, authStatus: "revoked", online: false });
        }
      }
    }
  }

  /**
   * Marks listed machines that the daemon has reached since the list was read: it announces their
   * return on the reachability event alone. A loss is not copied, so a dropped connection never
   * closes the projects that are open on a machine.
   */
  function noteReturnedHosts(): void {
    for (const host of Object.values(store.getState().hosts)) {
      const reached = getPairedHostReachability(host.hostId).entry;
      if (!host.online && reached?.state === "online" && reached.generation === host.generation) {
        store.upsertHost({ ...host, online: true });
      }
    }
  }

  async function subscribeAppWide(): Promise<InventoryUnlisten> {
    if (appWideUnlisten) return appWideUnlisten;
    if (isTauri()) {
      try {
        const unlisten = await listen<InventoryChangeEvent>("paired_host_inventory_changed", (e) => {
          handleNativeEvent(e.payload).catch((err) => {
            recordInventoryDiagnostic("paired.inventory.event_failed", { code: sanitizeFailureCode(err) });
          });
        });
        const refreshIfUnavailable = () => {
          if (store.getState().nativeStatus === "unavailable") void refresh();
        };
        window.addEventListener("focus", refreshIfUnavailable);
        const stopReachability = subscribePairedHostReachability(noteReturnedHosts);
        appWideUnlisten = () => {
          stopReachability();
          window.removeEventListener("focus", refreshIfUnavailable);
          unlisten();
          appWideUnlisten = null;
        };
        return appWideUnlisten;
      } catch (err) {
        console.warn("Failed to subscribe app-wide to paired host inventory events", err);
      }
    }
    return () => {};
  }

  async function refresh() {
    const request = ++refreshRequest;
    const started = revision;
    let failingOp: "list" | "capabilities" = "capabilities";
    let failureError: unknown = null;
    try {
      const [views, capability] = await Promise.all([
        commands.list().catch(err => {
          if (!failureError) {
            failingOp = "list";
            failureError = err;
          }
          throw err;
        }),
        commands.capabilities().catch(err => {
          if (!failureError) {
            failingOp = "capabilities";
            failureError = err;
          }
          throw err;
        }),
      ]);
      if (!capability || capability.pairedHostInventoryV1 !== true) {
        failingOp = "capabilities";
        failureError = "INVENTORY_UNAVAILABLE";
        throw new Error("INVENTORY_UNAVAILABLE");
      }
      failingOp = "list";
      failureError = "INVALID_HOST_VIEW";
      const validViews = views.filter(v => {
        // A malformed row still fails closed with the allowlisted INVALID_HOST_VIEW code; the
        // generation is validated first so BigInt never surfaces a raw SyntaxError.
        if (!validGeneration(v?.generation)) throw new Error("INVALID_HOST_VIEW");
        const gen = BigInt(v.generation);
        const fenced = fencedGenerations.get(v.hostId);
        if (fenced !== undefined && gen < fenced) return false;
        const tomb = tombstones.get(v.hostId);
        if (tomb !== undefined && gen <= tomb) return false;
        const revokedGen = revokedGenerations.get(v.hostId);
        if (revokedGen !== undefined && gen <= revokedGen && v.authStatus !== "revoked") return false;
        return true;
      });
      const hosts = validViews.map(endpoint);
      if (request !== refreshRequest) return;
      // A host that changed while the list was read makes this answer old, not unneeded: at startup
      // nothing else asks again, and every paired project would stay switched off.
      if (started !== revision) return refresh();
      for (const v of validViews) {
        fencedGenerations.set(v.hostId, BigInt(v.generation));
        const revokedGen = revokedGenerations.get(v.hostId);
        if (revokedGen !== undefined && BigInt(v.generation) > revokedGen && v.authStatus === "paired") {
          revokedGenerations.delete(v.hostId);
        }
      }
      proxyAvailable = capability.pairedDaemonProxyV1 === true;
      store.setHosts(hosts);
      // One of them may have returned after the daemon answered this list.
      noteReturnedHosts();
      store.setState(s => ({ ...s, nativeStatus: "ready", machineFeaturesEnabled: true }));
    } catch {
      // Only "unavailable" is asked again on focus, so a first read that fails must always say so.
      if (request === refreshRequest && (started === revision || store.getState().nativeStatus !== "ready")) {
        unavailable();
        recordInventoryUnavailable(failingOp, failureError);
      }
    }
  }

  async function forget(hostId: string): Promise<boolean> {
    const host = store.getState().hosts[hostId];
    if (!host?.generation) return false;
    const started = ++revision;
    try {
      await commands.forget({ hostId, generation: host.generation });
      if (started !== revision) {
        const current = store.getState().hosts[hostId];
        if (current && current.generation !== host.generation) return false;
      }
      const gen = BigInt(host.generation);
      fencedGenerations.set(hostId, gen);
      tombstones.set(hostId, gen);
      store.removeHost(hostId);
      return true;
    } catch { if (started === revision) unavailable(); return false; }
  }
  async function migrateLegacy(): Promise<void> {
    if (!isTauri() || !storage) return;
    const started = ++revision;
    store.setState(s => ({ ...s, migrationStatus: "pending" }));
    try {
      const original = storage.getItem(REMOTE_HOST_STORAGE_KEY);
      if (!original) { store.setState(s => ({ ...s, migrationStatus: "complete" })); return; }
      const parsed = JSON.parse(original);
      const entries: [string | null, unknown][] = parsed.hosts ? Object.entries(parsed.hosts) : [[null, parsed]];
      let expected = original;
      let pending = false;
      for (const [key, value] of entries) {
        if (!value || typeof value !== "object") { pending = true; continue; }
        const row = value as Record<string, unknown>;
        if (typeof row.machineId !== "string" || !row.machineId || typeof row.relayOrigin !== "string") { pending = true; continue; }
        const relayOrigin = origin(row.relayOrigin);
        const hostId = remoteHostKey(relayOrigin, row.machineId);
        // Only canonical per-host keys, never an origin-wide or guessed alias key.
        const tokenKey = `ferryx_remote_token_${hostId}`;
        const keyedToken = storage.getItem(tokenKey);
        const token = typeof row.deviceToken === "string" && row.deviceToken ? row.deviceToken : keyedToken;
        if (!token) continue;
        // Conflicting copies cannot prove which credential is current. Leave both intact.
        if (keyedToken && keyedToken !== token) { pending = true; continue; }
        const receipt = await commands.migrate({ relayOrigin, machineId: row.machineId,
          displayLabel: typeof row.displayName === "string" ? row.displayName : typeof row.name === "string" ? row.name : row.machineId,
          deviceToken: token });
        if (receipt.hostId !== hostId || !validGeneration(receipt.generation)) throw new Error("MIGRATION_PENDING");
        // R4-N1: native migrate emits paired_host_inventory_changed before returning receipt,
        // incrementing global revision. If store reflects this exact host and generation, accept it.
        const hostAtReceipt = store.getState().hosts[hostId];
        const selfMigrate = hostAtReceipt && hostAtReceipt.generation === receipt.generation && hostAtReceipt.hostId === hostId;
        if (started !== revision && !selfMigrate) throw new Error("MIGRATION_PENDING");
        const verified = endpoint(await commands.read(receipt));
        if (verified.hostId !== receipt.hostId || verified.generation !== receipt.generation) throw new Error("MIGRATION_PENDING");
        const hostAtVerified = store.getState().hosts[hostId];
        const selfVerified = hostAtVerified && hostAtVerified.generation === receipt.generation && hostAtVerified.hostId === receipt.hostId;
        if (started !== revision && !selfVerified) throw new Error("MIGRATION_PENDING");
        // No await between comparison and cleanup. Concurrent edits are left intact for retry.
        if (storage.getItem(REMOTE_HOST_STORAGE_KEY) !== expected || storage.getItem(tokenKey) !== keyedToken) throw new Error("MIGRATION_PENDING");
        const current = JSON.parse(expected);
        const target = key === null ? current : current.hosts[key];
        delete target.deviceToken;
        const cleaned = JSON.stringify(current);
        storage.setItem(REMOTE_HOST_STORAGE_KEY, cleaned);
        expected = cleaned;
        if (keyedToken === token) storage.removeItem(tokenKey);
        store.upsertHost(verified);
      }
      if (started === revision || (!pending && Object.keys(store.getState().hosts).length > 0)) store.setState(s => ({ ...s, migrationStatus: pending ? "pending" : "complete" }));
    } catch (err) {
      recordInventoryDiagnostic("paired.inventory.migration_failed", { code: sanitizeFailureCode(err) });
      store.setState(s => ({ ...s, migrationStatus: "pending" }));
    }
  }
  return {
    refresh,
    forget,
    capture,
    migrateLegacy,
    setProjectsEnabled,
    getProjectsEnabled,
    hasProxyCapability,
    subscribeAppWide,
    handleNativeEvent,
  };
}
export const pairedHostInventory = createPairedHostInventory(remoteHostStore, nativePairedHostCommands,
  typeof localStorage === "undefined" ? undefined : localStorage);
export async function bootstrapPairedHostInventory() {
  if (!isTauri()) return;
  await pairedHostInventory.subscribeAppWide();
  await pairedHostInventory.migrateLegacy();
  await pairedHostInventory.refresh();
}
