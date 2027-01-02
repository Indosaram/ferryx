import {
  defaultEnglishTranslator,
  isRecord,
  type Clock,
  type Logger,
  type Result,
  type TimerHandle,
  type Translator,
  type Utf8Decoder,
} from "./shared";

export const SUPERVISOR_SETTINGS_CAPABILITY = "supervisorSettingsV1";
export const CAPABILITIES_PATH = "/api/v1/capabilities";
export const PROJECT_MEMORY_PATH = "/api/v1/supervisor/project-memory";
export const CRON_PATH = "/api/v1/supervisor/cron";

export type SupervisorAccess =
  | "checking"
  | "ready"
  | "viewOnly"
  | "unsupported"
  | "offline";

export interface SupervisorFetchInit {
  readonly method?: string;
  readonly headers?: Readonly<Record<string, string>>;
  readonly body?: string;
}

export interface SupervisorFetchResponse {
  readonly status: number;
  readonly body: string | Uint8Array;
}

export type SupervisorFetch = (
  path: string,
  init?: SupervisorFetchInit,
) => Promise<SupervisorFetchResponse>;

export interface SupervisorRefusal {
  readonly code: string;
  readonly message: string;
}

export interface ProjectMemoryRow {
  readonly repoIdentity: string;
  readonly enabled: boolean;
}

/**
 * External parser interface because `parseProjectMemory` schema is NOT SHOWN in the contract.
 */
export interface ProjectMemoryParser<TRow = ProjectMemoryRow> {
  parseProjectMemory(decodedBody: unknown): readonly TRow[];
}

export interface HubCronIpcReply {
  readonly status: number;
  readonly value: unknown;
}

export interface PendingProjectMemoryMutation {
  readonly repoIdentity: string;
  readonly enabled: boolean;
}

export interface PhoneSupervisorSettingsState<TRow = ProjectMemoryRow> {
  readonly access: SupervisorAccess;
  readonly offlineError: unknown;
  /** False for non-retryable 4xx capability errors (e.g. 401/403/404). */
  readonly retryableOffline: boolean;
  readonly retryAttempt: number;
  readonly projectMemoryRows: readonly TRow[];
  readonly pendingProjectMemoryQueue: readonly PendingProjectMemoryMutation[];
  readonly flushingQueue: boolean;
}

export type PhoneSupervisorSettingsAction<TRow = ProjectMemoryRow> =
  | { readonly type: "CHECK_START" }
  | { readonly type: "SET_ACCESS_READY" }
  | { readonly type: "SET_ACCESS_VIEW_ONLY" }
  | { readonly type: "SET_ACCESS_UNSUPPORTED" }
  | {
      readonly type: "SET_ACCESS_OFFLINE";
      readonly error: unknown;
      readonly retryable: boolean;
    }
  | { readonly type: "INCREMENT_RETRY_ATTEMPT" }
  | { readonly type: "SET_PROJECT_MEMORY_ROWS"; readonly rows: readonly TRow[] }
  | {
      readonly type: "ENQUEUE_PROJECT_MEMORY";
      readonly repoIdentity: string;
      readonly enabled: boolean;
    }
  | {
      readonly type: "DEQUEUE_PROJECT_MEMORY";
      readonly repoIdentity: string;
      readonly enabled: boolean;
    }
  | { readonly type: "SET_FLUSHING_QUEUE"; readonly flushing: boolean };

export interface ReconnectPolicy {
  readonly initialDelayMs: number;
  readonly maxDelayMs: number;
  readonly maxRetries: number;
}

export const DEFAULT_RECONNECT_POLICY: ReconnectPolicy = {
  // CHECK: Exact backoff, interval, and retry cap are NOT SHOWN in the contract
  // (defined in `../../lib/supervisorConnection`). Tune these defaults when integrating.
  initialDelayMs: 1_000,
  maxDelayMs: 30_000,
  maxRetries: 10,
};

export const DEFAULT_REQUEST_TIMEOUT_MS = 10_000;

export function getUnavailableMessage(
  access: "viewOnly" | "unsupported",
  translator: Translator = defaultEnglishTranslator,
): string {
  if (access === "viewOnly") {
    return translator.tr(
      "This device can only view that computer. Automations and project decisions need control access.",
      "이 기기는 그 컴퓨터를 보기만 할 수 있습니다. 예약 작업과 프로젝트 결정에는 제어 권한이 필요합니다.",
    );
  }
  return translator.tr(
    "Update Ferryx on that computer to manage automations and project decisions from here.",
    "여기서 예약 작업과 프로젝트 결정을 관리하려면 그 컴퓨터의 Ferryx를 업데이트하세요.",
  );
}

export function decodeResponseBody(
  body: string | Uint8Array,
  utf8Decoder: Utf8Decoder,
): unknown {
  const text = typeof body === "string" ? body : utf8Decoder.decode(body);
  if (text === "") {
    return undefined;
  }
  try {
    return JSON.parse(text);
  } catch (error: unknown) {
    if (error instanceof SyntaxError) {
      return text;
    }
    throw error;
  }
}

export function parseRefusal(
  status: number,
  decodedBody: unknown,
  translator: Translator = defaultEnglishTranslator,
): SupervisorRefusal {
  const errorObj =
    isRecord(decodedBody) && isRecord(decodedBody["error"])
      ? decodedBody["error"]
      : undefined;

  const code =
    errorObj !== undefined && typeof errorObj["code"] === "string"
      ? errorObj["code"]
      : "HTTP_ERROR";

  const fallbackMessage = translator.tr(
    `Request failed (${status})`,
    `요청에 실패했습니다 (${status})`,
  );
  const message =
    errorObj !== undefined && typeof errorObj["message"] === "string"
      ? errorObj["message"]
      : fallbackMessage;

  return { code, message };
}

export function isRetryableHttpStatus(status: number): boolean {
  // CHECK: Contract flags as a defect that original PhoneSupervisorSettings.tsx classified every
  // non-2xx (including 401/403/404) as retryable "offline". Here only 408, 429, and 5xx trigger
  // reconnect retries; 4xx auth/not-found errors remain in "offline" state with retryable: false
  // so the 5-state Access union is preserved without infinite retry loops.
  return status === 408 || status === 429 || status >= 500;
}

export type CapabilitiesParseOutcome =
  | { readonly access: "ready" }
  | { readonly access: "viewOnly" }
  | { readonly access: "unsupported" }
  | {
      readonly access: "offline";
      readonly error: unknown;
      readonly retryable: boolean;
    };

export function parseCapabilitiesResponse(
  res: SupervisorFetchResponse,
  utf8Decoder: Utf8Decoder,
  translator: Translator = defaultEnglishTranslator,
): CapabilitiesParseOutcome {
  const decoded = decodeResponseBody(res.body, utf8Decoder);
  if (res.status < 200 || res.status >= 300) {
    const bodyError =
      isRecord(decoded) && decoded["error"] !== undefined
        ? decoded["error"]
        : parseRefusal(res.status, decoded, translator);
    return {
      access: "offline",
      error: bodyError,
      retryable: isRetryableHttpStatus(res.status),
    };
  }

  if (isRecord(decoded)) {
    // Ordering rule: permission === "view" is checked before capabilities.
    if (decoded["permission"] === "view") {
      return { access: "viewOnly" };
    }
    const caps = decoded["capabilities"];
    if (
      Array.isArray(caps) &&
      caps.includes(SUPERVISOR_SETTINGS_CAPABILITY)
    ) {
      return { access: "ready" };
    }
  }
  return { access: "unsupported" };
}

export function parseCronReply(
  res: SupervisorFetchResponse,
  method: string,
  path: string,
  utf8Decoder: Utf8Decoder,
  translator: Translator = defaultEnglishTranslator,
): HubCronIpcReply {
  const decoded = decodeResponseBody(res.body, utf8Decoder);
  if (res.status < 200 || res.status >= 300) {
    return {
      status: res.status,
      value: parseRefusal(res.status, decoded, translator),
    };
  }

  if (!isRecord(decoded) || typeof decoded["status"] !== "number") {
    // CHECK: Contract flags asymmetric error handling where malformed 2xx threw raw Error.
    // Returning a structured 502 HubCronIpcReply keeps the cron client contract uniform.
    return {
      status: 502,
      value: {
        code: "INVALID_CRON_RESPONSE",
        message: `Invalid hub cron response for ${method} ${path}`,
      } satisfies SupervisorRefusal,
    };
  }

  return {
    status: decoded["status"],
    value: decoded["value"],
  };
}

export function enqueueCoalescedMutation(
  queue: readonly PendingProjectMemoryMutation[],
  mutation: PendingProjectMemoryMutation,
): readonly PendingProjectMemoryMutation[] {
  const existingIndex = queue.findIndex(
    (item) => item.repoIdentity === mutation.repoIdentity,
  );
  if (existingIndex === -1) {
    return [...queue, mutation];
  }
  return queue.map((item, idx) =>
    idx === existingIndex ? mutation : item,
  );
}

export function dequeueMatchingMutation(
  queue: readonly PendingProjectMemoryMutation[],
  repoIdentity: string,
  enabled: boolean,
): readonly PendingProjectMemoryMutation[] {
  return queue.filter(
    (item) =>
      !(item.repoIdentity === repoIdentity && item.enabled === enabled),
  );
}

export function createInitialPhoneSupervisorSettingsState<
  TRow = ProjectMemoryRow,
>(): PhoneSupervisorSettingsState<TRow> {
  return {
    access: "checking",
    offlineError: undefined,
    retryableOffline: false,
    retryAttempt: 0,
    projectMemoryRows: [],
    pendingProjectMemoryQueue: [],
    flushingQueue: false,
  };
}

export function phoneSupervisorSettingsReducer<TRow = ProjectMemoryRow>(
  state: PhoneSupervisorSettingsState<TRow>,
  action: PhoneSupervisorSettingsAction<TRow>,
): PhoneSupervisorSettingsState<TRow> {
  switch (action.type) {
    case "CHECK_START":
      return {
        ...state,
        access: "checking",
        offlineError: undefined,
        retryableOffline: false,
        retryAttempt: 0,
      };
    case "SET_ACCESS_READY":
      return {
        ...state,
        access: "ready",
        offlineError: undefined,
        retryableOffline: false,
        retryAttempt: 0,
      };
    case "SET_ACCESS_VIEW_ONLY":
      return {
        ...state,
        access: "viewOnly",
        offlineError: undefined,
        retryableOffline: false,
        retryAttempt: 0,
      };
    case "SET_ACCESS_UNSUPPORTED":
      return {
        ...state,
        access: "unsupported",
        offlineError: undefined,
        retryableOffline: false,
        retryAttempt: 0,
      };
    case "SET_ACCESS_OFFLINE":
      return {
        ...state,
        access: "offline",
        offlineError: action.error,
        retryableOffline: action.retryable,
      };
    case "INCREMENT_RETRY_ATTEMPT":
      return {
        ...state,
        retryAttempt: state.retryAttempt + 1,
      };
    case "SET_PROJECT_MEMORY_ROWS":
      return {
        ...state,
        projectMemoryRows: [...action.rows],
      };
    case "ENQUEUE_PROJECT_MEMORY":
      return {
        ...state,
        pendingProjectMemoryQueue: enqueueCoalescedMutation(
          state.pendingProjectMemoryQueue,
          { repoIdentity: action.repoIdentity, enabled: action.enabled },
        ),
      };
    case "DEQUEUE_PROJECT_MEMORY":
      return {
        ...state,
        pendingProjectMemoryQueue: dequeueMatchingMutation(
          state.pendingProjectMemoryQueue,
          action.repoIdentity,
          action.enabled,
        ),
      };
    case "SET_FLUSHING_QUEUE":
      return {
        ...state,
        flushingQueue: action.flushing,
      };
  }
}

export class RequestTimeoutError extends Error {
  readonly code = "REQUEST_TIMEOUT";
  constructor(timeoutMs: number) {
    super(`Request timed out after ${timeoutMs}ms`);
    this.name = "RequestTimeoutError";
  }
}

function withTimeout<T>(
  promise: Promise<T>,
  timeoutMs: number,
  clock: Clock,
): Promise<T> {
  return new Promise<T>((resolve, reject) => {
    let settled = false;
    const handle = clock.setTimeout(() => {
      if (!settled) {
        settled = true;
        reject(new RequestTimeoutError(timeoutMs));
      }
    }, timeoutMs);

    promise.then(
      (value) => {
        if (!settled) {
          settled = true;
          clock.clearTimeout(handle);
          resolve(value);
        }
      },
      (err: unknown) => {
        if (!settled) {
          settled = true;
          clock.clearTimeout(handle);
          reject(err);
        }
      },
    );
  });
}

function postJson(payload: unknown): SupervisorFetchInit {
  return {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(payload),
  };
}

export interface PhoneSupervisorSettingsControllerOptions<
  TRow = ProjectMemoryRow,
> {
  readonly fetchLike: SupervisorFetch;
  readonly clock: Clock;
  readonly utf8Decoder: Utf8Decoder;
  readonly projectMemoryParser: ProjectMemoryParser<TRow>;
  readonly translator?: Translator;
  readonly logger?: Logger;
  readonly reconnectPolicy?: ReconnectPolicy;
  readonly requestTimeoutMs?: number;
}

export class PhoneSupervisorSettingsController<TRow = ProjectMemoryRow> {
  private state: PhoneSupervisorSettingsState<TRow>;
  private fetchLike: SupervisorFetch;
  private readonly clock: Clock;
  private readonly utf8Decoder: Utf8Decoder;
  private readonly projectMemoryParser: ProjectMemoryParser<TRow>;
  private readonly translator: Translator;
  private readonly logger: Logger | undefined;
  private readonly reconnectPolicy: ReconnectPolicy;
  private readonly requestTimeoutMs: number;
  private readonly listeners = new Set<
    (state: PhoneSupervisorSettingsState<TRow>) => void
  >();

  /** Monotonic generation incremented on transport swap or dispose to drop stale completions. */
  private generation = 0;
  private disposed = false;
  private retryTimer: TimerHandle | null = null;
  private readonly inFlightProjectMemory = new Map<
    string,
    { readonly enabled: boolean; readonly promise: Promise<Result<readonly TRow[], SupervisorRefusal>> }
  >();

  constructor(options: PhoneSupervisorSettingsControllerOptions<TRow>) {
    this.fetchLike = options.fetchLike;
    this.clock = options.clock;
    this.utf8Decoder = options.utf8Decoder;
    this.projectMemoryParser = options.projectMemoryParser;
    this.translator = options.translator ?? defaultEnglishTranslator;
    this.logger = options.logger;
    this.reconnectPolicy = options.reconnectPolicy ?? DEFAULT_RECONNECT_POLICY;
    this.requestTimeoutMs =
      options.requestTimeoutMs ?? DEFAULT_REQUEST_TIMEOUT_MS;
    this.state = createInitialPhoneSupervisorSettingsState<TRow>();
  }

  getState(): PhoneSupervisorSettingsState<TRow> {
    return this.state;
  }

  subscribe(
    listener: (state: PhoneSupervisorSettingsState<TRow>) => void,
  ): () => void {
    this.listeners.add(listener);
    return () => {
      this.listeners.delete(listener);
    };
  }

  setTransport(nextFetch: SupervisorFetch): Promise<void> {
    this.fetchLike = nextFetch;
    this.generation += 1;
    this.clearRetryTimer();
    this.inFlightProjectMemory.clear();
    return this.checkAccess();
  }

  async checkAccess(): Promise<void> {
    if (this.disposed) {
      return;
    }
    const gen = this.generation;
    this.clearRetryTimer();
    this.dispatch({ type: "CHECK_START" });
    await this.runReadAccess(gen);
  }

  async listProjectMemory(): Promise<Result<readonly TRow[], SupervisorRefusal>> {
    if (this.disposed) {
      return {
        ok: false,
        error: { code: "DISPOSED", message: "Controller disposed" },
      };
    }
    const gen = this.generation;
    try {
      const res = await withTimeout(
        this.fetchLike(PROJECT_MEMORY_PATH),
        this.requestTimeoutMs,
        this.clock,
      );
      if (!this.isCurrent(gen)) {
        return {
          ok: false,
          error: { code: "STALE_TRANSPORT", message: "Transport changed" },
        };
      }
      const decoded = decodeResponseBody(res.body, this.utf8Decoder);
      if (res.status < 200 || res.status >= 300) {
        return {
          ok: false,
          error: parseRefusal(res.status, decoded, this.translator),
        };
      }
      const rows = this.projectMemoryParser.parseProjectMemory(decoded);
      this.dispatch({ type: "SET_PROJECT_MEMORY_ROWS", rows });
      return { ok: true, value: rows };
    } catch (error: unknown) {
      return {
        ok: false,
        error: this.networkErrorToRefusal(error),
      };
    }
  }

  async setProjectMemory(
    repoIdentity: string,
    enabled: boolean,
  ): Promise<Result<readonly TRow[], SupervisorRefusal>> {
    if (this.disposed) {
      return {
        ok: false,
        error: { code: "DISPOSED", message: "Controller disposed" },
      };
    }

    // If currently offline, enqueue coalesced mutation and return queued error.
    if (this.state.access === "offline") {
      this.dispatch({
        type: "ENQUEUE_PROJECT_MEMORY",
        repoIdentity,
        enabled,
      });
      return {
        ok: false,
        error: {
          code: "OFFLINE_QUEUED",
          message: this.translator.tr(
            "Offline: change queued until reconnected.",
            "오프라인 상태입니다. 다시 연결되면 변경 사항이 전송됩니다.",
          ),
        },
      };
    }

    // Idempotent double-tap deduplication: reuse identical in-flight request.
    const existing = this.inFlightProjectMemory.get(repoIdentity);
    if (existing !== undefined && existing.enabled === enabled) {
      return existing.promise;
    }

    const gen = this.generation;
    const sendPromise = this.executeSetProjectMemory(gen, repoIdentity, enabled);
    this.inFlightProjectMemory.set(repoIdentity, {
      enabled,
      promise: sendPromise,
    });

    try {
      return await sendPromise;
    } finally {
      const current = this.inFlightProjectMemory.get(repoIdentity);
      if (current !== undefined && current.promise === sendPromise) {
        this.inFlightProjectMemory.delete(repoIdentity);
      }
    }
  }

  async callCron(
    method: string,
    path: string,
    body?: unknown,
  ): Promise<HubCronIpcReply> {
    if (this.disposed) {
      return {
        status: 0,
        value: {
          code: "DISPOSED",
          message: "Controller disposed",
        } satisfies SupervisorRefusal,
      };
    }
    try {
      const res = await withTimeout(
        this.fetchLike(CRON_PATH, postJson({ method, path, body })),
        this.requestTimeoutMs,
        this.clock,
      );
      return parseCronReply(res, method, path, this.utf8Decoder, this.translator);
    } catch (error: unknown) {
      // CHECK: Contract notes original phoneCronClient let network throws escape while
      // returning `{ status, value }` for non-2xx. Here network/timeout errors also return
      // `{ status: 0, value: SupervisorRefusal }` for a consistent error contract.
      return {
        status: 0,
        value: this.networkErrorToRefusal(error),
      };
    }
  }

  async flushProjectMemoryQueue(): Promise<void> {
    if (
      this.disposed ||
      this.state.flushingQueue ||
      this.state.access !== "ready" ||
      this.state.pendingProjectMemoryQueue.length === 0
    ) {
      return;
    }

    const gen = this.generation;
    this.dispatch({ type: "SET_FLUSHING_QUEUE", flushing: true });
    try {
      while (
        this.isCurrent(gen) &&
        this.state.access === "ready" &&
        this.state.pendingProjectMemoryQueue.length > 0
      ) {
        const nextItem = this.state.pendingProjectMemoryQueue[0];
        if (nextItem === undefined) {
          break;
        }
        const result = await this.executeSetProjectMemory(
          gen,
          nextItem.repoIdentity,
          nextItem.enabled,
          /* enqueueOnNetworkFailure */ false,
        );
        if (!this.isCurrent(gen)) {
          break;
        }
        if (result.ok) {
          this.dispatch({
            type: "DEQUEUE_PROJECT_MEMORY",
            repoIdentity: nextItem.repoIdentity,
            enabled: nextItem.enabled,
          });
        } else if (result.error.code === "NETWORK_ERROR" || result.error.code === "REQUEST_TIMEOUT") {
          // Stop flushing and transition to offline retry; keep item queued.
          this.enterOffline(gen, result.error, true);
          break;
        } else {
          // Non-network refusal (e.g. 4xx): drop failing item so queue does not deadlock.
          this.dispatch({
            type: "DEQUEUE_PROJECT_MEMORY",
            repoIdentity: nextItem.repoIdentity,
            enabled: nextItem.enabled,
          });
        }
      }
    } finally {
      if (this.isCurrent(gen)) {
        this.dispatch({ type: "SET_FLUSHING_QUEUE", flushing: false });
      }
    }
  }

  dispose(): void {
    this.disposed = true;
    this.generation += 1;
    this.clearRetryTimer();
    this.inFlightProjectMemory.clear();
    this.listeners.clear();
  }

  private async runReadAccess(gen: number): Promise<void> {
    let outcome: CapabilitiesParseOutcome;
    try {
      const res = await withTimeout(
        this.fetchLike(CAPABILITIES_PATH),
        this.requestTimeoutMs,
        this.clock,
      );
      if (!this.isCurrent(gen)) {
        return;
      }
      outcome = parseCapabilitiesResponse(
        res,
        this.utf8Decoder,
        this.translator,
      );
    } catch (error: unknown) {
      if (!this.isCurrent(gen)) {
        return;
      }
      this.logger?.warn("supervisor settings: capabilities unreadable", error);
      outcome = { access: "offline", error, retryable: true };
    }

    switch (outcome.access) {
      case "ready":
        this.clearRetryTimer();
        this.dispatch({ type: "SET_ACCESS_READY" });
        void this.flushProjectMemoryQueue();
        return;
      case "viewOnly":
        this.clearRetryTimer();
        this.dispatch({ type: "SET_ACCESS_VIEW_ONLY" });
        return;
      case "unsupported":
        this.clearRetryTimer();
        this.dispatch({ type: "SET_ACCESS_UNSUPPORTED" });
        return;
      case "offline":
        this.enterOffline(gen, outcome.error, outcome.retryable);
        return;
    }
  }

  private enterOffline(gen: number, error: unknown, retryable: boolean): void {
    if (!this.isCurrent(gen)) {
      return;
    }
    this.dispatch({
      type: "SET_ACCESS_OFFLINE",
      error,
      retryable,
    });
    if (retryable) {
      this.scheduleReconnectRetry(gen);
    } else {
      this.clearRetryTimer();
    }
  }

  private scheduleReconnectRetry(gen: number): void {
    this.clearRetryTimer();
    if (
      !this.isCurrent(gen) ||
      this.state.retryAttempt >= this.reconnectPolicy.maxRetries
    ) {
      return;
    }
    const delay = Math.min(
      this.reconnectPolicy.initialDelayMs * 2 ** this.state.retryAttempt,
      this.reconnectPolicy.maxDelayMs,
    );
    this.retryTimer = this.clock.setTimeout(() => {
      this.retryTimer = null;
      if (!this.isCurrent(gen) || this.state.access !== "offline") {
        return;
      }
      this.dispatch({ type: "INCREMENT_RETRY_ATTEMPT" });
      void this.runReadAccess(gen);
    }, delay);
  }

  private async executeSetProjectMemory(
    gen: number,
    repoIdentity: string,
    enabled: boolean,
    enqueueOnNetworkFailure = true,
  ): Promise<Result<readonly TRow[], SupervisorRefusal>> {
    try {
      const res = await withTimeout(
        this.fetchLike(
          PROJECT_MEMORY_PATH,
          postJson({ repoIdentity, enabled }),
        ),
        this.requestTimeoutMs,
        this.clock,
      );
      if (!this.isCurrent(gen)) {
        return {
          ok: false,
          error: { code: "STALE_TRANSPORT", message: "Transport changed" },
        };
      }
      const decoded = decodeResponseBody(res.body, this.utf8Decoder);
      if (res.status < 200 || res.status >= 300) {
        return {
          ok: false,
          error: parseRefusal(res.status, decoded, this.translator),
        };
      }
      const rows = this.projectMemoryParser.parseProjectMemory(decoded);
      this.dispatch({ type: "SET_PROJECT_MEMORY_ROWS", rows });
      return { ok: true, value: rows };
    } catch (error: unknown) {
      const refusal = this.networkErrorToRefusal(error);
      if (enqueueOnNetworkFailure && this.isCurrent(gen)) {
        this.dispatch({
          type: "ENQUEUE_PROJECT_MEMORY",
          repoIdentity,
          enabled,
        });
        this.enterOffline(gen, error, true);
      }
      return { ok: false, error: refusal };
    }
  }

  private networkErrorToRefusal(error: unknown): SupervisorRefusal {
    if (error instanceof RequestTimeoutError) {
      return {
        code: "REQUEST_TIMEOUT",
        message: error.message,
      };
    }
    return {
      code: "NETWORK_ERROR",
      message: error instanceof Error ? error.message : "Network error",
    };
  }

  private isCurrent(gen: number): boolean {
    return !this.disposed && this.generation === gen;
  }

  private clearRetryTimer(): void {
    if (this.retryTimer !== null) {
      this.clock.clearTimeout(this.retryTimer);
      this.retryTimer = null;
    }
  }

  private dispatch(action: PhoneSupervisorSettingsAction<TRow>): void {
    const next = phoneSupervisorSettingsReducer(this.state, action);
    if (next !== this.state) {
      this.state = next;
      for (const listener of this.listeners) {
        try {
          listener(this.state);
        } catch {
          // Isolate listener failures.
        }
      }
    }
  }
}
