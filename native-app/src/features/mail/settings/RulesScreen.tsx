import type { NativeStackScreenProps } from "@react-navigation/native-stack";
import { useCallback, useEffect, useLayoutEffect, useRef, useState } from "react";
import { Alert, StyleSheet, View } from "react-native";

import { EmptyState, ErrorNote, headerActions, Loading, type MenuAction, Row, RowGroup, Screen, space, SwitchRow, Text } from "../../../ui";
import { mailError, useAccounts, useMailStore, type Wire } from "../data";
import type { MailParams } from "../lists/params";
import { useNotices } from "../reader/Notices";
import { describeRule, GATEKEEPER_TABS, type GatekeeperTab, isGatekeeperOn, moveRuleInList, pickAccountId } from "./rules";
import { rulesWords as say } from "./words/rules";

type Props = NativeStackScreenProps<MailParams, "MailRules">;

export function RulesScreen({ navigation }: Props) {
  const store = useMailStore();
  const { source } = store;
  const accounts = useAccounts();
  const notices = useNotices();

  const mountedRef = useRef(true);
  const accountIdRef = useRef("");
  const rulesSeq = useRef(0);
  const gatekeeperSeq = useRef(0);

  const [accountId, setAccountId] = useState("");
  const [rules, setRules] = useState<readonly Wire.MailRule[] | null>(null);
  const [rulesFailed, setRulesFailed] = useState(false);
  const [busyRuleId, setBusyRuleId] = useState<string | null>(null);

  const [gatekeeperEnabled, setGatekeeperEnabled] = useState(false);
  const [gatekeeperToggleBusy, setGatekeeperToggleBusy] = useState(false);
  const [gatekeeperTab, setGatekeeperTab] = useState<GatekeeperTab>("pending");
  const [screenedSenders, setScreenedSenders] = useState<readonly Wire.ScreenedSender[]>([]);
  const [gatekeeperFailed, setGatekeeperFailed] = useState(false);
  const [gatekeeperBusy, setGatekeeperBusy] = useState(false);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  useLayoutEffect(() => {
    navigation.setOptions({
      title: say.title,
      ...headerActions(
        accountId ? [{ icon: "add", label: say.addRule, onPress: () => navigation.navigate("MailRule", { accountId }) }] : [],
      ),
    });
  }, [navigation, accountId]);

  const loadRules = useCallback(
    async (forAccountId: string) => {
      const seq = ++rulesSeq.current;
      if (!forAccountId) {
        setRules([]);
        setRulesFailed(false);
        return;
      }
      try {
        const list = await source.call("ListMailRules", forAccountId);
        if (!mountedRef.current || seq !== rulesSeq.current || forAccountId !== accountIdRef.current) return;
        setRules(list);
        setRulesFailed(false);
      } catch (error) {
        if (!mountedRef.current || seq !== rulesSeq.current || forAccountId !== accountIdRef.current) return;
        console.warn("[mail] rules were not read", mailError(error).code);
        setRulesFailed(true);
      }
    },
    [source],
  );

  const loadGatekeeper = useCallback(
    async (tab: GatekeeperTab) => {
      const seq = ++gatekeeperSeq.current;
      const enabledValue = await source.call("GetAppSetting", "mail.gatekeeper_enabled").catch(() => null);
      if (!mountedRef.current || seq !== gatekeeperSeq.current) return;
      setGatekeeperEnabled(isGatekeeperOn(enabledValue));
      try {
        const list = await source.call("ListScreenedSenders", "", tab);
        if (!mountedRef.current || seq !== gatekeeperSeq.current) return;
        setScreenedSenders(list);
        setGatekeeperFailed(false);
      } catch (error) {
        if (!mountedRef.current || seq !== gatekeeperSeq.current) return;
        console.warn("[mail] screened senders were not read", mailError(error).code);
        setGatekeeperFailed(true);
      }
    },
    [source],
  );

  useEffect(() => {
    if (!accounts.value) return;
    const nextId = pickAccountId(accounts.value, accountIdRef.current);
    if (nextId !== accountIdRef.current || rules === null) {
      accountIdRef.current = nextId;
      setAccountId(nextId);
      void loadRules(nextId);
    }
  }, [accounts.value, loadRules, rules]);

  useEffect(() => {
    void loadGatekeeper(gatekeeperTab);
  }, [loadGatekeeper, gatekeeperTab]);

  useEffect(() => {
    const unsubscribeFocus = navigation.addListener("focus", () => {
      if (accountIdRef.current) void loadRules(accountIdRef.current);
    });
    const unsubscribeEvent = store.onEvent((event) => {
      if (event.kind === "gatekeeperPending") void loadGatekeeper(gatekeeperTab);
    });
    return () => {
      unsubscribeFocus();
      unsubscribeEvent();
    };
  }, [navigation, store, loadRules, loadGatekeeper, gatekeeperTab]);

  function selectAccount(nextId: string) {
    if (nextId === accountIdRef.current) return;
    accountIdRef.current = nextId;
    setAccountId(nextId);
    setRulesFailed(false);
    void loadRules(nextId);
  }

  async function toggleRule(rule: Wire.MailRule) {
    if (busyRuleId || !rules) return;
    const previous = rules;
    const nextEnabled = !rule.is_enabled;
    setBusyRuleId(rule.id);
    setRules(rules.map((item) => (item.id === rule.id ? { ...item, is_enabled: nextEnabled } : item)));
    try {
      await source.call("UpdateMailRule", { id: rule.id, is_enabled: nextEnabled });
    } catch (error) {
      console.warn("[mail] rule toggle failed", mailError(error).code);
      if (mountedRef.current) {
        setRules(previous);
        notices.fail(say.errors.toggle);
      }
    } finally {
      if (mountedRef.current) setBusyRuleId(null);
    }
  }

  async function reorderRule(index: number, direction: "up" | "down") {
    if (busyRuleId || !rules) return;
    const current = rules[index];
    const next = moveRuleInList(rules, index, direction);
    if (!current || !next) return;
    const previous = rules;
    setBusyRuleId(current.id);
    setRules(next);
    try {
      await source.call(
        "ReorderMailRules",
        accountIdRef.current,
        next.map((rule) => rule.id),
      );
    } catch (error) {
      console.warn("[mail] rule reorder failed", mailError(error).code);
      if (mountedRef.current) {
        setRules(previous);
        notices.fail(say.errors.reorder);
      }
    } finally {
      if (mountedRef.current) setBusyRuleId(null);
    }
  }

  async function removeRule(rule: Wire.MailRule) {
    if (busyRuleId || !rules) return;
    const previous = rules;
    setBusyRuleId(rule.id);
    setRules(rules.filter((item) => item.id !== rule.id));
    try {
      await source.call("DeleteMailRule", rule.id);
    } catch (error) {
      console.warn("[mail] rule delete failed", mailError(error).code);
      if (mountedRef.current) {
        setRules(previous);
        notices.fail(say.errors.delete);
      }
    } finally {
      if (mountedRef.current) setBusyRuleId(null);
    }
  }

  function confirmDelete(rule: Wire.MailRule) {
    Alert.alert(say.deleteConfirm.title(rule.name), say.deleteConfirm.message, [
      { text: say.deleteConfirm.cancel, style: "cancel" },
      { text: say.deleteConfirm.confirm, style: "destructive", onPress: () => void removeRule(rule) },
    ]);
  }

  async function toggleGatekeeper(next: boolean) {
    if (gatekeeperToggleBusy) return;
    const previous = gatekeeperEnabled;
    setGatekeeperToggleBusy(true);
    setGatekeeperEnabled(next);
    try {
      await source.call("SetGatekeeperEnabled", next);
    } catch (error) {
      console.warn("[mail] gatekeeper toggle failed", mailError(error).code);
      if (mountedRef.current) {
        setGatekeeperEnabled(previous);
        notices.fail(say.gatekeeper.toggleFailed);
      }
    } finally {
      if (mountedRef.current) setGatekeeperToggleBusy(false);
    }
  }

  async function updateSender(sender: Wire.ScreenedSender, action: "approve" | "block" | "unblock") {
    if (gatekeeperBusy) return;
    const previous = screenedSenders;
    setGatekeeperBusy(true);
    setScreenedSenders(screenedSenders.filter((item) => !(item.account_id === sender.account_id && item.sender_email === sender.sender_email)));
    try {
      if (action === "approve") await source.call("ApproveSender", sender.account_id, sender.sender_email);
      else if (action === "block") await source.call("BlockSender", sender.account_id, sender.sender_email, true);
      else await source.call("UnblockSender", sender.account_id, sender.sender_email);
      await loadGatekeeper(gatekeeperTab);
    } catch (error) {
      console.warn("[mail] screened sender update failed", mailError(error).code);
      if (mountedRef.current) {
        setScreenedSenders(previous);
        notices.fail(say.gatekeeper.actionFailed);
      }
    } finally {
      if (mountedRef.current) setGatekeeperBusy(false);
    }
  }

  function ruleActions(rule: Wire.MailRule, index: number, total: number): MenuAction[] {
    return [
      { label: say.actions.edit, icon: "edit", onSelect: () => navigation.navigate("MailRule", { accountId, ruleId: rule.id }) },
      { label: rule.is_enabled ? say.actions.disable : say.actions.enable, icon: rule.is_enabled ? "stop" : "check", onSelect: () => void toggleRule(rule) },
      { label: say.actions.moveUp, icon: "collapse", disabled: index === 0, onSelect: () => void reorderRule(index, "up") },
      { label: say.actions.moveDown, icon: "expand", disabled: index === total - 1, onSelect: () => void reorderRule(index, "down") },
      { label: say.actions.delete, icon: "delete", destructive: true, onSelect: () => confirmDelete(rule) },
    ];
  }

  function senderActions(sender: Wire.ScreenedSender): MenuAction[] {
    const actions: MenuAction[] = [];
    if (gatekeeperTab !== "approved") {
      actions.push({
        label: gatekeeperTab === "blocked" ? say.gatekeeper.unblock : say.gatekeeper.approve,
        icon: "check",
        onSelect: () => void updateSender(sender, gatekeeperTab === "blocked" ? "unblock" : "approve"),
      });
    }
    if (gatekeeperTab !== "blocked") {
      actions.push({
        label: say.gatekeeper.block,
        icon: "stop",
        destructive: true,
        onSelect: () => void updateSender(sender, "block"),
      });
    }
    return actions;
  }

  if (accounts.value === null) {
    return accounts.error ? <EmptyState title={say.loadFailed} action={{ label: say.retry, onPress: () => void accounts.refresh() }} /> : <Loading label={say.loading} />;
  }
  if (accountId && rules === null) {
    return rulesFailed ? <EmptyState title={say.loadFailed} action={{ label: say.retry, onPress: () => void loadRules(accountId) }} /> : <Loading label={say.loading} />;
  }

  const accountList = accounts.value;
  const activeAccount = accountList.find((item) => item.id === accountId);
  const shownRules = rules ?? [];

  return (
    <Screen testID="mail-rules">
      <View style={styles.body}>
        <RowGroup title={say.rulesTitle} footer={accountId ? say.rulesFooter : undefined}>
          {accountList.length > 1 ? (
            <Row
              testID="rules-account"
              title={say.account}
              value={activeAccount?.email ?? ""}
              choices={accountList.map((item) => ({
                label: item.email,
                selected: item.id === accountId,
                onSelect: () => selectAccount(item.id),
              }))}
            />
          ) : null}
          {rulesFailed ? <ErrorNote message={say.loadFailed} action={{ label: say.retry, onPress: () => void loadRules(accountId) }} /> : null}
          {shownRules.map((rule, index) => (
            <Row
              key={rule.id}
              testID={`rule-${rule.id}`}
              title={rule.is_enabled ? rule.name : `${rule.name} ${say.disabledSuffix}`}
              detail={describeRule(rule, say)}
              disabled={busyRuleId === rule.id}
              choices={ruleActions(rule, index, shownRules.length)}
            />
          ))}
          {shownRules.length === 0 ? (
            <Text variant="secondary" color="textSecondary" style={styles.empty}>
              {accountId ? say.empty : say.noAccounts}
            </Text>
          ) : null}
        </RowGroup>

        <RowGroup title={say.gatekeeper.title}>
          <SwitchRow
            testID="gatekeeper-switch"
            title={say.gatekeeper.enable}
            detail={say.gatekeeper.enableDetail}
            on={gatekeeperEnabled}
            disabled={gatekeeperToggleBusy}
            onChange={(next) => void toggleGatekeeper(next)}
          />
          <Row
            testID="gatekeeper-tab"
            title={say.gatekeeper.filter}
            value={say.gatekeeper.tabs[gatekeeperTab]}
            choices={GATEKEEPER_TABS.map((tab) => ({
              label: say.gatekeeper.tabs[tab],
              selected: tab === gatekeeperTab,
              onSelect: () => setGatekeeperTab(tab),
            }))}
          />
          {gatekeeperFailed ? <ErrorNote message={say.gatekeeper.loadFailed} action={{ label: say.retry, onPress: () => void loadGatekeeper(gatekeeperTab) }} /> : null}
          {screenedSenders.map((sender) => (
            <Row
              key={`${sender.account_id}:${sender.sender_email}`}
              testID={`sender-${sender.sender_email}`}
              title={sender.sender_name || sender.sender_email}
              detail={sender.sender_email}
              disabled={gatekeeperBusy}
              choices={senderActions(sender)}
            />
          ))}
          {!gatekeeperFailed && screenedSenders.length === 0 ? (
            <Text variant="secondary" color="textSecondary" style={styles.empty}>
              {say.gatekeeper.empty}
            </Text>
          ) : null}
        </RowGroup>
      </View>
    </Screen>
  );
}

const styles = StyleSheet.create({
  body: { gap: space.m },
  empty: { paddingHorizontal: space.l, paddingVertical: space.m },
});
