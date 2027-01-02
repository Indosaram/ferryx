import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { StyleSheet, Text, TextInput, useWindowDimensions, View } from "react-native";

import { Button } from "../../ui/Button";
import { EmptyState } from "../../ui/EmptyState";
import { ErrorNote } from "../../ui/ErrorNote";
import { List } from "../../ui/List";
import { Loading } from "../../ui/Loading";
import { MenuButton } from "../../ui/MenuButton";
import { Row, RowGroup, SwitchRow } from "../../ui/Row";
import { Screen } from "../../ui/Screen";
import { Status } from "../../ui/Status";
import { Touch } from "../../ui/Touch";
import {
  DEFAULT_MAIL_SETTINGS_THEME,
  type GatekeeperTab,
  type MailRule,
  type MailRulesAccountSummary,
  type MailRulesScreenProps,
  RULE_ACTIONS,
  RULE_FIELDS,
  RULE_OPERATORS,
  type RuleAction,
  type RuleActionType,
  type RuleCondition,
  type RuleField,
  type RuleOperator,
  type ScreenedSender,
  type TranslateFn,
} from "./types";

type RulesLoadState =
  | { readonly status: "loading" }
  | { readonly status: "ready" }
  | { readonly status: "unavailable"; readonly message: string }
  | { readonly status: "error"; readonly message: string };

type GatekeeperLoadState = "loading" | "ready" | "error";

interface DraftCondition extends RuleCondition {
  readonly key: string;
}

interface DraftAction extends RuleAction {
  readonly key: string;
}

interface RuleDraft {
  readonly id: string | null;
  readonly name: string;
  readonly conditions: readonly DraftCondition[];
  readonly actions: readonly DraftAction[];
  readonly is_enabled: boolean;
  readonly stop_processing: boolean;
}

const GATEKEEPER_TABS: readonly GatekeeperTab[] = ["pending", "approved", "blocked"];

function isRuleField(value: unknown): value is RuleField {
  return typeof value === "string" && (RULE_FIELDS as readonly string[]).includes(value);
}

function isRuleOperator(value: unknown): value is RuleOperator {
  return typeof value === "string" && (RULE_OPERATORS as readonly string[]).includes(value);
}

function isRuleActionType(value: unknown): value is RuleActionType {
  return typeof value === "string" && (RULE_ACTIONS as readonly string[]).includes(value);
}

function parseAccountSummaries(resultJson: string | undefined): readonly MailRulesAccountSummary[] {
  if (!resultJson) return [];
  try {
    const raw: unknown = JSON.parse(resultJson);
    if (!Array.isArray(raw)) return [];
    const out: MailRulesAccountSummary[] = [];
    for (const item of raw) {
      if (typeof item !== "object" || item === null) continue;
      const rec = item as Record<string, unknown>;
      if (typeof rec.id === "string" && typeof rec.email === "string") {
        out.push({ id: rec.id, email: rec.email });
      }
    }
    return out;
  } catch {
    return [];
  }
}

function parseRules(resultJson: string | undefined): readonly MailRule[] | null {
  if (!resultJson) return null;
  try {
    const raw: unknown = JSON.parse(resultJson);
    if (!Array.isArray(raw)) return null;
    const out: MailRule[] = [];
    for (const item of raw) {
      if (typeof item !== "object" || item === null) continue;
      const row = item as Record<string, unknown>;
      if (typeof row.id !== "string" || typeof row.name !== "string") continue;

      const rawConditions = Array.isArray(row.conditions) ? row.conditions : [];
      const conditions: RuleCondition[] = [];
      for (const c of rawConditions) {
        if (typeof c !== "object" || c === null) continue;
        const cr = c as Record<string, unknown>;
        if (isRuleField(cr.field) && isRuleOperator(cr.operator) && typeof cr.value === "string") {
          conditions.push({ field: cr.field, operator: cr.operator, value: cr.value });
        }
      }

      const rawActions = Array.isArray(row.actions) ? row.actions : [];
      const actions: RuleAction[] = [];
      for (const a of rawActions) {
        if (typeof a !== "object" || a === null) continue;
        const ar = a as Record<string, unknown>;
        if (isRuleActionType(ar.type)) {
          actions.push({
            type: ar.type,
            value: typeof ar.value === "string" ? ar.value : null,
          });
        }
      }

      out.push({
        id: row.id,
        account_id: typeof row.account_id === "string" ? row.account_id : "",
        name: row.name,
        priority: typeof row.priority === "number" ? row.priority : out.length,
        is_enabled: row.is_enabled !== false,
        stop_processing: row.stop_processing === true,
        conditions,
        actions,
      });
    }
    // Defect #10 fix: sort by priority ascending.
    // CHECK: Contract "Ordering rules" says client does not sort by priority, while Defect #10
    // explicitly requires sorting by priority. Verify backend returns consistent priority values.
    return [...out].sort((a, b) => a.priority - b.priority);
  } catch {
    return null;
  }
}

/**
 * Formats a rule summary without hardcoded English curly quotes (fixes Korean/locale defect).
 */
function describeRule(rule: MailRule, t: TranslateFn): string {
  const condText = rule.conditions
    .map(c =>
      t("mailSettings.rules.conditionSummary", {
        field: t(`mailSettings.rules.fields.${c.field}`),
        operator: t(`mailSettings.rules.operators.${c.operator}`),
        value: c.value,
      }),
    )
    .join(` ${t("mailSettings.rules.andJoin")} `);

  const actText = rule.actions
    .map(a =>
      a.type === "move_to_folder"
        ? t("mailSettings.rules.actionMoveSummary", { folder: a.value ?? "" })
        : t(`mailSettings.rules.actions.${a.type}`),
    )
    .join(", ");

  return `${condText} → ${actText}`;
}

export function MailRulesScreen({
  isOffline,
  actions,
  helpers,
  theme = DEFAULT_MAIL_SETTINGS_THEME,
}: MailRulesScreenProps) {
  const { t } = helpers;
  const { fontScale } = useWindowDimensions();
  const isLargeText = fontScale >= theme.largeTextScale;

  // --- Independent Gatekeeper state (Defect #7 fix) ---
  const [gatekeeperStatus, setGatekeeperStatus] = useState<GatekeeperLoadState>("loading");
  const [gatekeeperEnabled, setGatekeeperEnabled] = useState(false);
  const [gatekeeperTab, setGatekeeperTab] = useState<GatekeeperTab>("pending");
  const [screenedSenders, setScreenedSenders] = useState<readonly ScreenedSender[]>([]);
  const [gatekeeperError, setGatekeeperError] = useState<string | null>(null);
  const [gatekeeperBusy, setGatekeeperBusy] = useState(false);
  const [gatekeeperToggleBusy, setGatekeeperToggleBusy] = useState(false);

  // --- Independent Mail Rules state ---
  const [rulesState, setRulesState] = useState<RulesLoadState>({ status: "loading" });
  const [accounts, setAccounts] = useState<readonly MailRulesAccountSummary[]>([]);
  const [accountId, setAccountId] = useState("");
  const [rules, setRules] = useState<readonly MailRule[]>([]);
  const [folderNames, setFolderNames] = useState<readonly string[]>([]);
  const [paneError, setPaneError] = useState<string | null>(null);
  const [rulesBusy, setRulesBusy] = useState(false);

  // --- Rule Editor state ---
  const [draft, setDraft] = useState<RuleDraft | null>(null);
  const [formError, setFormError] = useState<string | null>(null);
  const [saving, setSaving] = useState(false);

  const mountedRef = useRef(true);
  const rulesHasLoadedRef = useRef(false);
  const accountsLoadedRef = useRef(false);
  const accountIdRef = useRef("");
  const activeTabRef = useRef<GatekeeperTab>("pending");
  const gatekeeperRequestIdRef = useRef(0);
  const rulesRequestIdRef = useRef(0);
  const draftKeyCounterRef = useRef(0);

  accountIdRef.current = accountId;
  activeTabRef.current = gatekeeperTab;

  const nextDraftKey = useCallback((prefix: string): string => {
    draftKeyCounterRef.current += 1;
    return `${prefix}-${draftKeyCounterRef.current}`;
  }, []);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  // Defect #8 fix: stale-tab guard + surface real backend errors instead of silent fallback.
  const loadGatekeeper = useCallback(
    async (tab: GatekeeperTab) => {
      const requestId = ++gatekeeperRequestIdRef.current;
      setGatekeeperError(null);
      try {
        const [enabledVal, senders] = await Promise.all([
          actions.getAppSetting("mail.gatekeeper_enabled"),
          actions.listScreenedSenders(undefined, tab),
        ]);
        if (
          !mountedRef.current ||
          requestId !== gatekeeperRequestIdRef.current ||
          tab !== activeTabRef.current
        ) {
          return;
        }
        setGatekeeperEnabled(enabledVal === "true" || enabledVal === "1");
        setScreenedSenders(senders);
        setGatekeeperStatus("ready");
      } catch {
        if (!mountedRef.current || requestId !== gatekeeperRequestIdRef.current) return;
        setGatekeeperError(t("gatekeeper.loadFailed"));
        setGatekeeperStatus("error");
      }
    },
    [actions, t],
  );

  const loadFolders = useCallback(
    async (forAccountId: string) => {
      if (!forAccountId) {
        setFolderNames([]);
        return;
      }
      try {
        const folders = await actions.listFolders(forAccountId);
        if (!mountedRef.current || forAccountId !== accountIdRef.current) return;
        setFolderNames(folders.map(f => f.name).filter(Boolean));
      } catch {
        // Contract: folder listing errors are silently ignored.
      }
    },
    [actions],
  );

  const loadRulesFor = useCallback(
    async (forAccountId: string) => {
      if (!forAccountId) {
        setRules([]);
        rulesHasLoadedRef.current = true;
        setRulesState({ status: "ready" });
        return;
      }
      const requestId = ++rulesRequestIdRef.current;
      try {
        const res = await actions.mailListRules(forAccountId);
        if (
          !mountedRef.current ||
          forAccountId !== accountIdRef.current ||
          requestId !== rulesRequestIdRef.current
        ) {
          return;
        }
        if (!res.ok) {
          const classified = helpers.classifyFailure(
            res.error,
            t("mailSettings.rules.loadFailed"),
            t("mailSettings.common.serviceUnavailable"),
          );
          if (rulesHasLoadedRef.current) {
            setPaneError(classified.message);
          } else {
            setRulesState({ status: classified.status, message: classified.message });
          }
          return;
        }
        const parsed = parseRules(res.resultJson);
        if (parsed === null) {
          const msg = t("mailSettings.rules.loadFailed");
          if (rulesHasLoadedRef.current) {
            setPaneError(msg);
          } else {
            setRulesState({ status: "error", message: msg });
          }
          return;
        }
        rulesHasLoadedRef.current = true;
        setRules(parsed);
        setPaneError(null);
        setRulesState({ status: "ready" });
      } catch {
        if (!mountedRef.current || requestId !== rulesRequestIdRef.current) return;
        const msg = t("mailSettings.rules.loadFailed");
        if (rulesHasLoadedRef.current) {
          setPaneError(msg);
        } else {
          setRulesState({ status: "error", message: msg });
        }
      }
    },
    [actions, helpers, t],
  );

  const loadRules = useCallback(async () => {
    if (!rulesHasLoadedRef.current) {
      setRulesState({ status: "loading" });
    }
    let currentAccountId = accountIdRef.current;
    if (!accountsLoadedRef.current) {
      try {
        const res = await actions.mailListAccounts();
        if (!mountedRef.current) return;
        const options = res.ok ? parseAccountSummaries(res.resultJson) : [];
        accountsLoadedRef.current = true;
        setAccounts(options);
        const stillExists = options.some(o => o.id === currentAccountId);
        currentAccountId = stillExists ? currentAccountId : (options[0]?.id ?? "");
        accountIdRef.current = currentAccountId;
        setAccountId(currentAccountId);
        void loadFolders(currentAccountId);
      } catch {
        if (!mountedRef.current) return;
        accountsLoadedRef.current = true;
        setAccounts([]);
        currentAccountId = "";
        accountIdRef.current = "";
        setAccountId("");
      }
    }
    await loadRulesFor(currentAccountId);
  }, [actions, loadFolders, loadRulesFor]);

  useEffect(() => {
    void loadGatekeeper(activeTabRef.current);
    void loadRules();
  }, [loadGatekeeper, loadRules]);

  useEffect(() => {
    const unsubRules = actions.subscribeRulesChanged(() => {
      void loadRules();
    });
    const unsubAccounts = actions.subscribeAccountsChanged(() => {
      accountsLoadedRef.current = false;
      void loadRules();
    });
    return () => {
      unsubRules();
      unsubAccounts();
    };
  }, [actions, loadRules]);

  const handleToggleGatekeeper = useCallback(
    async (checked: boolean) => {
      if (gatekeeperToggleBusy || isOffline) return;
      const prev = gatekeeperEnabled;
      setGatekeeperToggleBusy(true);
      setGatekeeperEnabled(checked);
      setGatekeeperError(null);
      try {
        await actions.setGatekeeperEnabled(checked);
      } catch {
        if (!mountedRef.current) return;
        setGatekeeperEnabled(prev);
        setGatekeeperError(t("gatekeeper.toggleFailed"));
      } finally {
        if (mountedRef.current) setGatekeeperToggleBusy(false);
      }
    },
    [actions, gatekeeperEnabled, gatekeeperToggleBusy, isOffline, t],
  );

  const handleSelectTab = useCallback(
    (tab: GatekeeperTab) => {
      activeTabRef.current = tab;
      setGatekeeperTab(tab);
      void loadGatekeeper(tab);
    },
    [loadGatekeeper],
  );

  const handleScreenedAction = useCallback(
    async (actionKind: "approve" | "block" | "unblock", sender: ScreenedSender) => {
      if (gatekeeperBusy || isOffline) return;
      setGatekeeperBusy(true);
      setGatekeeperError(null);
      try {
        if (actionKind === "approve") {
          await actions.approveSender(sender.account_id, sender.sender_email);
        } else if (actionKind === "block") {
          await actions.blockSender(sender.account_id, sender.sender_email, true);
        } else {
          await actions.unblockSender(sender.account_id, sender.sender_email);
        }
        if (!mountedRef.current) return;
        await loadGatekeeper(activeTabRef.current);
      } catch {
        if (!mountedRef.current) return;
        setGatekeeperError(t("gatekeeper.loadFailed"));
      } finally {
        if (mountedRef.current) setGatekeeperBusy(false);
      }
    },
    [actions, gatekeeperBusy, isOffline, loadGatekeeper, t],
  );

  const selectAccount = useCallback(
    (nextId: string) => {
      if (nextId === accountIdRef.current) return;
      accountIdRef.current = nextId;
      setAccountId(nextId);
      setDraft(null);
      setFormError(null);
      setPaneError(null);
      setFolderNames([]);
      void loadFolders(nextId);
      void loadRulesFor(nextId);
    },
    [loadFolders, loadRulesFor],
  );

  const openNewRule = useCallback(() => {
    setFormError(null);
    setDraft({
      id: null,
      name: "",
      conditions: [{ key: nextDraftKey("cond"), field: "from", operator: "contains", value: "" }],
      actions: [{ key: nextDraftKey("act"), type: "move_to_folder", value: "" }],
      is_enabled: true,
      stop_processing: false,
    });
  }, [nextDraftKey]);

  const openEditRule = useCallback(
    (rule: MailRule) => {
      setFormError(null);
      setDraft({
        id: rule.id,
        name: rule.name,
        conditions:
          rule.conditions.length > 0
            ? rule.conditions.map(c => ({ ...c, key: nextDraftKey("cond") }))
            : [{ key: nextDraftKey("cond"), field: "from", operator: "contains", value: "" }],
        actions:
          rule.actions.length > 0
            ? rule.actions.map(a => ({ ...a, key: nextDraftKey("act") }))
            : [{ key: nextDraftKey("act"), type: "move_to_folder", value: "" }],
        is_enabled: rule.is_enabled,
        stop_processing: rule.stop_processing,
      });
    },
    [nextDraftKey],
  );

  const handleSaveRule = useCallback(async () => {
    if (!draft || saving || isOffline) return;
    const trimmedName = draft.name.trim();
    if (!trimmedName) {
      setFormError(t("mailSettings.rules.fillRequired"));
      return;
    }

    const cleanedConditions: RuleCondition[] = [];
    for (const c of draft.conditions) {
      if (c.field === "has_attachment") {
        cleanedConditions.push({
          field: "has_attachment",
          operator: "equals",
          value: c.value === "false" ? "false" : "true",
        });
      } else {
        const trimmedVal = c.value.trim();
        if (trimmedVal.length > 0) {
          cleanedConditions.push({ field: c.field, operator: c.operator, value: trimmedVal });
        }
      }
    }
    if (cleanedConditions.length === 0) {
      setFormError(t("mailSettings.rules.needCondition"));
      return;
    }

    if (draft.actions.length === 0) {
      setFormError(t("mailSettings.rules.needAction"));
      return;
    }
    const cleanedActions: RuleAction[] = [];
    for (const a of draft.actions) {
      if (a.type === "move_to_folder") {
        const folder = (a.value ?? "").trim();
        if (!folder) {
          setFormError(t("mailSettings.rules.needFolder"));
          return;
        }
        cleanedActions.push({ type: a.type, value: folder });
      } else {
        cleanedActions.push({ type: a.type, value: null });
      }
    }

    setSaving(true);
    setFormError(null);
    try {
      // Defect #9 fix: send `is_enabled` atomically in a single create/update call.
      // CHECK: Legacy backend omitted `is_enabled` on create and required a second upsert call;
      // ensure backend `mailUpsertRule` honors `is_enabled` on create.
      const payload = draft.id
        ? {
            id: draft.id,
            name: trimmedName,
            conditions: cleanedConditions,
            actions: cleanedActions,
            stop_processing: draft.stop_processing,
            is_enabled: draft.is_enabled,
          }
        : {
            account_id: accountIdRef.current,
            name: trimmedName,
            conditions: cleanedConditions,
            actions: cleanedActions,
            stop_processing: draft.stop_processing,
            is_enabled: draft.is_enabled,
          };

      const saved = await actions.mailUpsertRule(JSON.stringify(payload));
      if (!mountedRef.current) return;
      if (!saved.ok) {
        const key = helpers.mailSettingsFailureKey(saved.error, "mailSettings.rules.saveFailed");
        setFormError(t(key));
        return;
      }
      setDraft(null);
      await loadRulesFor(accountIdRef.current);
    } catch {
      if (!mountedRef.current) return;
      setFormError(t("mailSettings.rules.saveFailed"));
    } finally {
      if (mountedRef.current) setSaving(false);
    }
  }, [actions, draft, helpers, isOffline, loadRulesFor, saving, t]);

  const handleDeleteRule = useCallback(
    async (rule: MailRule) => {
      if (rulesBusy || isOffline) return;
      setRulesBusy(true);
      setPaneError(null);
      try {
        const confirmed = await actions.confirm({
          title: t("mailSettings.rules.deleteConfirmTitle"),
          message: t("mailSettings.rules.deleteConfirmMessage", { name: rule.name }),
          confirmLabel: t("mailSettings.rules.delete"),
          cancelLabel: t("common.cancel"),
          destructive: true,
        });
        if (!mountedRef.current || !confirmed) return;

        const res = await actions.mailDeleteRule(rule.id);
        if (!mountedRef.current) return;
        if (!res.ok) {
          setPaneError(t("mailSettings.rules.deleteFailed"));
          return;
        }
        setDraft(prev => (prev?.id === rule.id ? null : prev));
        await loadRulesFor(accountIdRef.current);
      } catch {
        if (!mountedRef.current) return;
        setPaneError(t("mailSettings.rules.deleteFailed"));
      } finally {
        if (mountedRef.current) setRulesBusy(false);
      }
    },
    [actions, isOffline, loadRulesFor, rulesBusy, t],
  );

  const handleMoveRule = useCallback(
    async (index: number, delta: -1 | 1) => {
      const target = index + delta;
      if (rulesBusy || isOffline || target < 0 || target >= rules.length) return;
      const reordered = [...rules];
      const current = reordered[index];
      const swapWith = reordered[target];
      if (!current || !swapWith) return;
      reordered[index] = swapWith;
      reordered[target] = current;

      setRulesBusy(true);
      setPaneError(null);
      try {
        const res = await actions.mailReorderRules(
          accountIdRef.current,
          JSON.stringify(reordered.map(r => r.id)),
        );
        if (!mountedRef.current) return;
        if (!res.ok) {
          setPaneError(t("mailSettings.rules.reorderFailed"));
          return;
        }
        setRules(reordered);
      } catch {
        if (!mountedRef.current) return;
        setPaneError(t("mailSettings.rules.reorderFailed"));
      } finally {
        if (mountedRef.current) setRulesBusy(false);
      }
    },
    [actions, isOffline, rules, rulesBusy, t],
  );

  const selectedAccount = useMemo(
    () => accounts.find(a => a.id === accountId) ?? null,
    [accountId, accounts],
  );

  return (
    <Screen testID="mail-rules-screen">
      <View style={{ gap: theme.space.xl }}>
        {isOffline ? (
          <View
            testID="mail-rules-offline-banner"
            accessibilityLiveRegion="polite"
            style={[
              styles.banner,
              {
                backgroundColor: theme.colors.surface,
                borderColor: theme.colors.border,
                borderRadius: theme.radius.control,
              },
            ]}
          >
            <Status kind="offline" label={t("mailSettings.common.offline")} />
            <Text style={{ color: theme.colors.textSecondary }}>
              {t("mailSettings.common.offlineMessage")}
            </Text>
          </View>
        ) : null}

        {/* --- Gatekeeper Section (independently loaded, Defect #7 fix) --- */}
        <View testID="gatekeeper-section" style={{ gap: theme.space.m }}>
          <RowGroup title={t("gatekeeper.title")}>
            <SwitchRow
              testID="gatekeeper-switch"
              title={t("gatekeeper.enable")}
              on={gatekeeperEnabled}
              disabled={gatekeeperToggleBusy || isOffline}
              onChange={checked => void handleToggleGatekeeper(checked)}
            />
          </RowGroup>

          {gatekeeperError ? (
            <ErrorNote
              message={gatekeeperError}
              action={{
                label: t("mailSettings.common.retry"),
                onPress: () => void loadGatekeeper(gatekeeperTab),
              }}
            />
          ) : null}

          <View
            accessibilityRole="tablist"
            style={[
              styles.sectionPad,
              isLargeText ? styles.stackedButtons : styles.inlineButtons,
            ]}
          >
            {GATEKEEPER_TABS.map(tab => {
              const selected = gatekeeperTab === tab;
              return (
                <Touch
                  key={tab}
                  testID={`gatekeeper-tab-${tab}`}
                  accessibilityRole="tab"
                  accessibilityLabel={t(`gatekeeper.tabs.${tab}`)}
                  accessibilityState={{ selected }}
                  onPress={() => handleSelectTab(tab)}
                  style={[
                    styles.tabButton,
                    {
                      backgroundColor: selected ? theme.colors.primary : theme.colors.control,
                      borderRadius: theme.radius.control,
                    },
                  ]}
                >
                  <Text
                    style={{
                      color: selected ? theme.colors.onPrimary : theme.colors.text,
                      fontWeight: selected ? "600" : "400",
                    }}
                  >
                    {t(`gatekeeper.tabs.${tab}`)}
                  </Text>
                </Touch>
              );
            })}
          </View>

          {gatekeeperStatus === "loading" ? (
            <Loading inline label={t("gatekeeper.loading")} />
          ) : screenedSenders.length === 0 ? (
            <EmptyState title={t("gatekeeper.empty")} />
          ) : (
            /* Defect #14 fix: use native List (dynamic row height) instead of fixed 56px windowing. */
            <View style={styles.screenedListWrap}>
              <List
                testID="gatekeeper-senders-list"
                data={screenedSenders}
                keyOf={s => `${s.account_id}:${s.sender_email}`}
                estimatedItemSize={72}
                renderItem={sender => (
                  <View
                    testID={`screened-sender-${sender.sender_email}`}
                    style={[
                      styles.senderCard,
                      {
                        backgroundColor: theme.colors.surface,
                        borderColor: theme.colors.border,
                        borderRadius: theme.radius.control,
                      },
                    ]}
                  >
                    <View style={{ gap: 2 }}>
                      <Text style={{ color: theme.colors.text, fontWeight: "600" }}>
                        {sender.sender_name || sender.sender_email}
                      </Text>
                      <Text style={{ color: theme.colors.textSecondary }}>
                        {sender.sender_email}
                      </Text>
                    </View>
                    <View style={isLargeText ? styles.stackedButtons : styles.wrapButtons}>
                      {gatekeeperTab === "pending" ? (
                        <>
                          <Button
                            testID={`sender-approve-${sender.sender_email}`}
                            kind="primary"
                            wide={isLargeText}
                            label={t("gatekeeper.approve")}
                            disabled={gatekeeperBusy || isOffline}
                            onPress={() => void handleScreenedAction("approve", sender)}
                          />
                          <Button
                            testID={`sender-block-${sender.sender_email}`}
                            kind="destructive"
                            wide={isLargeText}
                            label={t("gatekeeper.block")}
                            disabled={gatekeeperBusy || isOffline}
                            onPress={() => void handleScreenedAction("block", sender)}
                          />
                        </>
                      ) : null}
                      {gatekeeperTab === "approved" ? (
                        <Button
                          testID={`sender-block-${sender.sender_email}`}
                          kind="destructive"
                          wide={isLargeText}
                          label={t("gatekeeper.block")}
                          disabled={gatekeeperBusy || isOffline}
                          onPress={() => void handleScreenedAction("block", sender)}
                        />
                      ) : null}
                      {gatekeeperTab === "blocked" ? (
                        <Button
                          testID={`sender-unblock-${sender.sender_email}`}
                          kind="secondary"
                          wide={isLargeText}
                          label={t("gatekeeper.unblock")}
                          disabled={gatekeeperBusy || isOffline}
                          onPress={() => void handleScreenedAction("unblock", sender)}
                        />
                      ) : null}
                    </View>
                  </View>
                )}
              />
            </View>
          )}
        </View>

        {/* --- Mail Rules Section --- */}
        <View testID="mail-rules-section" style={{ gap: theme.space.m }}>
          {rulesState.status === "loading" ? (
            <Loading label={t("mailSettings.rules.loading")} />
          ) : rulesState.status === "unavailable" || rulesState.status === "error" ? (
            <ErrorNote
              message={rulesState.message}
              action={{ label: t("mailSettings.common.retry"), onPress: () => void loadRules() }}
            />
          ) : (
            <>
              <View style={[styles.sectionPad, styles.sectionHeaderRow]}>
                <Text
                  accessibilityRole="header"
                  style={{ color: theme.colors.text, fontWeight: "700", flex: 1 }}
                >
                  {t("mailSettings.rules.title")}
                </Text>
                {accountId ? (
                  <Button
                    testID="add-rule-button"
                    kind="primary"
                    label={t("mailSettings.rules.addRule")}
                    disabled={draft !== null || isOffline}
                    onPress={openNewRule}
                  />
                ) : null}
              </View>

              {accounts.length > 1 ? (
                <View style={[styles.sectionPad, styles.accountSelectorRow]}>
                  <Text style={{ color: theme.colors.textSecondary, flex: 1 }}>
                    {selectedAccount?.email ?? ""}
                  </Text>
                  <MenuButton
                    testID="mail-rules-account-selector"
                    label={t("mailSettings.rules.selectAccount")}
                    actions={accounts.map(acc => ({
                      label: acc.email,
                      selected: acc.id === accountId,
                      onSelect: () => selectAccount(acc.id),
                    }))}
                  />
                </View>
              ) : null}

              {paneError ? <ErrorNote message={paneError} /> : null}

              {rules.length === 0 ? (
                <EmptyState
                  title={
                    accountId
                      ? t("mailSettings.rules.empty")
                      : t("mailSettings.rules.noAccounts")
                  }
                />
              ) : (
                <View style={{ gap: theme.space.m }}>
                  {rules.map((rule, idx) => (
                    <View
                      key={rule.id}
                      testID={`rule-row-${rule.id}`}
                      style={[
                        styles.ruleCard,
                        {
                          backgroundColor: theme.colors.surface,
                          borderColor: theme.colors.border,
                          borderRadius: theme.radius.card,
                          gap: theme.space.s,
                        },
                      ]}
                    >
                      <Row
                        title={
                          rule.is_enabled
                            ? rule.name
                            : `${rule.name}${t("mailSettings.rules.disabledSuffix")}`
                        }
                        detail={describeRule(rule, t)}
                      />
                      <View style={isLargeText ? styles.stackedButtons : styles.wrapButtons}>
                        <Button
                          testID={`rule-edit-${rule.id}`}
                          kind="secondary"
                          wide={isLargeText}
                          label={t("mailSettings.common.edit")}
                          disabled={draft !== null || rulesBusy}
                          onPress={() => openEditRule(rule)}
                        />
                        <Button
                          testID={`rule-up-${rule.id}`}
                          kind="secondary"
                          wide={isLargeText}
                          label={t("mailSettings.common.moveUp")}
                          disabled={idx === 0 || rulesBusy || isOffline}
                          onPress={() => void handleMoveRule(idx, -1)}
                        />
                        <Button
                          testID={`rule-down-${rule.id}`}
                          kind="secondary"
                          wide={isLargeText}
                          label={t("mailSettings.common.moveDown")}
                          disabled={idx === rules.length - 1 || rulesBusy || isOffline}
                          onPress={() => void handleMoveRule(idx, 1)}
                        />
                        <Button
                          testID={`rule-delete-${rule.id}`}
                          kind="destructive"
                          wide={isLargeText}
                          label={t("mailSettings.rules.delete")}
                          disabled={rulesBusy || isOffline}
                          onPress={() => void handleDeleteRule(rule)}
                        />
                      </View>
                    </View>
                  ))}
                </View>
              )}

              {/* --- Rule Editor --- */}
              {draft !== null ? (
                <View
                  testID="rule-editor"
                  style={[
                    styles.editorCard,
                    {
                      backgroundColor: theme.colors.surface,
                      borderColor: theme.colors.border,
                      borderRadius: theme.radius.card,
                      gap: theme.space.m,
                    },
                  ]}
                >
                  <Text accessibilityRole="header" style={{ color: theme.colors.text, fontWeight: "700" }}>
                    {draft.id ? t("mailSettings.rules.editRule") : t("mailSettings.rules.newRule")}
                  </Text>

                  <View style={styles.fieldGroup}>
                    <Text style={{ color: theme.colors.text }}>{t("mailSettings.rules.name")}</Text>
                    <TextInput
                      testID="rule-name-input"
                      accessibilityLabel={t("mailSettings.rules.name")}
                      value={draft.name}
                      onChangeText={name => setDraft(prev => (prev ? { ...prev, name } : prev))}
                      editable={!saving}
                      style={[
                        styles.input,
                        {
                          color: theme.colors.text,
                          borderColor: theme.colors.inputBorder,
                          backgroundColor: theme.colors.raised,
                          borderRadius: theme.radius.control,
                        },
                      ]}
                    />
                  </View>

                  <Text style={{ color: theme.colors.text, fontWeight: "600" }}>
                    {t("mailSettings.rules.conditions")}
                  </Text>
                  {draft.conditions.map(cond => (
                    <View
                      key={cond.key}
                      testID={`condition-row-${cond.key}`}
                      style={[
                        styles.subCard,
                        { borderColor: theme.colors.border, borderRadius: theme.radius.control },
                      ]}
                    >
                      <View style={styles.pickerRow}>
                        <Text style={{ color: theme.colors.text, flex: 1 }}>
                          {t(`mailSettings.rules.fields.${cond.field}`)}
                        </Text>
                        <MenuButton
                          testID={`condition-field-${cond.key}`}
                          label={t("mailSettings.rules.selectField")}
                          actions={RULE_FIELDS.map(field => ({
                            label: t(`mailSettings.rules.fields.${field}`),
                            selected: cond.field === field,
                            disabled: saving,
                            onSelect: () => {
                              setDraft(prev => {
                                if (!prev) return prev;
                                return {
                                  ...prev,
                                  conditions: prev.conditions.map(c => {
                                    if (c.key !== cond.key) return c;
                                    if (field === "has_attachment") {
                                      return { ...c, field, operator: "equals", value: "true" };
                                    }
                                    return {
                                      ...c,
                                      field,
                                      value: c.field === "has_attachment" ? "" : c.value,
                                    };
                                  }),
                                };
                              });
                            },
                          }))}
                        />
                      </View>

                      {cond.field === "has_attachment" ? (
                        <View style={styles.pickerRow}>
                          <Text style={{ color: theme.colors.text, flex: 1 }}>
                            {cond.value === "false"
                              ? t("mailSettings.rules.booleanFalse")
                              : t("mailSettings.rules.booleanTrue")}
                          </Text>
                          <MenuButton
                            testID={`condition-bool-${cond.key}`}
                            label={t("mailSettings.rules.selectAttachmentValue")}
                            actions={[
                              {
                                label: t("mailSettings.rules.booleanTrue"),
                                selected: cond.value !== "false",
                                disabled: saving,
                                onSelect: () =>
                                  setDraft(prev =>
                                    prev
                                      ? {
                                          ...prev,
                                          conditions: prev.conditions.map(c =>
                                            c.key === cond.key ? { ...c, value: "true" } : c,
                                          ),
                                        }
                                      : prev,
                                  ),
                              },
                              {
                                label: t("mailSettings.rules.booleanFalse"),
                                selected: cond.value === "false",
                                disabled: saving,
                                onSelect: () =>
                                  setDraft(prev =>
                                    prev
                                      ? {
                                          ...prev,
                                          conditions: prev.conditions.map(c =>
                                            c.key === cond.key ? { ...c, value: "false" } : c,
                                          ),
                                        }
                                      : prev,
                                  ),
                              },
                            ]}
                          />
                        </View>
                      ) : (
                        <>
                          <View style={styles.pickerRow}>
                            <Text style={{ color: theme.colors.text, flex: 1 }}>
                              {t(`mailSettings.rules.operators.${cond.operator}`)}
                            </Text>
                            <MenuButton
                              testID={`condition-operator-${cond.key}`}
                              label={t("mailSettings.rules.selectOperator")}
                              actions={RULE_OPERATORS.map(op => ({
                                label: t(`mailSettings.rules.operators.${op}`),
                                selected: cond.operator === op,
                                disabled: saving,
                                onSelect: () =>
                                  setDraft(prev =>
                                    prev
                                      ? {
                                          ...prev,
                                          conditions: prev.conditions.map(c =>
                                            c.key === cond.key ? { ...c, operator: op } : c,
                                          ),
                                        }
                                      : prev,
                                  ),
                              }))}
                            />
                          </View>
                          <TextInput
                            testID={`condition-value-${cond.key}`}
                            accessibilityLabel={t("mailSettings.rules.conditionValue")}
                            value={cond.value}
                            onChangeText={value =>
                              setDraft(prev =>
                                prev
                                  ? {
                                      ...prev,
                                      conditions: prev.conditions.map(c =>
                                        c.key === cond.key ? { ...c, value } : c,
                                      ),
                                    }
                                  : prev,
                              )
                            }
                            editable={!saving}
                            style={[
                              styles.input,
                              {
                                color: theme.colors.text,
                                borderColor: theme.colors.inputBorder,
                                backgroundColor: theme.colors.raised,
                                borderRadius: theme.radius.control,
                              },
                            ]}
                          />
                        </>
                      )}

                      <Button
                        testID={`condition-remove-${cond.key}`}
                        kind="plain"
                        label={t("mailSettings.rules.removeCondition")}
                        disabled={draft.conditions.length === 1 || saving}
                        onPress={() =>
                          setDraft(prev =>
                            prev
                              ? {
                                  ...prev,
                                  conditions: prev.conditions.filter(c => c.key !== cond.key),
                                }
                              : prev,
                          )
                        }
                      />
                    </View>
                  ))}

                  <Button
                    testID="add-condition-button"
                    kind="secondary"
                    wide={isLargeText}
                    label={t("mailSettings.rules.addCondition")}
                    disabled={saving}
                    onPress={() =>
                      setDraft(prev =>
                        prev
                          ? {
                              ...prev,
                              conditions: [
                                ...prev.conditions,
                                {
                                  key: nextDraftKey("cond"),
                                  field: "from",
                                  operator: "contains",
                                  value: "",
                                },
                              ],
                            }
                          : prev,
                      )
                    }
                  />

                  <Text style={{ color: theme.colors.text, fontWeight: "600" }}>
                    {t("mailSettings.rules.actionsHeading")}
                  </Text>
                  {draft.actions.map(act => (
                    <View
                      key={act.key}
                      testID={`action-row-${act.key}`}
                      style={[
                        styles.subCard,
                        { borderColor: theme.colors.border, borderRadius: theme.radius.control },
                      ]}
                    >
                      <View style={styles.pickerRow}>
                        <Text style={{ color: theme.colors.text, flex: 1 }}>
                          {t(`mailSettings.rules.actions.${act.type}`)}
                        </Text>
                        <MenuButton
                          testID={`action-type-${act.key}`}
                          label={t("mailSettings.rules.selectAction")}
                          actions={RULE_ACTIONS.map(actionType => ({
                            label: t(`mailSettings.rules.actions.${actionType}`),
                            selected: act.type === actionType,
                            disabled: saving,
                            onSelect: () =>
                              setDraft(prev =>
                                prev
                                  ? {
                                      ...prev,
                                      actions: prev.actions.map(a =>
                                        a.key === act.key
                                          ? {
                                              ...a,
                                              type: actionType,
                                              value:
                                                actionType === "move_to_folder"
                                                  ? (a.value ?? "")
                                                  : null,
                                            }
                                          : a,
                                      ),
                                    }
                                  : prev,
                              ),
                          }))}
                        />
                      </View>

                      {act.type === "move_to_folder" ? (
                        <View style={{ gap: theme.space.xs }}>
                          <TextInput
                            testID={`action-folder-${act.key}`}
                            accessibilityLabel={t("mailSettings.rules.folderName")}
                            value={act.value ?? ""}
                            onChangeText={value =>
                              setDraft(prev =>
                                prev
                                  ? {
                                      ...prev,
                                      actions: prev.actions.map(a =>
                                        a.key === act.key ? { ...a, value } : a,
                                      ),
                                    }
                                  : prev,
                              )
                            }
                            editable={!saving}
                            style={[
                              styles.input,
                              {
                                color: theme.colors.text,
                                borderColor: theme.colors.inputBorder,
                                backgroundColor: theme.colors.raised,
                                borderRadius: theme.radius.control,
                              },
                            ]}
                          />
                          {/* Defect #14 fix: native folder picker menu instead of HTML <datalist>. */}
                          {folderNames.length > 0 ? (
                            <View style={styles.pickerRow}>
                              <Text style={{ color: theme.colors.textSecondary, flex: 1 }}>
                                {t("mailSettings.rules.chooseFolder")}
                              </Text>
                              <MenuButton
                                testID={`action-folder-picker-${act.key}`}
                                label={t("mailSettings.rules.chooseFolder")}
                                actions={folderNames.map(folder => ({
                                  label: folder,
                                  selected: act.value === folder,
                                  disabled: saving,
                                  onSelect: () =>
                                    setDraft(prev =>
                                      prev
                                        ? {
                                            ...prev,
                                            actions: prev.actions.map(a =>
                                              a.key === act.key ? { ...a, value: folder } : a,
                                            ),
                                          }
                                        : prev,
                                    ),
                                }))}
                              />
                            </View>
                          ) : null}
                        </View>
                      ) : null}

                      <Button
                        testID={`action-remove-${act.key}`}
                        kind="plain"
                        label={t("mailSettings.rules.removeAction")}
                        disabled={draft.actions.length === 1 || saving}
                        onPress={() =>
                          setDraft(prev =>
                            prev
                              ? {
                                  ...prev,
                                  actions: prev.actions.filter(a => a.key !== act.key),
                                }
                              : prev,
                          )
                        }
                      />
                    </View>
                  ))}

                  <Button
                    testID="add-action-button"
                    kind="secondary"
                    wide={isLargeText}
                    label={t("mailSettings.rules.addAction")}
                    disabled={saving}
                    onPress={() =>
                      setDraft(prev =>
                        prev
                          ? {
                              ...prev,
                              actions: [
                                ...prev.actions,
                                { key: nextDraftKey("act"), type: "move_to_folder", value: "" },
                              ],
                            }
                          : prev,
                      )
                    }
                  />

                  <SwitchRow
                    testID="rule-enabled-switch"
                    title={t("mailSettings.rules.enabled")}
                    on={draft.is_enabled}
                    disabled={saving}
                    onChange={is_enabled =>
                      setDraft(prev => (prev ? { ...prev, is_enabled } : prev))
                    }
                  />
                  <SwitchRow
                    testID="rule-stop-switch"
                    title={t("mailSettings.rules.stopProcessing")}
                    on={draft.stop_processing}
                    disabled={saving}
                    onChange={stop_processing =>
                      setDraft(prev => (prev ? { ...prev, stop_processing } : prev))
                    }
                  />

                  {formError ? <ErrorNote message={formError} /> : null}

                  <View style={isLargeText ? styles.stackedButtons : styles.inlineButtons}>
                    <Button
                      testID="rule-save-button"
                      kind="primary"
                      wide={isLargeText}
                      label={t("common.save")}
                      busy={saving}
                      disabled={saving || isOffline}
                      onPress={() => void handleSaveRule()}
                    />
                    <Button
                      testID="rule-cancel-button"
                      kind="secondary"
                      wide={isLargeText}
                      label={t("common.cancel")}
                      disabled={saving}
                      onPress={() => {
                        setDraft(null);
                        setFormError(null);
                      }}
                    />
                  </View>
                </View>
              ) : null}
            </>
          )}
        </View>
      </View>
    </Screen>
  );
}

const styles = StyleSheet.create({
  sectionPad: { paddingHorizontal: 16 },
  sectionHeaderRow: { flexDirection: "row", alignItems: "center", gap: 10 },
  accountSelectorRow: { flexDirection: "row", alignItems: "center", gap: 10 },
  banner: {
    marginHorizontal: 16,
    padding: 12,
    borderWidth: StyleSheet.hairlineWidth,
    flexDirection: "row",
    alignItems: "center",
    gap: 10,
  },
  tabButton: {
    minHeight: 44,
    paddingHorizontal: 14,
    paddingVertical: 10,
    alignItems: "center",
    justifyContent: "center",
  },
  screenedListWrap: { maxHeight: 320 },
  senderCard: {
    marginHorizontal: 16,
    marginBottom: 8,
    padding: 12,
    borderWidth: StyleSheet.hairlineWidth,
    gap: 8,
  },
  ruleCard: {
    marginHorizontal: 16,
    padding: 14,
    borderWidth: StyleSheet.hairlineWidth,
  },
  editorCard: {
    marginHorizontal: 16,
    padding: 16,
    borderWidth: StyleSheet.hairlineWidth,
  },
  subCard: {
    padding: 12,
    borderWidth: StyleSheet.hairlineWidth,
    gap: 8,
  },
  pickerRow: {
    flexDirection: "row",
    alignItems: "center",
    gap: 8,
  },
  fieldGroup: { gap: 6 },
  input: {
    minHeight: 48,
    paddingHorizontal: 12,
    paddingVertical: 10,
    borderWidth: StyleSheet.hairlineWidth,
  },
  inlineButtons: { flexDirection: "row", gap: 10 },
  wrapButtons: { flexDirection: "row", flexWrap: "wrap", gap: 8 },
  stackedButtons: { flexDirection: "column", gap: 8 },
});
