import { useEffect, useMemo, useRef, useState } from "react";
import {
  ActivityIndicator,
  Modal,
  Platform,
  StyleSheet,
  Text,
  TextInput,
  useWindowDimensions,
  View,
} from "react-native";

import { Button } from "../../ui/Button";
import { EmptyState } from "../../ui/EmptyState";
import { ErrorNote } from "../../ui/ErrorNote";
import { List } from "../../ui/List";
import { Loading } from "../../ui/Loading";
import { MenuButton } from "../../ui/MenuButton";
import type { MenuAction } from "../../ui/menuTypes";
import { QuestionCard } from "../../ui/QuestionCard";
import { Row, RowGroup, SwitchRow } from "../../ui/Row";
import { Screen } from "../../ui/Screen";
import { Sheet } from "../../ui/Sheet";
import { Status } from "../../ui/Status";
import {
  DEFAULT_SUPERVISOR_THEME,
  getSupervisorStrings,
  LARGE_TEXT_SCALE,
  RADIUS,
  SPACE,
  type ChatMessage,
  type PendingDecision,
  type SupervisorChatScreenProps,
} from "./types";

type ActiveSheet = "harnesses" | "inspector" | null;

function defaultRequestId(): string {
  if (
    typeof globalThis.crypto !== "undefined" &&
    typeof globalThis.crypto.randomUUID === "function"
  ) {
    return globalThis.crypto.randomUUID();
  }
  return `req-${Date.now()}-${Math.random().toString(36).slice(2, 10)}`;
}

/**
 * Supervisor chat surface with pinned decisions, Harnesses & Details sheets,
 * offline/reconnecting queueing, and double-tap protection (Contract §4, §5, §6, §7).
 */
export function SupervisorChatScreen({
  variant,
  fill,
  language,
  panelState,
  hostConnection,
  holderReachable,
  isOffline,
  holderMachineId,
  botId,
  computerLabel,
  supervisorRunning = true,
  threadId = null,
  threadTitle = null,
  messages,
  queuedCount,
  decisions,
  harnesses,
  activityItems = [],
  banner = null,
  planLimit = null,
  menuItems = [],
  refreshing = false,
  slowLoading = false,
  actions,
  deps,
}: SupervisorChatScreenProps) {
  const say = getSupervisorStrings(language);
  const colors = deps?.theme ?? DEFAULT_SUPERVISOR_THEME;
  const { fontScale } = useWindowDimensions();
  const largeText = fontScale >= LARGE_TEXT_SCALE;

  const [activeSheet, setActiveSheet] = useState<ActiveSheet>(null);
  const [draft, setDraft] = useState("");
  const [sendingMessage, setSendingMessage] = useState(false);
  const [actionError, setActionError] = useState<string | null>(null);
  const [sessionBusy, setSessionBusy] = useState(false);
  const [pendingAnswers, setPendingAnswers] = useState<
    Record<string, { readonly choice: number; readonly state: "sending" | "sent" }>
  >({});
  const [customReplies, setCustomReplies] = useState<Record<string, string>>(
    {},
  );
  const [sendingReplyKey, setSendingReplyKey] = useState<string | null>(null);
  const [busyHarnessId, setBusyHarnessId] = useState<string | null>(null);

  // Fixes Defect #16: allow `threadId = null` to clear active thread and do not
  // echo `onThreadChange` back when the parent prop drives the change.
  const [activeThreadId, setActiveThreadId] = useState<string | null>(threadId);
  useEffect(() => {
    setActiveThreadId(threadId);
  }, [threadId]);

  // Publish presence whenever title or queued count changes (Contract §4).
  useEffect(() => {
    deps?.publishChatPresence?.({ threadTitle, queued: queuedCount });
  }, [deps, queuedCount, threadTitle]);

  // Keep a stable requestId while a send is in flight to avoid duplicate turns (Defect #5).
  const inFlightRequestIdRef = useRef<string | null>(null);

  const effectiveComputerLabel = computerLabel?.trim()
    ? computerLabel
    : say.defaultComputerLabel;
  const hasDetailsContent =
    Boolean(deps?.renderActivityContent) || activityItems.length > 0;
  const sheetReadOnly = !holderReachable || isOffline;
  const reconnecting = !holderReachable || hostConnection !== "live";

  // Fixes Defect #15: do NOT require `botId !== null` to offer Stop/Start session controls;
  // `botId === null` is the holder's default bot on single-bot accounts.
  // CHECK: Verify backend `phoneSupervisorSession` accepts `botId: null` for the default bot.
  const canControlSession =
    Boolean(actions.controlSession) &&
    holderMachineId !== null &&
    holderReachable &&
    !isOffline;

  const sortedDecisions = useMemo(
    () => [...decisions].sort((a, b) => a.createdAtMs - b.createdAtMs),
    [decisions],
  );

  const handleSendMessage = async () => {
    const trimmed = draft.trim();
    if (!trimmed || sendingMessage) return;

    // CHECK: Contract §5 keeps chat writable (`readOnly={false}`) when the holder is out of reach
    // so sends queue via `useHeldMessageDelivery`, while Contract §7 states offline panel writes
    // return `SUPERVISOR_OFFLINE`. Confirm whether `actions.sendMessage` enqueues locally here.
    const requestId =
      inFlightRequestIdRef.current ??
      (deps?.createRequestId ?? defaultRequestId)();
    inFlightRequestIdRef.current = requestId;
    setSendingMessage(true);
    setActionError(null);
    try {
      const result = await actions.sendMessage(trimmed, requestId);
      if (result.ok) {
        deps?.haptic?.("commit");
        setDraft("");
      } else {
        deps?.haptic?.("error");
        setActionError(result.message);
      }
    } finally {
      inFlightRequestIdRef.current = null;
      setSendingMessage(false);
    }
  };

  const handleAnswerDecision = async (
    decision: PendingDecision,
    displayChoiceIndex: number,
    orderedOptions: readonly { readonly index: number }[],
  ) => {
    const key = `${decision.sessionRef}:${decision.promptId}`;
    if (pendingAnswers[key]) return;
    const originalOption = orderedOptions[displayChoiceIndex];
    if (!originalOption) return;

    setPendingAnswers((prev) => ({
      ...prev,
      [key]: { choice: displayChoiceIndex, state: "sending" },
    }));
    setActionError(null);
    try {
      const result = await actions.answerDecision(
        decision,
        originalOption.index,
      );
      if (result.ok) {
        deps?.haptic?.("success");
        setPendingAnswers((prev) => ({
          ...prev,
          [key]: { choice: displayChoiceIndex, state: "sent" },
        }));
      } else {
        deps?.haptic?.("error");
        setActionError(result.message);
        setPendingAnswers((prev) => {
          const next = { ...prev };
          delete next[key];
          return next;
        });
      }
    } catch {
      deps?.haptic?.("error");
      setPendingAnswers((prev) => {
        const next = { ...prev };
        delete next[key];
        return next;
      });
    }
  };

  const handleReplyDecision = async (decision: PendingDecision) => {
    if (!actions.replyDecision) return;
    const key = `${decision.sessionRef}:${decision.promptId}`;
    const text = (customReplies[key] ?? "").trim();
    if (!text || sendingReplyKey !== null) return;

    setSendingReplyKey(key);
    setActionError(null);
    try {
      const result = await actions.replyDecision(decision, text);
      if (result.ok) {
        deps?.haptic?.("success");
        setCustomReplies((prev) => {
          const next = { ...prev };
          delete next[key];
          return next;
        });
      } else {
        deps?.haptic?.("error");
        setActionError(result.message);
      }
    } finally {
      setSendingReplyKey(null);
    }
  };

  const handleControlSession = async (verb: "start" | "stop") => {
    if (!actions.controlSession || sessionBusy) return;
    setSessionBusy(true);
    setActionError(null);
    try {
      const result = await actions.controlSession(verb);
      if (result.ok) {
        deps?.haptic?.("success");
      } else {
        deps?.haptic?.("error");
        setActionError(result.message);
      }
    } finally {
      setSessionBusy(false);
    }
  };

  const handleToggleHarness = async (harnessId: string, enabled: boolean) => {
    if (!actions.toggleHarness || sheetReadOnly || busyHarnessId !== null) {
      return;
    }
    setBusyHarnessId(harnessId);
    setActionError(null);
    try {
      const result = await actions.toggleHarness(harnessId, enabled);
      if (!result.ok) {
        deps?.haptic?.("error");
        setActionError(result.message);
      }
    } finally {
      setBusyHarnessId(null);
    }
  };

  const overflowActions: readonly MenuAction[] = useMemo(() => {
    const items: MenuAction[] = [
      {
        label: say.harnesses,
        onSelect: () => setActiveSheet("harnesses"),
      },
      {
        label: say.bots,
        onSelect: actions.openBotSwitcher,
      },
    ];
    if (canControlSession) {
      items.push({
        label: supervisorRunning ? say.stopSupervisor : say.startSupervisor,
        destructive: supervisorRunning,
        disabled: sessionBusy,
        onSelect: () =>
          void handleControlSession(supervisorRunning ? "stop" : "start"),
      });
    }
    for (const extra of menuItems) {
      if (!items.some((item) => item.label === extra.label)) {
        items.push(extra);
      }
    }
    return items;
  }, [
    actions.openBotSwitcher,
    canControlSession,
    menuItems,
    say.bots,
    say.harnesses,
    say.startSupervisor,
    say.stopSupervisor,
    sessionBusy,
    supervisorRunning,
  ]);

  if (panelState.kind === "loading") {
    return (
      <View style={styles.root} testID="supervisor-chat-loading">
        <Loading
          label={say.loadingChat}
          slow={
            slowLoading
              ? {
                  message: say.loadingSlow,
                  onRetry: () => void actions.refresh(),
                }
              : undefined
          }
        />
      </View>
    );
  }

  if (panelState.kind === "unsupported") {
    return (
      <Screen testID="supervisor-chat-unsupported">
        <EmptyState
          title={say.unsupportedTitle}
          message={say.unsupportedMessage}
          action={{ label: say.tryAgain, onPress: () => void actions.refresh() }}
        />
      </Screen>
    );
  }

  if (panelState.kind === "unhosted") {
    return (
      <Screen testID="supervisor-chat-unhosted">
        <EmptyState
          title={say.unhostedTitle}
          message={panelState.message}
          action={{
            label: say.openBotList,
            onPress: actions.openBotSwitcher,
          }}
        />
      </Screen>
    );
  }

  if (panelState.kind === "reconnecting" && panelState.gone) {
    return (
      <Screen testID="supervisor-chat-gone">
        <View style={styles.stack}>
          <ErrorNote
            message={panelState.message ?? say.goneMessage}
            action={{
              label: say.openBotList,
              onPress: actions.openBotSwitcher,
            }}
          />
        </View>
      </Screen>
    );
  }

  // Fixes Defect #17: Details button and overflow menu are available in both `fill = true`
  // and `fill = false` modes rather than being silently dropped when `fill = false`.
  // CHECK: Confirm desired header chrome layout when `fill = false` on compact phone screens.
  const headerBar = (
    <View
      style={[
        styles.header,
        largeText ? styles.headerStacked : styles.headerRow,
        { borderBottomColor: colors.border },
      ]}
    >
      {!fill ? (
        <Text
          accessibilityRole="header"
          style={[styles.heading, { color: colors.text }]}
        >
          {say.chatHeading}
        </Text>
      ) : (
        <Text
          accessibilityRole="header"
          style={[styles.title, { color: colors.text }]}
        >
          {threadTitle ?? say.chatTitle}
        </Text>
      )}
      <View
        style={[
          styles.headerActions,
          largeText && styles.headerActionsStacked,
        ]}
      >
        {hasDetailsContent ? (
          <Button
            testID="open-inspector-button"
            kind="secondary"
            label={say.details}
            onPress={() => setActiveSheet("inspector")}
          />
        ) : null}
        {variant === "wide" ? (
          <MenuButton
            testID="supervisor-overflow-menu"
            label={say.moreActions}
            actions={overflowActions}
          />
        ) : (
          <>
            <Button
              testID="open-harnesses-button"
              kind="secondary"
              label={say.harnesses}
              onPress={() => setActiveSheet("harnesses")}
            />
            {menuItems.length > 0 || canControlSession ? (
              <MenuButton
                testID="supervisor-overflow-menu"
                label={say.moreActions}
                actions={overflowActions}
              />
            ) : null}
          </>
        )}
      </View>
    </View>
  );

  const listHeader = (
    <View style={styles.banners}>
      {planLimit ? (
        <ErrorNote message={planLimit.message} />
      ) : null}
      {isOffline ? (
        <ErrorNote
          message={say.offlineBanner}
          action={{ label: say.tryAgain, onPress: () => void actions.refresh() }}
        />
      ) : null}
      {!isOffline && (reconnecting || panelState.kind === "reconnecting") ? (
        <View
          testID="reconnecting-indicator"
          accessible
          accessibilityRole="progressbar"
          accessibilityLiveRegion="polite"
          accessibilityLabel={say.reconnecting}
          style={[
            styles.reconnectingBar,
            { backgroundColor: colors.surface, borderColor: colors.border },
          ]}
        >
          <ActivityIndicator size="small" color={colors.textSecondary} />
          <Text style={[styles.reconnectingText, { color: colors.textSecondary }]}>
            {panelState.kind === "reconnecting" && panelState.message
              ? panelState.message
              : say.reconnecting}
          </Text>
        </View>
      ) : null}
      {banner ? <ErrorNote message={banner.message} /> : null}
      {actionError ? <ErrorNote message={actionError} /> : null}
      {queuedCount > 0 ? (
        <View
          accessibilityLiveRegion="polite"
          style={[styles.queuedBar, { backgroundColor: colors.surface }]}
        >
          <Status kind="waiting" label={say.queuedNotice(queuedCount)} />
        </View>
      ) : null}
      {holderMachineId && deps?.renderVoiceControl ? (
        <View style={styles.voiceSlot}>
          {deps.renderVoiceControl({
            machineId: holderMachineId,
            disabled: !holderReachable || isOffline,
          })}
        </View>
      ) : null}
    </View>
  );

  const renderMessage = (item: ChatMessage) => {
    const isUser = item.role === "user";
    const statusLabel =
      item.deliveryState === "queued"
        ? say.queuedStatus
        : item.deliveryState === "sending"
          ? say.sendingStatus
          : item.deliveryState === "failed"
            ? say.failedStatus
            : null;
    return (
      <View
        testID={`chat-message-${item.id}`}
        accessible
        accessibilityLabel={`${item.role}: ${item.text}${statusLabel ? `, ${statusLabel}` : ""}`}
        style={[
          styles.messageBubble,
          isUser
            ? [styles.userBubble, { backgroundColor: colors.primary }]
            : [
                styles.supervisorBubble,
                { backgroundColor: colors.surface, borderColor: colors.border },
              ],
        ]}
      >
        <Text
          style={[
            styles.messageText,
            { color: isUser ? colors.onPrimary : colors.text },
          ]}
        >
          {item.text}
        </Text>
        {statusLabel ? (
          <Text
            style={[
              styles.messageMeta,
              { color: isUser ? colors.onPrimary : colors.textSecondary },
            ]}
          >
            {statusLabel}
          </Text>
        ) : null}
      </View>
    );
  };

  return (
    <View
      style={styles.root}
      testID="supervisor-chat-screen"
      accessibilityLabel={
        activeThreadId ? `${say.chatTitle} (${activeThreadId})` : say.chatTitle
      }
    >
      {headerBar}

      <View style={styles.feed}>
        <List
          testID="supervisor-chat-feed"
          data={messages}
          keyOf={(item) => item.id}
          renderItem={renderMessage}
          estimatedItemSize={72}
          header={listHeader}
          empty={
            <EmptyState
              title={say.emptyChatTitle}
              message={say.emptyChatMessage}
            />
          }
          onRefresh={() => void actions.refresh()}
          refreshing={refreshing}
        />
      </View>

      {sortedDecisions.length > 0 ? (
        <View
          testID="pinned-decisions"
          accessibilityLabel={say.pendingDecisionsHeader}
          style={[styles.decisionsDock, { borderTopColor: colors.border }]}
        >
          {sortedDecisions.map((decision) => {
            const key = `${decision.sessionRef}:${decision.promptId}`;
            // CHECK: Contract §2 puts the recommended option first (`[...recommended, ...rest]`),
            // whereas `QuestionCard` numbers choices 1..N to match the terminal prompt.
            // We order recommended first per Contract §2 and map back to `original.index` on tap.
            const orderedOptions = [
              ...decision.options.filter((opt) => opt.recommended),
              ...decision.options.filter((opt) => !opt.recommended),
            ];
            const recommendedDisplayIndex = orderedOptions.findIndex(
              (opt) => opt.recommended,
            );
            const replyText = customReplies[key] ?? "";
            return (
              <View key={key} style={styles.decisionItem}>
                <QuestionCard
                  question={decision.question}
                  from={decision.from}
                  detail={decision.detail}
                  choices={orderedOptions.map((opt) => opt.label)}
                  recommended={
                    recommendedDisplayIndex >= 0
                      ? recommendedDisplayIndex
                      : undefined
                  }
                  answer={pendingAnswers[key]}
                  onAnswer={(displayIndex) =>
                    void handleAnswerDecision(
                      decision,
                      displayIndex,
                      orderedOptions,
                    )
                  }
                />
                {actions.replyDecision ? (
                  <View
                    style={[
                      styles.customReplyRow,
                      largeText && styles.composerStacked,
                    ]}
                  >
                    <TextInput
                      testID={`decision-reply-input-${decision.promptId}`}
                      accessibilityLabel={`${say.customReplyLabel}: ${decision.question}`}
                      placeholder={say.customReplyPlaceholder}
                      placeholderTextColor={colors.textTertiary}
                      value={replyText}
                      editable={sendingReplyKey !== key}
                      onChangeText={(value) =>
                        setCustomReplies((prev) => ({ ...prev, [key]: value }))
                      }
                      style={[
                        styles.input,
                        {
                          color: colors.text,
                          backgroundColor: colors.raised,
                          borderColor: colors.inputBorder,
                        },
                      ]}
                    />
                    <Button
                      testID={`decision-reply-send-${decision.promptId}`}
                      kind="secondary"
                      label={say.sendReply}
                      busy={sendingReplyKey === key}
                      disabled={!replyText.trim() || sendingReplyKey !== null}
                      wide={largeText}
                      onPress={() => void handleReplyDecision(decision)}
                    />
                  </View>
                ) : null}
              </View>
            );
          })}
        </View>
      ) : null}

      {/* Contract §4: Chat composer stays writable (`readOnly={false}`) even when holder is unreachable. */}
      <View
        style={[
          styles.composer,
          largeText ? styles.composerStacked : styles.composerRow,
          { backgroundColor: colors.raised, borderTopColor: colors.border },
        ]}
      >
        <TextInput
          testID="supervisor-chat-input"
          accessibilityLabel={say.messageInputLabel}
          placeholder={say.messagePlaceholder}
          placeholderTextColor={colors.textTertiary}
          value={draft}
          onChangeText={setDraft}
          multiline
          editable={!sendingMessage}
          returnKeyType={Platform.OS === "ios" ? "default" : "send"}
          style={[
            styles.input,
            styles.composerInput,
            {
              color: colors.text,
              backgroundColor: colors.surface,
              borderColor: colors.inputBorder,
            },
          ]}
        />
        <Button
          testID="supervisor-chat-send"
          kind="primary"
          label={say.send}
          busy={sendingMessage}
          disabled={!draft.trim() || sendingMessage}
          wide={largeText}
          onPress={() => void handleSendMessage()}
        />
      </View>

      <Modal
        visible={activeSheet !== null}
        animationType="slide"
        presentationStyle="pageSheet"
        onRequestClose={() => setActiveSheet(null)}
      >
        {activeSheet === "harnesses" ? (
          <Sheet
            title={say.harnesses}
            onClose={() => setActiveSheet(null)}
            scrolls
          >
            <Screen testID="supervisor-harnesses-sheet">
              {sheetReadOnly ? (
                <View style={styles.sheetNote}>
                  <ErrorNote
                    message={say.readOnlySheetNotice(effectiveComputerLabel)}
                  />
                </View>
              ) : null}
              {harnesses.length === 0 ? (
                <EmptyState
                  title={say.noHarnessesTitle}
                  message={say.noHarnessesMessage}
                />
              ) : (
                <RowGroup>
                  {harnesses.map((harness) =>
                    actions.toggleHarness ? (
                      <SwitchRow
                        key={harness.id}
                        testID={`harness-switch-${harness.id}`}
                        title={harness.name}
                        detail={harness.detail}
                        on={harness.enabled}
                        disabled={sheetReadOnly || busyHarnessId === harness.id}
                        onChange={(next) =>
                          void handleToggleHarness(harness.id, next)
                        }
                      />
                    ) : (
                      <Row
                        key={harness.id}
                        testID={`harness-row-${harness.id}`}
                        title={harness.name}
                        detail={harness.detail}
                        status={harness.status}
                        disabled={sheetReadOnly}
                      />
                    ),
                  )}
                </RowGroup>
              )}
            </Screen>
          </Sheet>
        ) : null}

        {activeSheet === "inspector" ? (
          <Sheet
            title={say.details}
            onClose={() => setActiveSheet(null)}
            scrolls
          >
            <Screen testID="supervisor-inspector-sheet">
              {sheetReadOnly ? (
                <View style={styles.sheetNote}>
                  <ErrorNote
                    message={say.readOnlySheetNotice(effectiveComputerLabel)}
                  />
                </View>
              ) : null}
              {deps?.renderActivityContent ? (
                deps.renderActivityContent()
              ) : activityItems.length === 0 ? (
                <EmptyState
                  title={say.noActivityTitle}
                  message={say.noActivityMessage}
                />
              ) : (
                <RowGroup>
                  {activityItems.map((entry) => (
                    <Row
                      key={entry.id}
                      testID={`inspector-item-${entry.id}`}
                      title={entry.title}
                      detail={entry.detail}
                      value={entry.timestampLabel}
                      status={entry.status}
                    />
                  ))}
                </RowGroup>
              )}
              {botId !== null || holderMachineId !== null ? (
                <RowGroup>
                  <Row
                    title={say.defaultComputerLabel}
                    value={effectiveComputerLabel}
                  />
                </RowGroup>
              ) : null}
            </Screen>
          </Sheet>
        ) : null}
      </Modal>
    </View>
  );
}

const styles = StyleSheet.create({
  root: { flex: 1 },
  stack: { gap: SPACE.m },
  header: {
    paddingHorizontal: SPACE.l,
    paddingVertical: SPACE.m,
    borderBottomWidth: StyleSheet.hairlineWidth,
    gap: SPACE.s,
  },
  headerRow: {
    flexDirection: "row",
    alignItems: "center",
    justifyContent: "space-between",
  },
  headerStacked: {
    flexDirection: "column",
    alignItems: "stretch",
  },
  heading: { fontSize: 22, fontWeight: "700", flexShrink: 1 },
  title: { fontSize: 17, fontWeight: "600", flexShrink: 1 },
  headerActions: {
    flexDirection: "row",
    alignItems: "center",
    flexWrap: "wrap",
    gap: SPACE.s,
  },
  headerActionsStacked: {
    justifyContent: "flex-start",
  },
  feed: { flex: 1 },
  banners: { gap: SPACE.s, paddingVertical: SPACE.s },
  reconnectingBar: {
    marginHorizontal: SPACE.l,
    paddingHorizontal: SPACE.m,
    paddingVertical: SPACE.s,
    borderRadius: RADIUS.control,
    borderWidth: StyleSheet.hairlineWidth,
    flexDirection: "row",
    alignItems: "center",
    gap: SPACE.s,
  },
  reconnectingText: { flex: 1, fontSize: 14 },
  queuedBar: {
    marginHorizontal: SPACE.l,
    paddingHorizontal: SPACE.m,
    paddingVertical: SPACE.s,
    borderRadius: RADIUS.control,
  },
  voiceSlot: { paddingHorizontal: SPACE.l },
  messageBubble: {
    marginHorizontal: SPACE.l,
    marginVertical: SPACE.xs,
    paddingHorizontal: SPACE.m,
    paddingVertical: SPACE.s,
    borderRadius: RADIUS.card,
    maxWidth: "85%",
  },
  userBubble: { alignSelf: "flex-end" },
  supervisorBubble: {
    alignSelf: "flex-start",
    borderWidth: StyleSheet.hairlineWidth,
  },
  messageText: { fontSize: 16, lineHeight: 22 },
  messageMeta: { fontSize: 12, marginTop: SPACE.xs, opacity: 0.85 },
  decisionsDock: {
    borderTopWidth: StyleSheet.hairlineWidth,
    paddingVertical: SPACE.s,
    gap: SPACE.s,
  },
  decisionItem: { gap: SPACE.s },
  customReplyRow: {
    flexDirection: "row",
    alignItems: "center",
    gap: SPACE.s,
    paddingHorizontal: SPACE.l,
  },
  composer: {
    paddingHorizontal: SPACE.l,
    paddingVertical: SPACE.m,
    borderTopWidth: StyleSheet.hairlineWidth,
    gap: SPACE.s,
  },
  composerRow: { flexDirection: "row", alignItems: "flex-end" },
  composerStacked: { flexDirection: "column", alignItems: "stretch" },
  input: {
    minHeight: 44,
    paddingHorizontal: SPACE.m,
    paddingVertical: SPACE.s,
    borderRadius: RADIUS.control,
    borderWidth: StyleSheet.hairlineWidth,
    fontSize: 16,
  },
  composerInput: { flex: 1, maxHeight: 140 },
  sheetNote: { paddingBottom: SPACE.m },
});
