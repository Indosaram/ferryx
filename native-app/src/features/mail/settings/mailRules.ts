import { mailError } from "../data/errors";
import type {
  ConfirmPort,
  HandlerJsonResponse,
  HandlerVoidResponse,
  MailSettingsErrorClassifier,
} from "./mailAccounts";
import {
  type ConnectivityPort,
  DEFAULT_REQUEST_TIMEOUT_MS,
  IdempotentExecutor,
  OfflineMutationQueue,
  type SettingsClock,
  withTimeout,
} from "./runtime";

// ---------------------------------------------------------------------------
// Constants & Domain Types
// ---------------------------------------------------------------------------

export const RULE_FIELDS = ["from", "to", "subject", "body", "has_attachment"] as const;
export type RuleField = (typeof RULE_FIELDS)[number];

export const RULE_OPERATORS = [
  "contains",
  "not_contains",
  "equals",
  "not_equals",
  "starts_with",
  "ends_with",
] as const;
export type RuleOperator = (typeof RULE_OPERATORS)[number];

export const RULE_ACTIONS = [
  "move_to_folder",
  "mark_read",
  "mark_unread",
  "add_star",
  "remove_star",
  "delete",
] as const;
export type RuleActionType = (typeof RULE_ACTIONS)[number];

export const GATEKEEPER_TABS = ["pending", "approved", "blocked"] as const;
export type GatekeeperTab = (typeof GATEKEEPER_TABS)[number];

export interface RuleAccountOption {
  readonly id: string;
  readonly email: string;
}

export interface RuleCondition {
  /** Stable client-side ID to fix Defect #10 (avoid array-index keys). */
  readonly clientId: string;
  readonly field: RuleField;
  readonly operator: RuleOperator;
  readonly value: string;
}

export interface RuleAction {
  /** Stable client-side ID to fix Defect #10 (avoid array-index keys). */
  readonly clientId: string;
  readonly type: RuleActionType;
  readonly value: string | null;
}

export interface MailRule {
  readonly id: string;
  readonly accountId: string;
  readonly name: string;
  readonly priority: number;
  readonly isEnabled: boolean;
  readonly stopProcessing: boolean;
  readonly conditions: readonly RuleCondition[];
  readonly actions: readonly RuleAction[];
}

export interface RuleDraft {
  readonly id: string | null;
  readonly name: string;
  readonly isEnabled: boolean;
  readonly stopProcessing: boolean;
  readonly conditions: readonly RuleCondition[];
  readonly actions: readonly RuleAction[];
}

export interface ScreenedSender {
  readonly accountId: string;
  readonly senderEmail: string;
  readonly senderName: string;
}

export type ScreenedSenderAction = "approve" | "block" | "unblock";

/**
 * Decoupled Gatekeeper state (fixes Defect #7: Gatekeeper remains usable even
 * if Mail Rules / accounts fail to load).
 */
export interface GatekeeperState {
  readonly status: "loading" | "ready" | "error";
  readonly enabled: boolean;
  readonly tab: GatekeeperTab;
  readonly senders: readonly ScreenedSender[];
  readonly errorKey: string | null;
  readonly busy: boolean;
}

export type MailRulesLoadState =
  | { readonly status: "loading" }
  | { readonly status: "unavailable"; readonly messageKey: string }
  | { readonly status: "error"; readonly messageKey: string }
  | { readonly status: "ready" };

export interface MailRulesState {
  readonly loadState: MailRulesLoadState;
  readonly hasLoaded: boolean;
  readonly accounts: readonly RuleAccountOption[];
  readonly selectedAccountId: string;
  readonly folderNames: readonly string[];
  readonly rules: readonly MailRule[];
  readonly paneErrorKey: string | null;
  readonly draft: RuleDraft | null;
  readonly formErrorKey: string | null;
  readonly saving: boolean;
  readonly reordering: boolean;
  readonly deletingRuleIds: readonly string[];
  readonly gatekeeper: GatekeeperState;
  readonly offlineQueueSize: number;
}

// ---------------------------------------------------------------------------
// External / Unshown Port Interfaces
// ---------------------------------------------------------------------------

export interface MailRulesTransport {
  mailListAccounts(): Promise<HandlerJsonResponse>;
  mailListRules(accountId: string): Promise<HandlerJsonResponse>;
  mailUpsertRule(ruleJson: string, idempotencyKey: string): Promise<HandlerJsonResponse>;
  mailDeleteRule(ruleId: string, idempotencyKey: string): Promise<HandlerVoidResponse>;
  mailReorderRules(
    accountId: string,
    ruleIdsJson: string,
    idempotencyKey: string,
  ): Promise<HandlerVoidResponse>;
  listFolders(accountId: string): Promise<readonly { readonly name: string }[]>;
  getAppSetting(key: "mail.gatekeeper_enabled"): Promise<string>;
  setGatekeeperEnabled(enabled: boolean, idempotencyKey: string): Promise<void>;
  listScreenedSenders(accountId: undefined, tab: GatekeeperTab): Promise<readonly unknown[]>;
  approveSender(accountId: string, senderEmail: string, idempotencyKey: string): Promise<void>;
  /**
   * CHECK: The contract notes `api.blockSender(account_id, sender_email, true)` has an
   * undocumented 3rd boolean parameter (`NOT SHOWN`). Forwarded here as `blockFuture = true`.
   */
  blockSender(
    accountId: string,
    senderEmail: string,
    blockFuture: boolean,
    idempotencyKey: string,
  ): Promise<void>;
  unblockSender(accountId: string, senderEmail: string, idempotencyKey: string): Promise<void>;
}

export interface MailRulesEventsPort {
  onMailRulesChanged(listener: () => void): () => void;
  onMailAccountsChanged(listener: () => void): () => void;
}

// ---------------------------------------------------------------------------
// Parsing, Validation, Description & Ordering (Pure Functions)
// ---------------------------------------------------------------------------

function isRecord(value: unknown): value is Record<string, unknown> {
  return typeof value === "object" && value !== null && !Array.isArray(value);
}

function isRuleField(value: unknown): value is RuleField {
  return typeof value === "string" && (RULE_FIELDS as readonly string[]).includes(value);
}

function isRuleOperator(value: unknown): value is RuleOperator {
  return typeof value === "string" && (RULE_OPERATORS as readonly string[]).includes(value);
}

function isRuleActionType(value: unknown): value is RuleActionType {
  return typeof value === "string" && (RULE_ACTIONS as readonly string[]).includes(value);
}

export function parseRuleAccounts(rawJson: string | undefined): readonly RuleAccountOption[] {
  if (typeof rawJson !== "string") return [];
  let parsed: unknown;
  try {
    parsed = JSON.parse(rawJson);
  } catch {
    return [];
  }
  if (!Array.isArray(parsed)) return [];
  const options: RuleAccountOption[] = [];
  for (const item of parsed) {
    if (isRecord(item) && typeof item.id === "string" && typeof item.email === "string") {
      options.push({ id: item.id, email: item.email });
    }
  }
  return options;
}

/**
 * Parses `mailListRules` JSON and sorts by `priority` ascending (stable tie-break).
 * Fixes Defect #10: original web code parsed `priority` but never sorted by it.
 * CHECK: Verify whether backend `priority` is ascending (0 = highest priority).
 */
export function parseMailRules(
  rawJson: string | undefined,
  nextClientId: () => string,
): readonly MailRule[] | null {
  if (typeof rawJson !== "string") return null;
  let parsed: unknown;
  try {
    parsed = JSON.parse(rawJson);
  } catch {
    return null;
  }
  if (!Array.isArray(parsed)) return null;

  const indexed: { readonly rule: MailRule; readonly originalIndex: number }[] = [];

  for (let i = 0; i < parsed.length; i += 1) {
    const row = parsed[i];
    if (!isRecord(row) || typeof row.id !== "string" || typeof row.name !== "string") {
      continue;
    }

    const rawConditions = Array.isArray(row.conditions) ? row.conditions : [];
    const conditions: RuleCondition[] = [];
    for (const c of rawConditions) {
      if (!isRecord(c) || !isRuleField(c.field)) continue;
      const operator: RuleOperator =
        c.field === "has_attachment"
          ? "equals"
          : isRuleOperator(c.operator)
            ? c.operator
            : "contains";
      const value = typeof c.value === "string" ? c.value : "";
      conditions.push({ clientId: nextClientId(), field: c.field, operator, value });
    }

    const rawActions = Array.isArray(row.actions) ? row.actions : [];
    const actions: RuleAction[] = [];
    for (const a of rawActions) {
      if (!isRecord(a) || !isRuleActionType(a.type)) continue;
      const value =
        a.type === "move_to_folder"
          ? typeof a.value === "string"
            ? a.value
            : ""
          : null;
      actions.push({ clientId: nextClientId(), type: a.type, value });
    }

    const rule: MailRule = {
      id: row.id,
      accountId: typeof row.account_id === "string" ? row.account_id : "",
      name: row.name,
      priority: typeof row.priority === "number" && Number.isFinite(row.priority) ? row.priority : i,
      isEnabled: row.is_enabled !== false,
      stopProcessing: row.stop_processing === true,
      conditions,
      actions,
    };

    indexed.push({ rule, originalIndex: i });
  }

  indexed.sort((a, b) => a.rule.priority - b.rule.priority || a.originalIndex - b.originalIndex);
  return indexed.map((entry) => entry.rule);
}

export function parseGatekeeperEnabled(raw: string): boolean {
  return raw === "true" || raw === "1";
}

export function parseScreenedSenders(rawList: readonly unknown[]): readonly ScreenedSender[] {
  const senders: ScreenedSender[] = [];
  for (const item of rawList) {
    if (!isRecord(item)) continue;
    if (typeof item.account_id !== "string" || typeof item.sender_email !== "string") continue;
    senders.push({
      accountId: item.account_id,
      senderEmail: item.sender_email,
      senderName: typeof item.sender_name === "string" ? item.sender_name : "",
    });
  }
  return senders;
}

export function resolveSelectedAccountId(
  currentAccountId: string,
  accounts: readonly RuleAccountOption[],
): string {
  if (currentAccountId && accounts.some((a) => a.id === currentAccountId)) {
    return currentAccountId;
  }
  return accounts[0]?.id ?? "";
}

export function moveRuleId(
  rules: readonly Pick<MailRule, "id">[],
  index: number,
  delta: -1 | 1,
): string[] | null {
  const target = index + delta;
  if (index < 0 || index >= rules.length || target < 0 || target >= rules.length) {
    return null;
  }
  const ids = rules.map((r) => r.id);
  const a = ids[index];
  const b = ids[target];
  if (a === undefined || b === undefined) return null;
  ids[index] = b;
  ids[target] = a;
  return ids;
}

export interface NormalizedRuleCondition {
  readonly field: RuleField;
  readonly operator: RuleOperator;
  readonly value: string;
}

export interface NormalizedRuleAction {
  readonly type: RuleActionType;
  readonly value: string | null;
}

export interface ValidatedRuleDraft {
  readonly id: string | null;
  readonly name: string;
  readonly isEnabled: boolean;
  readonly stopProcessing: boolean;
  readonly conditions: readonly NormalizedRuleCondition[];
  readonly actions: readonly NormalizedRuleAction[];
}

export type RuleValidationResult =
  | { readonly ok: true; readonly value: ValidatedRuleDraft }
  | {
      readonly ok: false;
      readonly errorKey:
        | "mailSettings.rules.fillRequired"
        | "mailSettings.rules.needCondition"
        | "mailSettings.rules.needAction"
        | "mailSettings.rules.needFolder";
    };

export function validateRuleDraft(draft: RuleDraft): RuleValidationResult {
  const name = draft.name.trim();
  if (!name) {
    return { ok: false, errorKey: "mailSettings.rules.fillRequired" };
  }

  const conditions: NormalizedRuleCondition[] = [];
  for (const c of draft.conditions) {
    if (c.field === "has_attachment") {
      const boolVal = c.value === "false" ? "false" : "true";
      conditions.push({ field: "has_attachment", operator: "equals", value: boolVal });
    } else {
      const trimmed = c.value.trim();
      if (trimmed.length > 0) {
        conditions.push({ field: c.field, operator: c.operator, value: trimmed });
      }
    }
  }
  if (conditions.length === 0) {
    return { ok: false, errorKey: "mailSettings.rules.needCondition" };
  }

  if (draft.actions.length === 0) {
    return { ok: false, errorKey: "mailSettings.rules.needAction" };
  }

  const actions: NormalizedRuleAction[] = [];
  for (const a of draft.actions) {
    if (a.type === "move_to_folder") {
      const folder = (a.value ?? "").trim();
      if (!folder) {
        return { ok: false, errorKey: "mailSettings.rules.needFolder" };
      }
      actions.push({ type: "move_to_folder", value: folder });
    } else {
      actions.push({ type: a.type, value: null });
    }
  }

  return {
    ok: true,
    value: {
      id: draft.id,
      name,
      isEnabled: draft.isEnabled,
      stopProcessing: draft.stopProcessing,
      conditions,
      actions,
    },
  };
}

/**
 * Builds the `mailUpsertRule` wire payload.
 * Fixes Defect #9: includes `is_enabled` in the single create payload so creating a
 * disabled rule is atomic instead of issuing a second `mailUpsertRule` call.
 * CHECK: Verify the backend `mailUpsertRule` create handler honors `is_enabled` on insert.
 */
export function buildUpsertRulePayload(
  validated: ValidatedRuleDraft,
  accountId: string,
): Record<string, unknown> {
  if (validated.id !== null) {
    return {
      id: validated.id,
      name: validated.name,
      conditions: validated.conditions,
      actions: validated.actions,
      stop_processing: validated.stopProcessing,
      is_enabled: validated.isEnabled,
    };
  }
  return {
    account_id: accountId,
    name: validated.name,
    conditions: validated.conditions,
    actions: validated.actions,
    stop_processing: validated.stopProcessing,
    is_enabled: validated.isEnabled,
  };
}

export interface RuleDescriptionLocale {
  readonly quote: (value: string) => string;
  readonly andJoiner: string;
  readonly thenArrow: string;
  readonly commaJoiner: string;
}

const DEFAULT_RULE_LOCALE: RuleDescriptionLocale = {
  quote: (v) => `"${v}"`,
  andJoiner: " AND ",
  thenArrow: " -> ",
  commaJoiner: ", ",
};

/**
 * Locale-injectable rule summary (fixes hardcoded English curly quotes in `mail_rules.tsx`).
 */
export function describeRule(
  rule: Pick<MailRule, "conditions" | "actions">,
  locale: RuleDescriptionLocale = DEFAULT_RULE_LOCALE,
): string {
  const condText = rule.conditions
    .map((c) => `${c.field} ${c.operator} ${locale.quote(c.value)}`)
    .join(locale.andJoiner);
  const actText = rule.actions
    .map((a) => (a.type === "move_to_folder" ? `${a.type} ${locale.quote(a.value ?? "")}` : a.type))
    .join(locale.commaJoiner);
  return `${condText}${locale.thenArrow}${actText}`;
}

// ---------------------------------------------------------------------------
// Draft Editing Helpers
// ---------------------------------------------------------------------------

export function createEmptyRuleDraft(nextClientId: () => string): RuleDraft {
  return {
    id: null,
    name: "",
    isEnabled: true,
    stopProcessing: false,
    conditions: [{ clientId: nextClientId(), field: "from", operator: "contains", value: "" }],
    actions: [{ clientId: nextClientId(), type: "move_to_folder", value: "" }],
  };
}

export function draftFromRule(rule: MailRule, nextClientId: () => string): RuleDraft {
  const conditions =
    rule.conditions.length > 0
      ? rule.conditions.map((c) => ({ ...c, clientId: nextClientId() }))
      : [{ clientId: nextClientId(), field: "from" as const, operator: "contains" as const, value: "" }];
  const actions =
    rule.actions.length > 0
      ? rule.actions.map((a) => ({ ...a, clientId: nextClientId() }))
      : [{ clientId: nextClientId(), type: "move_to_folder" as const, value: "" }];

  return {
    id: rule.id,
    name: rule.name,
    isEnabled: rule.isEnabled,
    stopProcessing: rule.stopProcessing,
    conditions,
    actions,
  };
}

export function applyConditionFieldChange(
  condition: RuleCondition,
  nextField: RuleField,
): RuleCondition {
  if (nextField === "has_attachment") {
    return { ...condition, field: "has_attachment", operator: "equals", value: "true" };
  }
  const wasAttachment = condition.field === "has_attachment";
  return {
    ...condition,
    field: nextField,
    value: wasAttachment ? "" : condition.value,
  };
}

export function applyActionTypeChange(action: RuleAction, nextType: RuleActionType): RuleAction {
  if (nextType === "move_to_folder") {
    return { ...action, type: "move_to_folder", value: action.value ?? "" };
  }
  return { ...action, type: nextType, value: null };
}

// ---------------------------------------------------------------------------
// State Machine / Pure Reducer
// ---------------------------------------------------------------------------

export function createInitialMailRulesState(): MailRulesState {
  return {
    loadState: { status: "loading" },
    hasLoaded: false,
    accounts: [],
    selectedAccountId: "",
    folderNames: [],
    rules: [],
    paneErrorKey: null,
    draft: null,
    formErrorKey: null,
    saving: false,
    reordering: false,
    deletingRuleIds: [],
    gatekeeper: {
      status: "loading",
      enabled: false,
      tab: "pending",
      senders: [],
      errorKey: null,
      busy: false,
    },
    offlineQueueSize: 0,
  };
}

export type MailRulesAction =
  | { readonly type: "RULES_LOAD_START" }
  | {
      readonly type: "RULES_LOAD_FAILURE";
      readonly status: "unavailable" | "error";
      readonly messageKey: string;
    }
  | {
      readonly type: "ACCOUNTS_RESOLVED";
      readonly accounts: readonly RuleAccountOption[];
      readonly selectedAccountId: string;
    }
  | { readonly type: "SELECT_ACCOUNT"; readonly accountId: string }
  | { readonly type: "FOLDERS_LOADED"; readonly folderNames: readonly string[] }
  | { readonly type: "RULES_LOADED"; readonly rules: readonly MailRule[] }
  | { readonly type: "SET_PANE_ERROR"; readonly errorKey: string | null }
  | { readonly type: "SET_DRAFT"; readonly draft: RuleDraft | null }
  | { readonly type: "SET_FORM_ERROR"; readonly errorKey: string | null }
  | { readonly type: "SET_SAVING"; readonly saving: boolean }
  | { readonly type: "SET_REORDERING"; readonly reordering: boolean }
  | { readonly type: "SET_RULE_DELETING"; readonly ruleId: string; readonly deleting: boolean }
  | { readonly type: "GATEKEEPER_LOAD_START" }
  | {
      readonly type: "GATEKEEPER_LOADED";
      readonly enabled: boolean;
      readonly senders: readonly ScreenedSender[];
    }
  | { readonly type: "GATEKEEPER_LOAD_ERROR"; readonly errorKey: string }
  | { readonly type: "GATEKEEPER_SET_TAB"; readonly tab: GatekeeperTab }
  | { readonly type: "GATEKEEPER_SET_ENABLED"; readonly enabled: boolean }
  | { readonly type: "GATEKEEPER_SET_ERROR"; readonly errorKey: string | null }
  | { readonly type: "GATEKEEPER_SET_BUSY"; readonly busy: boolean }
  | { readonly type: "SET_OFFLINE_QUEUE_SIZE"; readonly size: number };

export function mailRulesReducer(state: MailRulesState, action: MailRulesAction): MailRulesState {
  switch (action.type) {
    case "RULES_LOAD_START":
      if (state.hasLoaded) return state;
      return { ...state, loadState: { status: "loading" } };

    case "RULES_LOAD_FAILURE":
      return {
        ...state,
        rules: [],
        loadState: { status: action.status, messageKey: action.messageKey },
      };

    case "ACCOUNTS_RESOLVED":
      return {
        ...state,
        accounts: action.accounts,
        selectedAccountId: action.selectedAccountId,
      };

    case "SELECT_ACCOUNT":
      return {
        ...state,
        selectedAccountId: action.accountId,
        draft: null,
        formErrorKey: null,
        paneErrorKey: null,
        folderNames: [],
      };

    case "FOLDERS_LOADED":
      return { ...state, folderNames: action.folderNames };

    case "RULES_LOADED":
      return {
        ...state,
        hasLoaded: true,
        rules: action.rules,
        loadState: { status: "ready" },
      };

    case "SET_PANE_ERROR":
      return { ...state, paneErrorKey: action.errorKey };

    case "SET_DRAFT":
      return { ...state, draft: action.draft, formErrorKey: null };

    case "SET_FORM_ERROR":
      return { ...state, formErrorKey: action.errorKey };

    case "SET_SAVING":
      return { ...state, saving: action.saving };

    case "SET_REORDERING":
      return { ...state, reordering: action.reordering };

    case "SET_RULE_DELETING": {
      const exists = state.deletingRuleIds.includes(action.ruleId);
      if (action.deleting && !exists) {
        return { ...state, deletingRuleIds: [...state.deletingRuleIds, action.ruleId] };
      }
      if (!action.deleting && exists) {
        return {
          ...state,
          deletingRuleIds: state.deletingRuleIds.filter((id) => id !== action.ruleId),
        };
      }
      return state;
    }

    case "GATEKEEPER_LOAD_START":
      return {
        ...state,
        gatekeeper: {
          ...state.gatekeeper,
          status: state.gatekeeper.status === "ready" ? "ready" : "loading",
          errorKey: null,
        },
      };

    case "GATEKEEPER_LOADED":
      return {
        ...state,
        gatekeeper: {
          ...state.gatekeeper,
          status: "ready",
          enabled: action.enabled,
          senders: action.senders,
          errorKey: null,
        },
      };

    case "GATEKEEPER_LOAD_ERROR":
      return {
        ...state,
        gatekeeper: {
          ...state.gatekeeper,
          status: "error",
          errorKey: action.errorKey,
        },
      };

    case "GATEKEEPER_SET_TAB":
      return {
        ...state,
        gatekeeper: { ...state.gatekeeper, tab: action.tab, errorKey: null },
      };

    case "GATEKEEPER_SET_ENABLED":
      return {
        ...state,
        gatekeeper: { ...state.gatekeeper, enabled: action.enabled },
      };

    case "GATEKEEPER_SET_ERROR":
      return {
        ...state,
        gatekeeper: { ...state.gatekeeper, errorKey: action.errorKey },
      };

    case "GATEKEEPER_SET_BUSY":
      return {
        ...state,
        gatekeeper: { ...state.gatekeeper, busy: action.busy },
      };

    case "SET_OFFLINE_QUEUE_SIZE":
      return { ...state, offlineQueueSize: action.size };
  }
}

// ---------------------------------------------------------------------------
// Offline Queue Payload for Rules & Gatekeeper Writes
// ---------------------------------------------------------------------------

type RulesOfflineMutation =
  | { readonly kind: "gatekeeperToggle"; readonly enabled: boolean }
  | {
      readonly kind: "reorderRules";
      readonly accountId: string;
      readonly ruleIds: readonly string[];
    };

// ---------------------------------------------------------------------------
// Controller
// ---------------------------------------------------------------------------

export interface MailRulesControllerDeps {
  readonly transport: MailRulesTransport;
  readonly confirm: ConfirmPort;
  readonly classifier: MailSettingsErrorClassifier;
  readonly events: MailRulesEventsPort;
  readonly clock: SettingsClock;
  readonly connectivity: ConnectivityPort;
  readonly timeoutMs?: number;
}

export interface MailRulesController {
  getState(): MailRulesState;
  subscribe(listener: () => void): () => void;

  loadAll(): Promise<void>;
  loadRules(): Promise<void>;
  selectAccount(accountId: string): Promise<void>;

  openNewRule(): void;
  openEditRule(rule: MailRule): void;
  cancelDraft(): void;
  updateDraft(updater: (draft: RuleDraft, nextClientId: () => string) => RuleDraft): void;
  saveRule(): Promise<boolean>;
  deleteRule(rule: MailRule): Promise<void>;
  moveRule(index: number, delta: -1 | 1): Promise<void>;

  loadGatekeeper(tab?: GatekeeperTab): Promise<void>;
  setGatekeeperTab(tab: GatekeeperTab): Promise<void>;
  toggleGatekeeper(enabled: boolean): Promise<void>;
  actOnScreenedSender(sender: ScreenedSender, action: ScreenedSenderAction): Promise<void>;

  flushOfflineQueue(): Promise<void>;
  dispose(): void;
}

export function createMailRulesController(deps: MailRulesControllerDeps): MailRulesController {
  const timeoutMs = deps.timeoutMs ?? DEFAULT_REQUEST_TIMEOUT_MS;
  const executor = new IdempotentExecutor(deps.clock, "mail-rules");
  const listeners = new Set<() => void>();

  let state = createInitialMailRulesState();
  let disposed = false;
  let clientIdCounter = 0;
  let accountsLoaded = false;
  let rulesLoadSeq = 0;
  let gatekeeperLoadSeq = 0;

  const nextClientId = (): string => {
    clientIdCounter += 1;
    return `c_${clientIdCounter}`;
  };

  const dispatch = (action: MailRulesAction): void => {
    if (disposed) return;
    const next = mailRulesReducer(state, action);
    if (next !== state) {
      state = next;
      for (const listener of [...listeners]) listener();
    }
  };

  const offlineQueue = new OfflineMutationQueue<RulesOfflineMutation>({
    clock: deps.clock,
    connectivity: deps.connectivity,
    send: async (mutation, idempotencyKey) => {
      await withTimeout(deps.clock, timeoutMs, async () => {
        if (mutation.kind === "gatekeeperToggle") {
          await deps.transport.setGatekeeperEnabled(mutation.enabled, idempotencyKey);
        } else {
          const res = await deps.transport.mailReorderRules(
            mutation.accountId,
            JSON.stringify(mutation.ruleIds),
            idempotencyKey,
          );
          if (!res.ok) {
            throw new Error(res.error?.message ?? "reorderFailed");
          }
        }
      });
    },
    onPermanentFailure: (item) => {
      if (item.payload.kind === "gatekeeperToggle") {
        dispatch({ type: "GATEKEEPER_SET_ENABLED", enabled: !item.payload.enabled });
        dispatch({ type: "GATEKEEPER_SET_ERROR", errorKey: "gatekeeper.toggleFailed" });
      } else {
        dispatch({ type: "SET_PANE_ERROR", errorKey: "mailSettings.rules.reorderFailed" });
        void loadRules();
      }
    },
    onChange: (size) => {
      dispatch({ type: "SET_OFFLINE_QUEUE_SIZE", size });
    },
  });

  async function loadFoldersFor(accountId: string): Promise<void> {
    if (!accountId || disposed) return;
    try {
      const folders = await withTimeout(deps.clock, timeoutMs, () =>
        deps.transport.listFolders(accountId),
      );
      if (disposed || state.selectedAccountId !== accountId) return;
      dispatch({ type: "FOLDERS_LOADED", folderNames: folders.map((f) => f.name) });
    } catch {
      // Contract: api.listFolders errors are silently ignored.
    }
  }

  async function loadRulesFor(forAccountId: string): Promise<void> {
    if (disposed) return;
    const seq = ++rulesLoadSeq;

    if (!forAccountId) {
      dispatch({ type: "RULES_LOADED", rules: [] });
      return;
    }

    try {
      const res = await withTimeout(deps.clock, timeoutMs, () =>
        deps.transport.mailListRules(forAccountId),
      );
      // Stale-account and stale-request guards.
      if (disposed || seq !== rulesLoadSeq || forAccountId !== state.selectedAccountId) {
        return;
      }

      if (!res.ok) {
        const classified = deps.classifier.classifyLoadFailure(
          res.error,
          "mailSettings.rules.loadFailed",
          "mailSettings.common.serviceUnavailable",
        );
        dispatch({
          type: "RULES_LOAD_FAILURE",
          status: classified.status,
          messageKey: classified.messageKey,
        });
        return;
      }

      const parsed = parseMailRules(res.resultJson, nextClientId);
      if (parsed === null) {
        dispatch({
          type: "RULES_LOAD_FAILURE",
          status: "error",
          messageKey: "mailSettings.rules.invalidData",
        });
        return;
      }

      dispatch({ type: "RULES_LOADED", rules: parsed });
    } catch (rawError) {
      if (disposed || seq !== rulesLoadSeq || forAccountId !== state.selectedAccountId) {
        return;
      }
      const err = mailError(rawError);
      dispatch({
        type: "RULES_LOAD_FAILURE",
        status: err.code === "MAIL_TIMEOUT" || err.code === "MAIL_UNAVAILABLE" ? "unavailable" : "error",
        messageKey: "mailSettings.rules.loadFailed",
      });
    }
  }

  async function loadRules(): Promise<void> {
    if (disposed) return;
    dispatch({ type: "RULES_LOAD_START" });

    let activeAccountId = state.selectedAccountId;
    if (!accountsLoaded) {
      try {
        const accRes = await withTimeout(deps.clock, timeoutMs, () =>
          deps.transport.mailListAccounts(),
        );
        if (disposed) return;
        const options = accRes.ok ? parseRuleAccounts(accRes.resultJson) : [];
        accountsLoaded = true;
        activeAccountId = resolveSelectedAccountId(state.selectedAccountId, options);
        dispatch({
          type: "ACCOUNTS_RESOLVED",
          accounts: options,
          selectedAccountId: activeAccountId,
        });
        void loadFoldersFor(activeAccountId);
      } catch {
        if (disposed) return;
        accountsLoaded = true;
        activeAccountId = "";
        dispatch({ type: "ACCOUNTS_RESOLVED", accounts: [], selectedAccountId: "" });
      }
    }

    await loadRulesFor(activeAccountId);
  }

  async function selectAccount(accountId: string): Promise<void> {
    if (disposed || accountId === state.selectedAccountId) return;
    dispatch({ type: "SELECT_ACCOUNT", accountId });
    await Promise.all([loadFoldersFor(accountId), loadRulesFor(accountId)]);
  }

  async function loadGatekeeper(tabOverride?: GatekeeperTab): Promise<void> {
    if (disposed) return;
    const targetTab = tabOverride ?? state.gatekeeper.tab;
    const seq = ++gatekeeperLoadSeq;
    dispatch({ type: "GATEKEEPER_LOAD_START" });

    // Fixes Defect #8: surface backend errors instead of masking them as disabled/empty,
    // and guard against stale tab switches with `seq` + `targetTab`.
    try {
      const [enabledRaw, rawSenders] = await withTimeout(deps.clock, timeoutMs, () =>
        Promise.all([
          deps.transport.getAppSetting("mail.gatekeeper_enabled"),
          deps.transport.listScreenedSenders(undefined, targetTab),
        ]),
      );
      if (disposed || seq !== gatekeeperLoadSeq || state.gatekeeper.tab !== targetTab) {
        return;
      }
      dispatch({
        type: "GATEKEEPER_LOADED",
        enabled: parseGatekeeperEnabled(enabledRaw),
        senders: parseScreenedSenders(rawSenders),
      });
    } catch {
      if (disposed || seq !== gatekeeperLoadSeq || state.gatekeeper.tab !== targetTab) {
        return;
      }
      dispatch({ type: "GATEKEEPER_LOAD_ERROR", errorKey: "gatekeeper.loadFailed" });
    }
  }

  async function loadAll(): Promise<void> {
    // Fixes Defect #7: Gatekeeper and Mail Rules load independently in parallel.
    await Promise.all([loadRules(), loadGatekeeper()]);
  }

  async function setGatekeeperTab(tab: GatekeeperTab): Promise<void> {
    if (disposed) return;
    dispatch({ type: "GATEKEEPER_SET_TAB", tab });
    await loadGatekeeper(tab);
  }

  async function toggleGatekeeper(enabled: boolean): Promise<void> {
    // Fixes Defect #4: serialize toggle calls to prevent stale-prev races.
    await executor.runExclusive("gatekeeper:toggle", async () => {
      if (disposed) return;
      const previous = state.gatekeeper.enabled;
      dispatch({ type: "GATEKEEPER_SET_ERROR", errorKey: null });
      dispatch({ type: "GATEKEEPER_SET_ENABLED", enabled });
      dispatch({ type: "GATEKEEPER_SET_BUSY", busy: true });

      try {
        const key = executor.nextIdempotencyKey("gatekeeper-toggle");
        const outcome = await offlineQueue.enqueue(
          { kind: "gatekeeperToggle", enabled },
          key,
          "gatekeeper:toggle",
        );
        if (disposed) return;
        if (outcome.status === "failed") {
          dispatch({ type: "GATEKEEPER_SET_ENABLED", enabled: previous });
          dispatch({ type: "GATEKEEPER_SET_ERROR", errorKey: "gatekeeper.toggleFailed" });
        }
      } finally {
        if (!disposed) dispatch({ type: "GATEKEEPER_SET_BUSY", busy: false });
      }
    });
  }

  async function actOnScreenedSender(
    sender: ScreenedSender,
    action: ScreenedSenderAction,
  ): Promise<void> {
    await executor.runExclusive(
      `gatekeeper:sender:${sender.accountId}:${sender.senderEmail}`,
      async () => {
        if (disposed) return;
        dispatch({ type: "GATEKEEPER_SET_BUSY", busy: true });
        dispatch({ type: "GATEKEEPER_SET_ERROR", errorKey: null });
        try {
          const key = executor.nextIdempotencyKey(`gatekeeper:${action}:${sender.senderEmail}`);
          await withTimeout(deps.clock, timeoutMs, async () => {
            if (action === "approve") {
              await deps.transport.approveSender(sender.accountId, sender.senderEmail, key);
            } else if (action === "block") {
              await deps.transport.blockSender(sender.accountId, sender.senderEmail, true, key);
            } else {
              await deps.transport.unblockSender(sender.accountId, sender.senderEmail, key);
            }
          });
          if (disposed) return;
          await loadGatekeeper(state.gatekeeper.tab);
        } catch {
          if (disposed) return;
          dispatch({ type: "GATEKEEPER_SET_ERROR", errorKey: "gatekeeper.loadFailed" });
        } finally {
          if (!disposed) dispatch({ type: "GATEKEEPER_SET_BUSY", busy: false });
        }
      },
    );
  }

  async function saveRule(): Promise<boolean> {
    const result = await executor.runExclusive("rules:save", async () => {
      if (disposed || !state.draft) return false;
      const validated = validateRuleDraft(state.draft);
      if (!validated.ok) {
        dispatch({ type: "SET_FORM_ERROR", errorKey: validated.errorKey });
        return false;
      }

      dispatch({ type: "SET_SAVING", saving: true });
      dispatch({ type: "SET_FORM_ERROR", errorKey: null });
      try {
        const payload = buildUpsertRulePayload(validated.value, state.selectedAccountId);
        const key = executor.nextIdempotencyKey(
          validated.value.id ? `update-rule:${validated.value.id}` : "create-rule",
        );
        const res = await withTimeout(deps.clock, timeoutMs, () =>
          deps.transport.mailUpsertRule(JSON.stringify(payload), key),
        );
        if (disposed) return false;

        if (!res.ok) {
          dispatch({
            type: "SET_FORM_ERROR",
            errorKey: deps.classifier.failureKey(res.error, "mailSettings.rules.saveFailed"),
          });
          return false;
        }

        dispatch({ type: "SET_DRAFT", draft: null });
        await loadRulesFor(state.selectedAccountId);
        return true;
      } catch {
        if (disposed) return false;
        dispatch({ type: "SET_FORM_ERROR", errorKey: "mailSettings.rules.saveFailed" });
        return false;
      } finally {
        if (!disposed) dispatch({ type: "SET_SAVING", saving: false });
      }
    });

    return result.skipped ? false : result.value;
  }

  async function deleteRule(rule: MailRule): Promise<void> {
    // Fixes Defect #4 & #5: exclusive lock before confirm, try/catch, and disposed check.
    await executor.runExclusive(`rules:delete:${rule.id}`, async () => {
      if (disposed) return;
      const confirmed = await deps.confirm.confirm({
        titleKey: "mailSettings.rules.deleteTitle",
        messageKey: "mailSettings.rules.deleteConfirm",
        params: { name: rule.name },
        destructive: true,
      });
      if (disposed || !confirmed) return;

      dispatch({ type: "SET_RULE_DELETING", ruleId: rule.id, deleting: true });
      dispatch({ type: "SET_PANE_ERROR", errorKey: null });
      try {
        const key = executor.nextIdempotencyKey(`delete-rule:${rule.id}`);
        const res = await withTimeout(deps.clock, timeoutMs, () =>
          deps.transport.mailDeleteRule(rule.id, key),
        );
        if (disposed) return;

        if (!res.ok) {
          dispatch({ type: "SET_PANE_ERROR", errorKey: "mailSettings.rules.deleteFailed" });
          return;
        }

        if (state.draft?.id === rule.id) {
          dispatch({ type: "SET_DRAFT", draft: null });
        }
        await loadRulesFor(state.selectedAccountId);
      } catch {
        if (disposed) return;
        dispatch({ type: "SET_PANE_ERROR", errorKey: "mailSettings.rules.deleteFailed" });
      } finally {
        if (!disposed) {
          dispatch({ type: "SET_RULE_DELETING", ruleId: rule.id, deleting: false });
        }
      }
    });
  }

  async function moveRule(index: number, delta: -1 | 1): Promise<void> {
    // Fixes Defect #4 & #5: serialize reorder calls with try/catch and disposed check.
    await executor.runExclusive("rules:reorder", async () => {
      if (disposed) return;
      const nextIds = moveRuleId(state.rules, index, delta);
      if (!nextIds) return;

      const previousRules = state.rules;
      const byId = new Map(state.rules.map((r) => [r.id, r] as const));
      const reordered: MailRule[] = [];
      for (let i = 0; i < nextIds.length; i += 1) {
        const id = nextIds[i];
        const found = id !== undefined ? byId.get(id) : undefined;
        if (found) reordered.push({ ...found, priority: i });
      }

      dispatch({ type: "SET_REORDERING", reordering: true });
      dispatch({ type: "SET_PANE_ERROR", errorKey: null });
      dispatch({ type: "RULES_LOADED", rules: reordered });

      try {
        const accountId = state.selectedAccountId;
        const key = executor.nextIdempotencyKey(`reorder-rules:${accountId}`);
        const outcome = await offlineQueue.enqueue(
          { kind: "reorderRules", accountId, ruleIds: nextIds },
          key,
          `rules:reorder:${accountId}`,
        );
        if (disposed) return;
        if (outcome.status === "failed") {
          dispatch({ type: "RULES_LOADED", rules: previousRules });
          dispatch({ type: "SET_PANE_ERROR", errorKey: "mailSettings.rules.reorderFailed" });
        }
      } finally {
        if (!disposed) dispatch({ type: "SET_REORDERING", reordering: false });
      }
    });
  }

  const unsubRulesChanged = deps.events.onMailRulesChanged(() => {
    void loadRules();
  });
  const unsubAccountsChanged = deps.events.onMailAccountsChanged(() => {
    accountsLoaded = false;
    void loadRules();
  });

  return {
    getState: () => state,
    subscribe(listener) {
      listeners.add(listener);
      return () => listeners.delete(listener);
    },

    loadAll,
    loadRules,
    selectAccount,

    openNewRule: () => {
      if (state.draft !== null || !state.selectedAccountId) return;
      dispatch({ type: "SET_DRAFT", draft: createEmptyRuleDraft(nextClientId) });
    },
    openEditRule: (rule) => {
      if (state.draft !== null) return;
      dispatch({ type: "SET_DRAFT", draft: draftFromRule(rule, nextClientId) });
    },
    cancelDraft: () => {
      if (state.saving) return;
      dispatch({ type: "SET_DRAFT", draft: null });
    },
    updateDraft: (updater) => {
      if (!state.draft) return;
      dispatch({ type: "SET_DRAFT", draft: updater(state.draft, nextClientId) });
    },
    saveRule,
    deleteRule,
    moveRule,

    loadGatekeeper,
    setGatekeeperTab,
    toggleGatekeeper,
    actOnScreenedSender,

    flushOfflineQueue: () => offlineQueue.flush(),
    dispose() {
      disposed = true;
      unsubRulesChanged();
      unsubAccountsChanged();
      offlineQueue.dispose();
      listeners.clear();
    },
  };
}
