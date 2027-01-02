import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { StyleSheet, View } from "react-native";

import { Button } from "../../ui/Button";
import { EmptyState } from "../../ui/EmptyState";
import { ErrorNote } from "../../ui/ErrorNote";
import { Loading } from "../../ui/Loading";
import { RowGroup, SwitchRow } from "../../ui/Row";
import { Screen } from "../../ui/Screen";
import { Status } from "../../ui/Status";
import type {
  HubCronIpcReply,
  PhoneCronClient,
  ProjectMemoryActions,
  ProjectMemoryRow,
  SupervisorAccessState,
  SupervisorFetch,
  SupervisorFetchInit,
  SupervisorFetchResponse,
  SupervisorRefusal,
  SupervisorSettingsScreenProps,
  SupervisorSettingsStrings,
  TranslateFn,
} from "./types";

export const SUPERVISOR_SETTINGS_CAPABILITY = "supervisorSettingsV1";
export const CAPABILITIES_PATH = "/api/v1/capabilities";
export const PROJECT_MEMORY_PATH = "/api/v1/supervisor/project-memory";
export const CRON_PATH = "/api/v1/supervisor/cron";

const defaultTr: TranslateFn = (en) => en;

function buildDefaultStrings(tr: TranslateFn): SupervisorSettingsStrings {
  return {
    checkingLabel: tr("Checking computer capabilities", "컴퓨터 기능을 확인하는 중"),
    slowMessage: tr("Still connecting to that computer…", "그 컴퓨터에 연결하는 중입니다…"),
    offlineTitle: tr("Reconnecting", "다시 연결하는 중"),
    offlineStatus: tr("Offline", "오프라인"),
    viewOnly: tr(
      "This device can only view that computer. Automations and project decisions need control access.",
      "이 기기는 그 컴퓨터를 보기만 할 수 있습니다. 예약 작업과 프로젝트 결정에는 제어 권한이 필요합니다.",
    ),
    unsupported: tr(
      "Update Ferryx on that computer to manage automations and project decisions from here.",
      "여기서 예약 작업과 프로젝트 결정을 관리하려면 그 컴퓨터의 Ferryx를 업데이트하세요.",
    ),
    retryLabel: tr("Try again", "다시 시도"),
    projectMemoryTitle: tr("Project memory", "프로젝트 메모리"),
    projectMemoryEmpty: tr("No projects available.", "사용 가능한 프로젝트가 없습니다."),
    automationsTitle: tr("Automations", "예약 작업"),
    automationsEmpty: tr("Automations panel is not attached.", "예약 작업 패널이 연결되지 않았습니다."),
    requestFailed: (status) => tr(`Request failed (${status})`, `요청에 실패했습니다 (${status})`),
    invalidCronReply: (method, path) =>
      tr(`Invalid hub cron response for ${method} ${path}`, `${method} ${path}에 대한 잘못된 예약 작업 응답입니다`),
  };
}

export function decodeResponseBody(res: SupervisorFetchResponse): unknown {
  const text = typeof res.body === "string" ? res.body : new TextDecoder().decode(res.body);
  if (text === "") return undefined;
  try {
    return JSON.parse(text) as unknown;
  } catch (err: unknown) {
    if (err instanceof SyntaxError) return text;
    throw err;
  }
}

function extractRefusal(res: SupervisorFetchResponse, requestFailed: (status: number) => string): SupervisorRefusal {
  const decoded = decodeResponseBody(res);
  const bodyError =
    typeof decoded === "object" && decoded !== null && "error" in decoded
      ? (decoded as { error?: unknown }).error
      : undefined;
  const errObj = typeof bodyError === "object" && bodyError !== null ? (bodyError as Record<string, unknown>) : undefined;
  return {
    code: typeof errObj?.code === "string" ? errObj.code : "HTTP_ERROR",
    message: typeof errObj?.message === "string" ? errObj.message : requestFailed(res.status),
  };
}

function postJson(payload: unknown): SupervisorFetchInit {
  return {
    method: "POST",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(payload),
  };
}

function defaultParseProjectMemory(decoded: unknown): readonly ProjectMemoryRow[] {
  if (!Array.isArray(decoded)) return [];
  return decoded
    .filter((item): item is Record<string, unknown> => typeof item === "object" && item !== null)
    .filter((item) => typeof item.repoIdentity === "string" && typeof item.enabled === "boolean")
    .map((item) => ({
      repoIdentity: item.repoIdentity as string,
      label: typeof item.label === "string" ? item.label : undefined,
      enabled: item.enabled as boolean,
    }));
}

export async function readSupervisorAccess(
  fetchLike: SupervisorFetch,
  requestFailed: (status: number) => string,
): Promise<SupervisorAccessState> {
  let res: SupervisorFetchResponse;
  try {
    res = await fetchLike(CAPABILITIES_PATH);
  } catch (error: unknown) {
    return { access: "offline", error };
  }

  // CHECK: Contract classified every non-2xx from `/api/v1/capabilities` as "offline".
  // Separating HTTP errors (401/403/404/500) into an "error" state avoids infinite offline retries.
  if (res.status < 200 || res.status >= 300) {
    return { access: "error", refusal: extractRefusal(res, requestFailed) };
  }

  const decoded = decodeResponseBody(res);
  const doc = typeof decoded === "object" && decoded !== null ? (decoded as Record<string, unknown>) : undefined;

  // Ordering rule: check `permission === "view"` before `capabilities.includes("supervisorSettingsV1")`.
  if (doc?.permission === "view") {
    return { access: "viewOnly" };
  }
  if (Array.isArray(doc?.capabilities) && doc.capabilities.includes(SUPERVISOR_SETTINGS_CAPABILITY)) {
    return { access: "ready" };
  }
  return { access: "unsupported" };
}

export function createPhoneProjectMemoryActions(
  fetchLike: SupervisorFetch,
  requestFailed: (status: number) => string,
  parse: (decoded: unknown) => readonly ProjectMemoryRow[] = defaultParseProjectMemory,
): ProjectMemoryActions {
  const parseOrThrow = (res: SupervisorFetchResponse): readonly ProjectMemoryRow[] => {
    if (res.status < 200 || res.status >= 300) {
      throw extractRefusal(res, requestFailed);
    }
    return parse(decodeResponseBody(res));
  };

  return {
    list: async () => parseOrThrow(await fetchLike(PROJECT_MEMORY_PATH)),
    set: async (repoIdentity, enabled) => parseOrThrow(await fetchLike(PROJECT_MEMORY_PATH, postJson({ repoIdentity, enabled }))),
  };
}

export function createPhoneCronClient(
  fetchLike: SupervisorFetch,
  strings: Pick<SupervisorSettingsStrings, "requestFailed" | "invalidCronReply">,
): PhoneCronClient {
  return {
    request: async (method, path, body): Promise<HubCronIpcReply> => {
      const res = await fetchLike(CRON_PATH, postJson({ method, path, body }));
      if (res.status < 200 || res.status >= 300) {
        return { status: res.status, value: extractRefusal(res, strings.requestFailed) };
      }
      const reply = decodeResponseBody(res);
      // CHECK: Contract throws raw Error on malformed 2xx cron reply while returning `{ status, value }`
      // on non-2xx. Preserving the throw here per contract; consider unifying with `SupervisorRefusal`.
      if (typeof reply !== "object" || reply === null || typeof (reply as { status?: unknown }).status !== "number") {
        throw new Error(strings.invalidCronReply(method, path));
      }
      const typed = reply as { status: number; value?: unknown };
      return { status: typed.status, value: typed.value };
    },
  };
}

/**
 * Native Phone Supervisor Settings screen.
 * Fixes contract defects: loading indicator instead of `null` during "checking",
 * unmount and stale-`fetchLike` guard on reconnect retries, separates HTTP errors
 * from network offline, and localizes fallback HTTP error messages.
 */
export function SupervisorSettingsScreen({
  fetchLike,
  offline = false,
  parseProjectMemory,
  useReconnectRetry,
  renderProjectMemory,
  renderAutomations,
  renderReconnecting,
  tr = defaultTr,
  strings: stringOverrides,
}: SupervisorSettingsScreenProps) {
  const copy: SupervisorSettingsStrings = useMemo(
    () => ({
      ...buildDefaultStrings(tr),
      ...stringOverrides,
    }),
    [tr, stringOverrides],
  );

  const [accessState, setAccessState] = useState<SupervisorAccessState>(
    offline ? { access: "offline", error: null } : { access: "checking" },
  );

  // Generation counter guards both initial load and reconnect retries against unmount or `fetchLike` swaps.
  const runIdRef = useRef<number>(0);

  const runCheck = useCallback(() => {
    if (offline) {
      setAccessState({ access: "offline", error: null });
      return;
    }
    const currentRun = ++runIdRef.current;
    setAccessState({ access: "checking" });
    void readSupervisorAccess(fetchLike, copy.requestFailed).then((next) => {
      if (runIdRef.current === currentRun) {
        setAccessState(next);
      }
    });
  }, [fetchLike, offline, copy.requestFailed]);

  useEffect(() => {
    runCheck();
    return () => {
      runIdRef.current += 1;
    };
  }, [runCheck]);

  const reconnectRetryCallback = useCallback(() => {
    if (offline) return;
    const currentRun = ++runIdRef.current;
    void readSupervisorAccess(fetchLike, copy.requestFailed).then((next) => {
      if (runIdRef.current === currentRun) {
        setAccessState(next);
      }
    });
  }, [fetchLike, offline, copy.requestFailed]);

  // CHECK: `useReconnectRetry` is injected because `supervisorConnection` source is not shown.
  useReconnectRetry?.(accessState.access === "offline" && !offline, reconnectRetryCallback);

  const projectMemory = useMemo(
    () => createPhoneProjectMemoryActions(fetchLike, copy.requestFailed, parseProjectMemory),
    [fetchLike, copy.requestFailed, parseProjectMemory],
  );

  const cronClient = useMemo(
    () => createPhoneCronClient(fetchLike, copy),
    [fetchLike, copy],
  );

  // CHECK: Contract rendered `null` during "checking"; showing `<Loading>` avoids a blank screen.
  if (accessState.access === "checking") {
    return (
      <Screen testID="phone-supervisor-settings-loading">
        <Loading label={copy.checkingLabel} />
      </Screen>
    );
  }

  if (accessState.access === "offline") {
    return (
      <Screen testID="phone-supervisor-settings-offline">
        {renderReconnecting ? (
          renderReconnecting({ error: accessState.error, onRetry: runCheck })
        ) : (
          <View style={styles.offlineContainer}>
            <View style={styles.statusRow}>
              <Status kind="offline" label={copy.offlineStatus} />
            </View>
            <ErrorNote message={copy.slowMessage} action={{ label: copy.retryLabel, onPress: runCheck }} />
          </View>
        )}
      </Screen>
    );
  }

  if (accessState.access === "error") {
    return (
      <Screen testID="phone-supervisor-settings-error">
        <ErrorNote message={accessState.refusal.message} action={{ label: copy.retryLabel, onPress: runCheck }} />
      </Screen>
    );
  }

  if (accessState.access === "viewOnly" || accessState.access === "unsupported") {
    const message = accessState.access === "viewOnly" ? copy.viewOnly : copy.unsupported;
    return (
      <Screen testID="phone-supervisor-settings-screen">
        <View
          testID="phone-supervisor-settings-unavailable"
          accessibilityLiveRegion="polite"
        >
          <EmptyState title={message} />
        </View>
      </Screen>
    );
  }

  return (
    <Screen testID="phone-supervisor-settings">
      <View style={styles.readyStack}>
        <View testID="phone-supervisor-project-memory">
          {renderProjectMemory ? (
            renderProjectMemory(projectMemory)
          ) : (
            <DefaultProjectMemoryList actions={projectMemory} copy={copy} />
          )}
        </View>
        <View testID="phone-supervisor-automations">
          {renderAutomations ? (
            renderAutomations(cronClient)
          ) : (
            <EmptyState title={copy.automationsTitle} message={copy.automationsEmpty} />
          )}
        </View>
      </View>
    </Screen>
  );
}

/** Minimal fallback list using shown `SwitchRow` / `RowGroup` when `renderProjectMemory` is not injected. */
function DefaultProjectMemoryList({
  actions,
  copy,
}: {
  readonly actions: ProjectMemoryActions;
  readonly copy: SupervisorSettingsStrings;
}) {
  const [rows, setRows] = useState<readonly ProjectMemoryRow[] | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [busyRepo, setBusyRepo] = useState<string | null>(null);
  const mountedRef = useRef(true);

  const load = useCallback(async () => {
    setError(null);
    try {
      const next = await actions.list();
      if (mountedRef.current) setRows(next);
    } catch (err: unknown) {
      if (!mountedRef.current) return;
      const msg =
        typeof err === "object" && err !== null && "message" in err && typeof (err as { message?: unknown }).message === "string"
          ? (err as { message: string }).message
          : copy.requestFailed(500);
      setError(msg);
      setRows([]);
    }
  }, [actions, copy]);

  useEffect(() => {
    mountedRef.current = true;
    void load();
    return () => {
      mountedRef.current = false;
    };
  }, [load]);

  const toggle = async (repoIdentity: string, enabled: boolean) => {
    if (busyRepo !== null) return;
    setBusyRepo(repoIdentity);
    setError(null);
    try {
      const next = await actions.set(repoIdentity, enabled);
      if (mountedRef.current) setRows(next);
    } catch (err: unknown) {
      if (!mountedRef.current) return;
      const msg =
        typeof err === "object" && err !== null && "message" in err && typeof (err as { message?: unknown }).message === "string"
          ? (err as { message: string }).message
          : copy.requestFailed(500);
      setError(msg);
    } finally {
      if (mountedRef.current) setBusyRepo(null);
    }
  };

  if (rows === null) {
    return <Loading label={copy.projectMemoryTitle} inline />;
  }

  return (
    <View style={styles.memoryBlock}>
      {error ? (
        <ErrorNote message={error} action={{ label: copy.retryLabel, onPress: () => void load() }} />
      ) : null}
      {rows.length === 0 ? (
        <EmptyState title={copy.projectMemoryEmpty} />
      ) : (
        <RowGroup title={copy.projectMemoryTitle}>
          {rows.map((row) => (
            <SwitchRow
              key={row.repoIdentity}
              testID={`project-memory-${row.repoIdentity}`}
              title={row.label ?? row.repoIdentity}
              on={row.enabled}
              disabled={busyRepo !== null}
              onChange={(next) => void toggle(row.repoIdentity, next)}
            />
          ))}
        </RowGroup>
      )}
      {rows.length === 0 && error ? (
        <View style={styles.retryWrap}>
          <Button label={copy.retryLabel} onPress={() => void load()} wide />
        </View>
      ) : null}
    </View>
  );
}

const styles = StyleSheet.create({
  offlineContainer: { gap: 12 },
  statusRow: { paddingHorizontal: 16 },
  readyStack: { gap: 16 },
  memoryBlock: { gap: 12 },
  retryWrap: { paddingHorizontal: 16 },
});
