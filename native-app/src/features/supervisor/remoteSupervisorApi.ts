import {
  AdoptArchivedResponse,
  Clock,
  DevicePermission,
  HOST_UNKNOWN,
  JsonObject,
  PauseLaneResponse,
  SETUP_FORBIDDEN,
  SUPERVISOR_CAPABILITY,
  SUPERVISOR_OFFLINE,
  SUPERVISOR_STANDBY,
  SealedSecretEnvelope,
  SecretSharePort,
  SetupRunOptions,
  SnapshotFetchResult,
  StandbyHolder,
  StartSupervisorResponse,
  SupervisorApiExternalDeps,
  SupervisorEnvelope,
  SupervisorError,
  SupervisorFetch,
  SupervisorHttpRequestInit,
  SupervisorHttpResponse,
  SupervisorResult,
  SupervisorSnapshot,
} from "./types";

const STATUS_CODES: Readonly<Record<number, string>> = {
  400: "INVALID_REQUEST",
  403: "FORBIDDEN",
  404: "NOT_FOUND",
  409: "CONFLICT",
  503: "SUPERVISOR_UNAVAILABLE",
};

export const DEFAULT_HTTP_TIMEOUT_MS = 15_000;

export function objectOf(value: unknown): JsonObject | null {
  if (typeof value !== "object" || value === null || Array.isArray(value)) {
    return null;
  }
  return value as JsonObject;
}

/**
 * Safely decodes JSON text from an HTTP response.
 * Fixes Defect #4: catches all decode/read errors (e.g., TextDecoder failures), not just SyntaxError.
 */
export async function decodeJsonSafe(
  res: SupervisorHttpResponse,
): Promise<unknown | null> {
  try {
    const raw = await res.text();
    if (raw.trim().length === 0) {
      return null;
    }
    return JSON.parse(raw) as unknown;
  } catch {
    return null;
  }
}

export function hasSupervisorCapability(
  capabilities: readonly string[] | null | undefined,
): boolean {
  if (!capabilities) {
    return false;
  }
  return capabilities.includes(SUPERVISOR_CAPABILITY);
}

/**
 * Extracts standby holder details from a 409 SUPERVISOR_STANDBY response.
 */
export function standbyHolderOf(
  status: number,
  data: unknown,
): StandbyHolder | null {
  if (status !== 409) {
    return null;
  }
  const root = objectOf(data);
  const envelope = objectOf(root?.error) ?? root;
  if (!envelope || envelope.code !== SUPERVISOR_STANDBY) {
    return null;
  }
  const details = objectOf(envelope.details) ?? envelope;
  const holderMachineId =
    typeof details.holderMachineId === "string" ? details.holderMachineId : null;
  if (!holderMachineId) {
    return null;
  }
  const holderLabel =
    typeof details.holderLabel === "string" ? details.holderLabel : null;
  return { holderMachineId, holderLabel };
}

/**
 * Maps an HTTP error response and decoded payload to a standardized SupervisorError.
 */
export function errorOf<TSnapshot extends SupervisorSnapshot, TSetup, TAdopt>(
  res: SupervisorHttpResponse,
  data: unknown,
  deps: Pick<
    SupervisorApiExternalDeps<TSnapshot, TSetup, TAdopt>,
    "isHostUnknownError" | "userFacingError"
  >,
): SupervisorError {
  const root = objectOf(data);
  const envelope = objectOf(root?.error) ?? root;
  const rawCode = typeof envelope?.code === "string" ? envelope.code : null;
  const rawMessage =
    typeof envelope?.message === "string" ? envelope.message : null;

  if (
    deps.isHostUnknownError({
      status: res.status,
      code: rawCode,
      message: rawMessage,
    })
  ) {
    return {
      code: HOST_UNKNOWN,
      message: deps.userFacingError({ code: HOST_UNKNOWN }),
      status: res.status,
    };
  }

  const code = rawCode ?? STATUS_CODES[res.status] ?? "HTTP_ERROR";
  const message = rawMessage ?? deps.userFacingError({ code });
  const standbyHolder = standbyHolderOf(res.status, data);

  return standbyHolder
    ? { code, message, status: res.status, standbyHolder }
    : { code, message, status: res.status };
}

/**
 * Maps a transport-level thrown error to OFFLINE or HOST_UNKNOWN.
 */
export function offlineErrorOf<
  TSnapshot extends SupervisorSnapshot,
  TSetup,
  TAdopt,
>(
  err: unknown,
  deps: Pick<
    SupervisorApiExternalDeps<TSnapshot, TSetup, TAdopt>,
    "isHostUnknownError" | "userFacingError"
  >,
): SupervisorError {
  const rawMessage = err instanceof Error ? err.message : String(err);
  if (deps.isHostUnknownError({ message: rawMessage, error: err })) {
    return {
      code: HOST_UNKNOWN,
      message: deps.userFacingError({ code: HOST_UNKNOWN }),
      status: null,
    };
  }
  return {
    code: SUPERVISOR_OFFLINE,
    message: deps.userFacingError({ code: SUPERVISOR_OFFLINE }),
    status: null,
  };
}

/**
 * Executes a fetch with an optional injected-clock timeout.
 * CHECK: HTTP request timeouts were NOT SHOWN in the contract; timeout maps to OFFLINE
 * so callers treat timed-out requests identically to unreachable transport.
 */
export async function fetchWithTimeout(
  fetchLike: SupervisorFetch,
  path: string,
  init: SupervisorHttpRequestInit | undefined,
  clock?: Clock,
  timeoutMs: number = DEFAULT_HTTP_TIMEOUT_MS,
): Promise<SupervisorHttpResponse> {
  if (!clock || timeoutMs <= 0) {
    return fetchLike(path, init);
  }

  const controller =
    typeof AbortController !== "undefined" ? new AbortController() : null;
  const mergedInit: SupervisorHttpRequestInit = controller
    ? { ...init, signal: init?.signal ?? controller.signal }
    : (init ?? {});

  return new Promise<SupervisorHttpResponse>((resolve, reject) => {
    let settled = false;
    const handle = clock.setTimeout(() => {
      if (settled) return;
      settled = true;
      controller?.abort();
      reject(new Error(`Request timed out after ${timeoutMs}ms`));
    }, timeoutMs);

    fetchLike(path, mergedInit).then(
      (res) => {
        if (settled) return;
        settled = true;
        clock.clearTimeout(handle);
        resolve(res);
      },
      (err: unknown) => {
        if (settled) return;
        settled = true;
        clock.clearTimeout(handle);
        reject(err);
      },
    );
  });
}

function postJsonInit(body: unknown): SupervisorHttpRequestInit {
  return {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(body),
  };
}

export interface ApiCallOptions {
  readonly clock?: Clock;
  readonly timeoutMs?: number;
}

/**
 * GET /api/v1/capabilities
 * Returns device permission ("control" | "view") or null on any failure / unknown value.
 * Unknown is treated as view-only by callers that change state.
 */
export async function fetchRemoteDevicePermission(
  fetchLike: SupervisorFetch,
  options?: ApiCallOptions,
): Promise<{
  readonly permission: DevicePermission | null;
  readonly capabilities: readonly string[];
} | null> {
  try {
    const res = await fetchWithTimeout(
      fetchLike,
      "/api/v1/capabilities",
      { method: "GET" },
      options?.clock,
      options?.timeoutMs,
    );
    if (!res.ok) {
      return null;
    }
    const data = objectOf(await decodeJsonSafe(res));
    if (!data) {
      return null;
    }
    const rawPermission = data.permission;
    const permission: DevicePermission | null =
      rawPermission === "control" || rawPermission === "view"
        ? rawPermission
        : null;
    const capabilities = Array.isArray(data.capabilities)
      ? data.capabilities.filter((c): c is string => typeof c === "string")
      : [];
    return { permission, capabilities };
  } catch {
    return null;
  }
}

/**
 * GET /api/v1/supervisor
 */
export async function fetchSupervisorSnapshot<
  TSnapshot extends SupervisorSnapshot,
  TSetup,
  TAdopt,
>(
  fetchLike: SupervisorFetch,
  deps: SupervisorApiExternalDeps<TSnapshot, TSetup, TAdopt>,
  options?: ApiCallOptions,
): Promise<SnapshotFetchResult<TSnapshot>> {
  let res: SupervisorHttpResponse;
  try {
    res = await fetchWithTimeout(
      fetchLike,
      "/api/v1/supervisor",
      { method: "GET" },
      options?.clock,
      options?.timeoutMs,
    );
  } catch (err: unknown) {
    return { kind: "error", error: offlineErrorOf(err, deps) };
  }

  if (res.status === 404) {
    return { kind: "unsupported" };
  }

  const decoded = await decodeJsonSafe(res);
  if (!res.ok) {
    return { kind: "error", error: errorOf(res, decoded, deps) };
  }

  const data = objectOf(decoded);
  if (!data) {
    return {
      kind: "error",
      error: {
        code: "INVALID_RESPONSE",
        message: deps.userFacingError({ code: "INVALID_RESPONSE" }),
        status: res.status,
      },
    };
  }

  return { kind: "ok", snapshot: deps.normalizeSnapshot(data) };
}

/**
 * POST /api/v1/supervisor/pause
 */
export async function setRemoteLanePaused<
  TSnapshot extends SupervisorSnapshot,
  TSetup,
  TAdopt,
>(
  fetchLike: SupervisorFetch,
  laneKey: string,
  paused: boolean,
  deps: SupervisorApiExternalDeps<TSnapshot, TSetup, TAdopt>,
  options?: ApiCallOptions,
): Promise<SupervisorResult<PauseLaneResponse>> {
  let res: SupervisorHttpResponse;
  try {
    res = await fetchWithTimeout(
      fetchLike,
      "/api/v1/supervisor/pause",
      postJsonInit({ laneKey, paused }),
      options?.clock,
      options?.timeoutMs,
    );
  } catch (err: unknown) {
    return { kind: "error", error: offlineErrorOf(err, deps) };
  }

  const decoded = await decodeJsonSafe(res);
  if (!res.ok) {
    return { kind: "error", error: errorOf(res, decoded, deps) };
  }

  const data = objectOf(decoded);
  return {
    kind: "ok",
    value: {
      laneKey: typeof data?.laneKey === "string" ? data.laneKey : laneKey,
      paused: typeof data?.paused === "boolean" ? data.paused : paused,
      changed: data?.changed === true,
    },
  };
}

/**
 * POST /api/v1/supervisor/start
 */
export async function startRemoteSupervisor<
  TSnapshot extends SupervisorSnapshot,
  TSetup,
  TAdopt,
>(
  fetchLike: SupervisorFetch,
  deps: SupervisorApiExternalDeps<TSnapshot, TSetup, TAdopt>,
  options?: ApiCallOptions,
): Promise<SupervisorResult<StartSupervisorResponse>> {
  let res: SupervisorHttpResponse;
  try {
    res = await fetchWithTimeout(
      fetchLike,
      "/api/v1/supervisor/start",
      { method: "POST" },
      options?.clock,
      options?.timeoutMs,
    );
  } catch (err: unknown) {
    return { kind: "error", error: offlineErrorOf(err, deps) };
  }

  const decoded = await decodeJsonSafe(res);
  if (!res.ok) {
    return { kind: "error", error: errorOf(res, decoded, deps) };
  }

  const data = objectOf(decoded);
  return {
    kind: "ok",
    value: { started: data?.started === true },
  };
}

/**
 * POST /api/v1/supervisor/adopt-archived
 */
export async function adoptRemoteArchivedGoals<
  TSnapshot extends SupervisorSnapshot,
  TSetup,
  TAdopt,
>(
  fetchLike: SupervisorFetch,
  goalIds: readonly string[],
  deps: SupervisorApiExternalDeps<TSnapshot, TSetup, TAdopt>,
  options?: ApiCallOptions,
): Promise<SupervisorResult<AdoptArchivedResponse>> {
  let res: SupervisorHttpResponse;
  try {
    res = await fetchWithTimeout(
      fetchLike,
      "/api/v1/supervisor/adopt-archived",
      postJsonInit({ goalIds }),
      options?.clock,
      options?.timeoutMs,
    );
  } catch (err: unknown) {
    return { kind: "error", error: offlineErrorOf(err, deps) };
  }

  const decoded = await decodeJsonSafe(res);
  if (!res.ok) {
    return { kind: "error", error: errorOf(res, decoded, deps) };
  }

  const data = objectOf(decoded);
  let adopted: number;
  if (typeof data?.adopted === "number" && Number.isFinite(data.adopted)) {
    adopted = data.adopted;
  } else if (Array.isArray(data?.adopted)) {
    adopted = data.adopted.length;
  } else {
    adopted = goalIds.length;
  }

  return { kind: "ok", value: { adopted } };
}

/**
 * Shared helper for setup/adopt-all endpoints.
 * Fixes Defect #5: 403 maps cleanly to envelope code or SETUP_FORBIDDEN ("FORBIDDEN")
 * without the dead `refusal.code === "HTTP_ERROR"` branch.
 */
async function setupCall<
  TSnapshot extends SupervisorSnapshot,
  TSetup,
  TAdopt,
  TOut,
>(
  fetchLike: SupervisorFetch,
  path: string,
  init: SupervisorHttpRequestInit,
  parse: (body: unknown) => TOut,
  deps: SupervisorApiExternalDeps<TSnapshot, TSetup, TAdopt>,
  options?: ApiCallOptions,
): Promise<SupervisorResult<TOut>> {
  let res: SupervisorHttpResponse;
  try {
    res = await fetchWithTimeout(
      fetchLike,
      path,
      init,
      options?.clock,
      options?.timeoutMs,
    );
  } catch (err: unknown) {
    return { kind: "error", error: offlineErrorOf(err, deps) };
  }

  const decoded = await decodeJsonSafe(res);
  if (!res.ok) {
    const mapped = errorOf(res, decoded, deps);
    if (res.status === 403 && !mapped.code) {
      return {
        kind: "error",
        error: { ...mapped, code: SETUP_FORBIDDEN },
      };
    }
    return { kind: "error", error: mapped };
  }

  return { kind: "ok", value: parse(decoded) };
}

/**
 * GET /api/v1/supervisor/setup
 */
export async function getRemoteSetup<
  TSnapshot extends SupervisorSnapshot,
  TSetup,
  TAdopt,
>(
  fetchLike: SupervisorFetch,
  deps: SupervisorApiExternalDeps<TSnapshot, TSetup, TAdopt>,
  options?: ApiCallOptions,
): Promise<SupervisorResult<TSetup>> {
  return setupCall(
    fetchLike,
    "/api/v1/supervisor/setup",
    { method: "GET" },
    deps.setupStatusResult,
    deps,
    options,
  );
}

/**
 * POST /api/v1/supervisor/setup
 */
export async function runRemoteSetup<
  TSnapshot extends SupervisorSnapshot,
  TSetup,
  TAdopt,
>(
  fetchLike: SupervisorFetch,
  opts: SetupRunOptions,
  deps: SupervisorApiExternalDeps<TSnapshot, TSetup, TAdopt>,
  options?: ApiCallOptions,
): Promise<SupervisorResult<TSetup>> {
  return setupCall(
    fetchLike,
    "/api/v1/supervisor/setup",
    postJsonInit({ importMemory: opts.importMemory, projects: opts.projects }),
    deps.setupStatusResult,
    deps,
    options,
  );
}

/**
 * POST /api/v1/supervisor/adopt-all
 */
export async function adoptRemoteAll<
  TSnapshot extends SupervisorSnapshot,
  TSetup,
  TAdopt,
>(
  fetchLike: SupervisorFetch,
  deps: SupervisorApiExternalDeps<TSnapshot, TSetup, TAdopt>,
  options?: ApiCallOptions,
): Promise<SupervisorResult<TAdopt>> {
  return setupCall(
    fetchLike,
    "/api/v1/supervisor/adopt-all",
    { method: "POST" },
    deps.parseAdoptAll,
    deps,
    options,
  );
}

async function jsonObjectCall<
  TSnapshot extends SupervisorSnapshot,
  TSetup,
  TAdopt,
>(
  fetchLike: SupervisorFetch,
  path: string,
  init: SupervisorHttpRequestInit,
  deps: SupervisorApiExternalDeps<TSnapshot, TSetup, TAdopt>,
  options?: ApiCallOptions,
): Promise<SupervisorResult<JsonObject>> {
  let res: SupervisorHttpResponse;
  try {
    res = await fetchWithTimeout(
      fetchLike,
      path,
      init,
      options?.clock,
      options?.timeoutMs,
    );
  } catch (err: unknown) {
    return { kind: "error", error: offlineErrorOf(err, deps) };
  }

  const decoded = await decodeJsonSafe(res);
  if (!res.ok) {
    return { kind: "error", error: errorOf(res, decoded, deps) };
  }

  const data = objectOf(decoded);
  if (!data) {
    return {
      kind: "error",
      error: {
        code: "INVALID_RESPONSE",
        message: deps.userFacingError({ code: "INVALID_RESPONSE" }),
        status: res.status,
      },
    };
  }

  return { kind: "ok", value: data };
}

/**
 * POST /api/v1/supervisor/request
 */
export async function postSupervisorRequest<
  TSnapshot extends SupervisorSnapshot,
  TSetup,
  TAdopt,
>(
  fetchLike: SupervisorFetch,
  envelope: SupervisorEnvelope,
  deps: SupervisorApiExternalDeps<TSnapshot, TSetup, TAdopt>,
  options?: ApiCallOptions,
): Promise<SupervisorResult<JsonObject>> {
  return jsonObjectCall(
    fetchLike,
    "/api/v1/supervisor/request",
    postJsonInit(envelope),
    deps,
    options,
  );
}

/**
 * GET /api/v1/supervisor/conversation?projectId=<id>&after=<n>
 */
export async function fetchSupervisorConversation<
  TSnapshot extends SupervisorSnapshot,
  TSetup,
  TAdopt,
>(
  fetchLike: SupervisorFetch,
  projectId: string,
  after: number,
  deps: SupervisorApiExternalDeps<TSnapshot, TSetup, TAdopt>,
  options?: ApiCallOptions,
): Promise<SupervisorResult<JsonObject>> {
  const query = new URLSearchParams({ projectId, after: String(after) });
  return jsonObjectCall(
    fetchLike,
    `/api/v1/supervisor/conversation?${query.toString()}`,
    { method: "GET" },
    deps,
    options,
  );
}

/**
 * GET /api/v1/supervisor/memory
 */
export async function fetchSupervisorMemory<
  TSnapshot extends SupervisorSnapshot,
  TSetup,
  TAdopt,
>(
  fetchLike: SupervisorFetch,
  deps: SupervisorApiExternalDeps<TSnapshot, TSetup, TAdopt>,
  options?: ApiCallOptions,
): Promise<SupervisorResult<JsonObject>> {
  return jsonObjectCall(
    fetchLike,
    "/api/v1/supervisor/memory",
    { method: "GET" },
    deps,
    options,
  );
}

/**
 * POST /api/v1/supervisor/memory
 */
export async function postSupervisorMemory<
  TSnapshot extends SupervisorSnapshot,
  TSetup,
  TAdopt,
>(
  fetchLike: SupervisorFetch,
  envelope: SupervisorEnvelope,
  deps: SupervisorApiExternalDeps<TSnapshot, TSetup, TAdopt>,
  options?: ApiCallOptions,
): Promise<SupervisorResult<JsonObject>> {
  return jsonObjectCall(
    fetchLike,
    "/api/v1/supervisor/memory",
    postJsonInit(envelope),
    deps,
    options,
  );
}

/**
 * Shares a sealed secret payload through the secret port.
 * Builds `inboxAnswerRequest(askId, "", requestId)` and attaches `sealedPayload`.
 */
export async function shareSecretPayload<
  TSnapshot extends SupervisorSnapshot,
  TSetup,
  TAdopt,
>(
  port: SecretSharePort,
  askId: string,
  requestId: string,
  envelope: SealedSecretEnvelope,
  deps: Pick<
    SupervisorApiExternalDeps<TSnapshot, TSetup, TAdopt>,
    "inboxAnswerRequest"
  >,
): Promise<void> {
  const request = deps.inboxAnswerRequest(askId, "", requestId);
  const result = await port.send({
    ...request,
    body: {
      ...request.body,
      sealedPayload: envelope,
    },
  });
  if (!result.ok) {
    throw new Error(result.code ?? "SECRET_SHARE_FAILED");
  }
}
