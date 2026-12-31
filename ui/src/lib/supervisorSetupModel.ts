// The supervisor setup readiness model shared by the desktop and the phone: the hub's
// SetupStatus (one shape for `cmd_supervisor_setup_status`, the snapshot's `setup` field and
// `GET /api/v1/supervisor/setup`), what it means for the person, and the next action to offer.
// Pure: no Tauri or transport imports, so the phone bundle can use it.
import { tr } from "../mail/app/i18n/language";
import { SUPERVISOR_SETUP_BANNER_DISMISSED_STORAGE_KEY } from "./storageKeys";
import { userFacingError } from "./userFacingError";

export const SETUP_NEXT_ACTIONS = [
  "unsupported_platform",
  "wait_core",
  "sign_in",
  "fix_core",
  "choose_model",
  "create_owner",
  "map_projects",
  "cutover",
  "import_memory",
  "adopt",
  "none",
] as const;

export type SetupNextAction = (typeof SETUP_NEXT_ACTIONS)[number];

export type SetupStatus = {
  /** The harness the supervisor core runs on, and whether it can take a turn. */
  core: { harness: string | null; available: boolean; reason: string | null; fallback: string | null };
  /** The model chosen for the core; null leaves it to the harness. */
  coreModel: string | null;
  modelRequired: boolean;
  signInRequired: boolean;
  fault: { code: string; message: string } | null;
  /** False when the core cannot run or work is stuck. */
  supervisorHealthy: boolean;
  owner: { supervisorId: string; ownerPrincipal: string } | null;
  projects: number;
  intake: {
    unifiedOpen: boolean;
    legacy: string;
    origin: string;
    legacyHistory: boolean;
  };
  autoCutover: boolean;
  memoryImport: { enabled: boolean; sessions: number; turns: number; lastAt: string | null };
  adoptable: number;
  nextAction: SetupNextAction;
};

/** What to tell the person about a refused setup call. */
export function setupErrorText(error: { code: string; message: string }): string {
  return userFacingError(error, {
    lead: tr("Couldn't update supervisor setup.", "수퍼바이저 설정을 업데이트하지 못했습니다."),
  });
}

/** One registered local project handed to setup for mapping. */
export type SetupProject = { name: string; path: string };

export type RunSetupOptions = { importMemory: boolean; projects: SetupProject[] };

/** A refusal keeps its wire code; the UI branches on `code`, never on the message. */
export type SetupCallError = { kind: "error"; code: string; message: string };
export type SetupCallResult = { kind: "ok"; status: SetupStatus } | SetupCallError;

export type AdoptAllRefusal = { lane: string; code: string; message: string };
export type AdoptAllResult = { kind: "ok"; adopted: string[]; refused: AdoptAllRefusal[] } | SetupCallError;

/** How a surface runs setup and adoption: the desktop through IPC, the phone over HTTP. */
export type SetupActions = {
  readonly run: (opts: RunSetupOptions) => Promise<SetupCallResult>;
  readonly adopt: () => Promise<AdoptAllResult>;
};

export type SetupReadiness = "ready" | "needs_setup" | "working" | "blocked" | "unknown";

export type SetupPrimary = "run_setup" | "adopt" | null;

export type SetupAction = {
  kind: SetupNextAction;
  label: string;
  description: string;
  primary: SetupPrimary;
};

function record(value: unknown): Record<string, unknown> | null {
  return value && typeof value === "object" && !Array.isArray(value) ? (value as Record<string, unknown>) : null;
}

function bool(value: unknown): boolean {
  return value === true;
}

function count(value: unknown): number {
  return typeof value === "number" && Number.isFinite(value) && value > 0 ? Math.floor(value) : 0;
}

function text(value: unknown, fallback = ""): string {
  return typeof value === "string" ? value : fallback;
}

function isNextAction(value: unknown): value is SetupNextAction {
  return typeof value === "string" && (SETUP_NEXT_ACTIONS as readonly string[]).includes(value);
}

/**
 * The hub's SetupStatus, or null when it is absent (an older daemon) or not understood (no
 * object, or a nextAction this build does not know). Null always reads as "unknown": never nag.
 */
export function normalizeSetupStatus(raw: unknown): SetupStatus | null {
  const value = record(raw);
  if (!value || !isNextAction(value.nextAction)) return null;
  const core = record(value.core);
  const fault = record(value.fault);
  const owner = record(value.owner);
  const intake = record(value.intake);
  const memory = record(value.memoryImport);
  return {
    core: {
      harness: text(core?.harness) || null,
      available: bool(core?.available),
      reason: text(core?.reason) || null,
      fallback: text(core?.fallback) || null,
    },
    coreModel: text(value.coreModel) || null,
    modelRequired: bool(value.modelRequired),
    signInRequired: bool(value.signInRequired),
    fault: fault ? { code: text(fault.code), message: text(fault.message) } : null,
    // An older daemon does not report it: unknown reads as healthy, so it never nags.
    supervisorHealthy: value.supervisorHealthy !== false,
    owner:
      owner && typeof owner.supervisorId === "string" && owner.supervisorId
        ? { supervisorId: owner.supervisorId, ownerPrincipal: text(owner.ownerPrincipal) }
        : null,
    projects: count(value.projects),
    intake: {
      unifiedOpen: bool(intake?.unifiedOpen),
      legacy: text(intake?.legacy),
      origin: text(intake?.origin),
      legacyHistory: bool(intake?.legacyHistory),
    },
    autoCutover: bool(value.autoCutover),
    memoryImport: {
      enabled: bool(memory?.enabled),
      sessions: count(memory?.sessions),
      turns: count(memory?.turns),
      lastAt: typeof memory?.lastAt === "string" && memory.lastAt ? memory.lastAt : null,
    },
    adoptable: count(value.adoptable),
    nextAction: value.nextAction,
  };
}

/** A setup answer as a call result; a status this build does not understand is an invalid response. */
export function setupStatusResult(raw: unknown): SetupCallResult {
  const status = normalizeSetupStatus(raw);
  return status ? { kind: "ok", status } : { kind: "error", code: "INVALID_RESPONSE", message: "Setup status is not understood by this version" };
}

/** Parses the adopt-all answer `{adopted, refused}`; anything else is an invalid response. */
export function parseAdoptAll(raw: unknown): AdoptAllResult {
  const value = record(raw);
  if (!value || !Array.isArray(value.adopted)) {
    return { kind: "error", code: "INVALID_RESPONSE", message: "Adopt response is not understood by this version" };
  }
  const refused = Array.isArray(value.refused) ? value.refused : [];
  return {
    kind: "ok",
    adopted: value.adopted.filter((lane): lane is string => typeof lane === "string"),
    refused: refused.flatMap((item) => {
      const row = record(item);
      if (!row || typeof row.lane !== "string") return [];
      return [{ lane: row.lane, code: text(row.code, "REFUSED") || "REFUSED", message: text(row.message) }];
    }),
  };
}

/** One line summarising an adopt-all answer. */
export function adoptSummary(result: Extract<AdoptAllResult, { kind: "ok" }>): string {
  const handed = result.adopted.length;
  const head =
    handed === 0
      ? tr("No jobs were handed over.", "넘긴 작업이 없습니다.")
      : tr(
          `Handed ${handed} job${handed === 1 ? "" : "s"} to the supervisor.`,
          `작업 ${handed}개를 수퍼바이저에 넘겼습니다.`,
        );
  if (result.refused.length === 0) return head;
  return tr(
    `${head} ${result.refused.length} could not be handed over.`,
    `${head} ${result.refused.length}개는 넘기지 못했습니다.`,
  );
}

/**
 * True after the person rolled the supervisor back. The hub then reports nextAction "none"; an
 * older daemon still says "cutover". Either way the rollback was deliberate, so setup must not
 * offer to finish it again: only `ferryx hub cutover` hands requests back.
 */
function isRolledBack(status: SetupStatus): boolean {
  return status.intake.origin === "rollback" && (status.nextAction === "none" || status.nextAction === "cutover");
}

/** What the setup state means for the person. Unknown (null) never asks for anything. */
export function readiness(status: SetupStatus | null): SetupReadiness {
  if (!status) return "unknown";
  switch (status.nextAction) {
    case "unsupported_platform":
    case "fix_core":
      return "blocked";
    case "sign_in":
    case "choose_model":
      return "needs_setup";
  }
  // A core that is failing its calls is blocked, whatever step would come next: nothing is
  // decided through it until it works again.
  if (!status.supervisorHealthy) return "blocked";
  switch (status.nextAction) {
    case "none":
      return "ready";
    case "wait_core":
    case "import_memory":
      return "working";
    case "create_owner":
    case "map_projects":
    case "adopt":
      return "needs_setup";
    case "cutover":
      return isRolledBack(status) ? "ready" : "needs_setup";
  }
}

/**
 * True once the supervisor runs on its own, or was deliberately rolled back. Earlier jobs
 * waiting for adoption are an offer, not unfinished setup, so onboarding counts them as done
 * (the banner still offers them).
 */
export function setupFinished(status: SetupStatus | null): boolean {
  if (status === null || !status.supervisorHealthy) return false;
  return status.nextAction === "none" || status.nextAction === "adopt" || isRolledBack(status);
}

/** True when a setup banner should ask: needs setup or blocked, never unknown, ready or working. */
export function setupNeedsAttention(status: SetupStatus | null): boolean {
  const state = readiness(status);
  return state === "needs_setup" || state === "blocked";
}

function jobs(n: number): string {
  return `${n} earlier job${n === 1 ? "" : "s"}`;
}

export type SetupChecklistRowId = "core" | "model" | "owner" | "projects" | "cutover" | "memory" | "earlier_jobs";

/** Done, waiting on something, cannot continue, or the one row in progress right now. */
export type SetupChecklistState = "done" | "pending" | "blocked" | "active";

export type SetupChecklistRow = {
  id: SetupChecklistRowId;
  label: string;
  state: SetupChecklistState;
  detail: string;
};

function plural(n: number, one: string, many = `${one}s`): string {
  return `${n} ${n === 1 ? one : many}`;
}

function coreRow(status: SetupStatus): SetupChecklistRow {
  const base = { id: "core" as const, label: tr("Supervisor core", "수퍼바이저 코어") };
  const { harness, available, fallback } = status.core;
  const answers = fallback ? tr(`; ${fallback} answers meanwhile`, `; 그동안 ${fallback}가 응답합니다`) : "";
  if (status.nextAction === "unsupported_platform") {
    return {
      ...base,
      state: "blocked",
      detail: tr("No supervisor core can run on this computer", "이 컴퓨터에서는 수퍼바이저 코어를 실행할 수 없습니다"),
    };
  }
  if (status.nextAction === "wait_core") return { ...base, state: "active", detail: tr("Starting", "시작하는 중") };
  if (status.signInRequired) {
    return {
      ...base,
      state: "blocked",
      detail: tr(`Sign in to ${harness ?? "the agent"}${answers}`, `${harness ?? "에이전트"}에 로그인하세요${answers}`),
    };
  }
  if (!available) return { ...base, state: "blocked", detail: tr(`Not available${answers}`, `사용할 수 없음${answers}`) };
  if (!status.supervisorHealthy) return { ...base, state: "blocked", detail: tr("Failing", "오류 발생") };
  return { ...base, state: "done", detail: harness ?? tr("Ready", "준비됨") };
}

function modelRow(status: SetupStatus): SetupChecklistRow {
  const base = { id: "model" as const, label: tr("Model", "모델") };
  if (status.modelRequired) return { ...base, state: "blocked", detail: tr("Choose a model", "모델을 선택하세요") };
  if (!status.core.available) {
    return { ...base, state: "pending", detail: status.coreModel ?? tr("Waits for the core", "코어 대기 중") };
  }
  return { ...base, state: "done", detail: status.coreModel ?? tr("The harness's default", "기본 모델") };
}

function cutoverRow(status: SetupStatus): SetupChecklistRow {
  const base = { id: "cutover" as const, label: tr("Cut over to the supervisor", "수퍼바이저로 전환") };
  const { unifiedOpen, legacy, legacyHistory, origin } = status.intake;
  if (unifiedOpen && legacy === "stopped") return { ...base, state: "done", detail: tr("Done", "완료") };
  // A fresh install has no earlier job runner to stop: open intake is the whole cutover.
  if (unifiedOpen && !legacyHistory) return { ...base, state: "done", detail: tr("Taking requests", "요청을 받는 중") };
  if (origin === "rollback") {
    return {
      ...base,
      state: "pending",
      detail: tr("Rolled back; it will not cut over on its own", "되돌려졌으며 자동으로 전환되지 않습니다"),
    };
  }
  if (status.autoCutover && !unifiedOpen) {
    return { ...base, state: "pending", detail: tr("waiting for the core", "코어 대기 중") };
  }
  if (unifiedOpen) {
    return { ...base, state: "pending", detail: tr("The earlier job runner is still on", "이전 작업 실행기가 아직 켜져 있습니다") };
  }
  return { ...base, state: "pending", detail: tr("Not yet", "아직 안 함") };
}

/**
 * Every setup stage as a checklist row, derived only from the SetupStatus. Memory import is
 * left out when it was not chosen. Only a stage the supervisor is working on right now is
 * "active"; every other row is done, pending or blocked.
 */
export function setupChecklist(status: SetupStatus): SetupChecklistRow[] {
  const rows: SetupChecklistRow[] = [
    coreRow(status),
    modelRow(status),
    status.owner
      ? { id: "owner", label: tr("Owner", "소유자"), state: "done", detail: status.owner.ownerPrincipal || status.owner.supervisorId }
      : { id: "owner", label: tr("Owner", "소유자"), state: "pending", detail: tr("Not set yet", "아직 설정되지 않음") },
    status.projects > 0
      ? { id: "projects", label: tr("Projects", "프로젝트"), state: "done", detail: tr(plural(status.projects, "project"), `프로젝트 ${status.projects}개`) }
      : { id: "projects", label: tr("Projects", "프로젝트"), state: "pending", detail: tr("None connected yet", "아직 연결된 프로젝트 없음") },
    cutoverRow(status),
  ];
  if (status.memoryImport.enabled) {
    const { sessions, turns, lastAt } = status.memoryImport;
    const importing = status.nextAction === "import_memory";
    rows.push(
      lastAt !== null
        ? {
            id: "memory",
            label: tr("Learned from your sessions", "세션에서 학습됨"),
            state: "done",
            detail: tr(`${plural(sessions, "session")}, ${plural(turns, "note")}`, `세션 ${sessions}개, 메모 ${turns}개`),
          }
        : {
            id: "memory",
            label: tr("Learned from your sessions", "세션에서 학습됨"),
            state: importing ? "active" : "pending",
            detail: importing ? tr("Reading what you typed", "입력한 내용을 읽는 중") : tr("Not yet", "아직 안 함"),
          },
    );
  }
  rows.push(
    status.adoptable > 0
      ? {
          id: "earlier_jobs",
          label: tr("Earlier jobs", "이전 작업"),
          state: "pending",
          detail: tr(`${status.adoptable} can be handed over`, `${status.adoptable}개 넘길 수 있음`),
        }
      : {
          id: "earlier_jobs",
          label: tr("Earlier jobs", "이전 작업"),
          state: "done",
          detail: tr("None waiting", "대기 중인 작업 없음"),
        },
  );
  return rows;
}

function faultDescription(status: SetupStatus): string {
  const lead = tr(
    "Nothing is decided automatically until it is fixed.",
    "문제가 해결될 때까지 자동으로 결정되지 않습니다.",
  );
  if (status.fault && (status.fault.code || status.fault.message)) {
    return userFacingError(status.fault, { lead });
  }
  return lead;
}

/** The one thing to tell (and offer) the person for this setup state. */
export function actionFor(status: SetupStatus): SetupAction {
  const kind = status.nextAction;
  const harness = status.core.harness ?? tr("the harness", "에이전트");
  switch (kind) {
    case "unsupported_platform":
      return {
        kind,
        label: tr("The supervisor can't run on this computer", "이 컴퓨터에서는 수퍼바이저를 실행할 수 없습니다"),
        description: tr(
          "No supervisor core runs here. Run it on a macOS or Linux computer.",
          "이 컴퓨터에서는 수퍼바이저 코어를 실행할 수 없습니다. macOS 또는 Linux 컴퓨터에서 실행하세요.",
        ),
        primary: null,
      };
    case "sign_in":
      return {
        kind,
        label: tr(`Sign in to ${harness}`, `${harness}에 로그인`),
        description: tr(
          `Sign in to ${harness} on this computer, then check again.`,
          `이 컴퓨터에서 ${harness}에 로그인한 뒤 다시 확인하세요.`,
        ),
        primary: null,
      };
    case "fix_core":
      return {
        kind,
        label: tr("The supervisor core can't run", "수퍼바이저 코어를 실행할 수 없습니다"),
        description: faultDescription(status),
        primary: null,
      };
    case "choose_model":
      return {
        kind,
        label: tr(`Choose a model for ${harness}`, `${harness}의 모델 선택`),
        description: tr(
          "Open the supervisor's orchestration settings and choose a model for the core.",
          "수퍼바이저의 오케스트레이션 설정을 열어 코어에 사용할 모델을 선택하세요.",
        ),
        primary: null,
      };
  }
  if (!status.supervisorHealthy) {
    return {
      kind,
      label: tr("The supervisor is failing", "수퍼바이저에 오류가 발생했습니다"),
      description: faultDescription(status),
      primary: null,
    };
  }
  if (isRolledBack(status)) {
    return {
      kind,
      label: tr("Supervisor is rolled back", "수퍼바이저가 되돌려졌습니다"),
      description: tr(
        "Earlier jobs run the old way. Run `ferryx hub cutover` to hand new requests to the supervisor again.",
        "이전 작업은 기존 방식으로 실행됩니다. 새 요청을 다시 수퍼바이저에 넘기려면 `ferryx hub cutover`를 실행하세요.",
      ),
      primary: null,
    };
  }
  switch (kind) {
    case "wait_core":
      return {
        kind,
        label: tr("Starting the supervisor core", "수퍼바이저 코어를 시작하는 중"),
        description: tr("This usually takes a few seconds.", "보통 몇 초 정도 걸립니다."),
        primary: null,
      };
    case "create_owner":
      return {
        kind,
        label: tr("Finish supervisor setup", "수퍼바이저 설정 완료"),
        description: tr(
          "It needs to know who it works for before it accepts requests.",
          "요청을 받기 전에 누구를 위해 일하는지 설정해야 합니다.",
        ),
        primary: "run_setup",
      };
    case "map_projects":
      return {
        kind,
        label: tr("Finish supervisor setup", "수퍼바이저 설정 완료"),
        description: tr(
          "Your projects are not connected to the supervisor yet.",
          "프로젝트가 아직 수퍼바이저에 연결되지 않았습니다.",
        ),
        primary: "run_setup",
      };
    case "cutover":
      return {
        kind,
        label: tr("Finish supervisor setup", "수퍼바이저 설정 완료"),
        description: tr(
          "It is ready but has not taken over new requests yet.",
          "준비는 되었지만 아직 새 요청을 넘겨받지 않았습니다.",
        ),
        primary: "run_setup",
      };
    case "import_memory":
      return {
        kind,
        label: tr("Learning from your recent sessions", "최근 세션에서 학습하는 중"),
        description: tr(
          "It reads only what you typed, so it knows how you like to work.",
          "사용자가 입력한 내용만 읽어 작업 방식을 파악합니다.",
        ),
        primary: null,
      };
    case "adopt":
      return {
        kind,
        label: tr(
          `${jobs(status.adoptable)} can be handed to the supervisor`,
          `이전 작업 ${status.adoptable}개를 수퍼바이저에 넘길 수 있습니다`,
        ),
        description: tr(
          "Hand them over and it tracks them with the rest of your work.",
          "작업을 넘기면 다른 작업과 함께 추적합니다.",
        ),
        primary: "adopt",
      };
    case "none":
      return {
        kind,
        label: tr("Supervisor is running on its own", "수퍼바이저가 자동으로 실행 중입니다"),
        description: tr(
          "It takes requests, runs your projects, and asks you when something needs a decision.",
          "요청을 받아 프로젝트에서 실행하고 결정이 필요할 때 알려줍니다.",
        ),
        primary: null,
      };
  }
}

/** Local registered projects as setup maps them: one entry per path, named by its folder. */
export function setupProjectsFrom(projects: ReadonlyArray<{ repoRoot: string; target?: { kind: string } | null }>): SetupProject[] {
  const seen = new Set<string>();
  const out: SetupProject[] = [];
  for (const project of projects) {
    if ((project.target?.kind ?? "local") !== "local" || !project.repoRoot || seen.has(project.repoRoot)) continue;
    seen.add(project.repoRoot);
    const name = project.repoRoot.split(/[\\/]/).filter(Boolean).pop() ?? project.repoRoot;
    out.push({ name, path: project.repoRoot });
  }
  return out;
}

function browserStorage(): Storage | null {
  if (typeof window === "undefined") return null;
  try {
    return window.localStorage;
  } catch {
    return null;
  }
}

/** The next-action kinds whose setup banner the person dismissed. */
export function loadDismissedSetupKinds(storage: Storage | null = browserStorage()): SetupNextAction[] {
  if (!storage) return [];
  try {
    const parsed: unknown = JSON.parse(storage.getItem(SUPERVISOR_SETUP_BANNER_DISMISSED_STORAGE_KEY) ?? "[]");
    return Array.isArray(parsed) ? parsed.filter(isNextAction) : [];
  } catch {
    return [];
  }
}

/** Window event fired when a setup banner is dismissed, so every mounted banner hides at once. */
export const SETUP_BANNER_DISMISSED_EVENT = "ferryx:supervisor-setup-dismissed";

/** Hides the banner for this next action only; a later, different action shows it again. */
export function dismissSetupKind(kind: SetupNextAction, storage: Storage | null = browserStorage()): SetupNextAction[] {
  const next = [...new Set([...loadDismissedSetupKinds(storage), kind])];
  try {
    storage?.setItem(SUPERVISOR_SETUP_BANNER_DISMISSED_STORAGE_KEY, JSON.stringify(next));
  } catch {
    // A full or blocked storage only means the banner comes back next launch.
  }
  if (typeof window !== "undefined") window.dispatchEvent(new CustomEvent(SETUP_BANNER_DISMISSED_EVENT));
  return next;
}
