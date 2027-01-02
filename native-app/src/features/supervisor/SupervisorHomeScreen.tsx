import { useEffect, useMemo, useRef, useState } from "react";
import {
  BackHandler,
  Keyboard,
  RefreshControl,
  ScrollView,
  StyleSheet,
  Text,
  useWindowDimensions,
  View,
} from "react-native";

import { Button, IconButton } from "../../ui/Button";
import { EmptyState } from "../../ui/EmptyState";
import { ErrorNote } from "../../ui/ErrorNote";
import { Loading } from "../../ui/Loading";
import { MenuButton } from "../../ui/MenuButton";
import { Row, RowGroup } from "../../ui/Row";
import { SupervisorDecisionItem, SupervisorDecisionPager, SupervisorWaitingList } from "./SupervisorDecisions";
import { SupervisorSessionsScreen } from "./SupervisorSessionsScreen";
import {
  buildDecisionShelfLabel,
  buildTriageMenuActions,
  copyForLocale,
  decisionKey,
  type DecisionShelfItem,
  LARGE_TEXT_SCALE,
  needsYouCount,
  panelMissingText,
  partitionSessions,
  type PhoneSupervisorSubview,
  RUNNING_PREVIEW_LIMIT,
  type SessionsFilterTab,
  type SupervisorFeedEvent,
  type SupervisorHomeScreenProps,
  type SupervisorMenuAction,
  type SupervisorSnapshot,
  type SupervisorView,
  TRANSCRIPT_LIMIT,
} from "./types";

const DEFAULT_BOT_ID = "default";

function extractSnapshotAndView(state: SupervisorHomeScreenProps["state"]): {
  readonly snapshot: SupervisorSnapshot | null;
  readonly view: SupervisorView | null;
} {
  if (state.kind === "ready") {
    return { snapshot: state.snapshot, view: state.view };
  }
  if (state.kind === "reconnecting" || state.kind === "offline" || state.kind === "error") {
    return {
      snapshot: state.cachedSnapshot ?? null,
      view: state.cachedView ?? null,
    };
  }
  return { snapshot: null, view: null };
}

/**
 * Main Supervisor screen for React Native / Expo.
 * Covers Section 1 (Home, Layout Modes & Navigation), Section 2 (Hub Chat & Notices),
 * Section 3 (Approvals, Questions & Sealed Secret Requests), and Section 4 (Sessions, Waiting Rows & Triage),
 * with slot-backed navigation to Section 5 subviews.
 */
export function SupervisorHomeScreen(props: SupervisorHomeScreenProps) {
  const {
    state,
    locale = "en",
    copy: copyOverride,
    botId,
    machineId,
    chat = false,
    chatThreadId,
    noCall = false,
    voicePort = null,
    suppressSetupCard = false,
    hasPrView = false,
    hasOrchestration = false,
    conversationMessageCount = 0,
    notices: leaseNotices = [],
    feedback,
    switcher,
    resume,
    settings,
    focused,
    controls,
    actions,
    triage,
    onRefresh,
    refreshing = false,
    onSnoozeWake,
    onStartSession,
    onOpenAccount,
    onOpenAppearance,
    onOpenMachines,
    onExportTranscript,
    now = Date.now,
    components,
    helpers,
  } = props;

  const copy = copyOverride ?? copyForLocale(locale);
  const { fontScale } = useWindowDimensions();
  const largeText = fontScale >= LARGE_TEXT_SCALE;

  const { snapshot, view } = extractSnapshotAndView(state);
  const ready = Boolean(snapshot && view && !snapshot.setupRequired);
  const chatFirst = Boolean(chat && ready && view);

  const [subview, setSubview] = useState<PhoneSupervisorSubview>("home");
  const [sessionsInitialTab, setSessionsInitialTab] = useState<SessionsFilterTab>("all");
  const [activeChatThreadId, setActiveChatThreadId] = useState<string | null>(chatThreadId ?? null);
  const [keyboardOpen, setKeyboardOpen] = useState(false);
  const [selectedDecisionKey, setSelectedDecisionKey] = useState<string | null>(null);
  const [focusedDecisionId, setFocusedDecisionId] = useState<string | null>(null);
  const [noticeSeenAt, setNoticeSeenAt] = useState<Record<string, number>>({});
  const [pendingUndoIds, setPendingUndoIds] = useState<ReadonlySet<string>>(() => new Set());

  const scrollRef = useRef<ScrollView | null>(null);

  // Sync deep-linked chat thread ID when controlled via props.
  useEffect(() => {
    if (chatThreadId !== undefined) {
      setActiveChatThreadId(chatThreadId ?? null);
    }
  }, [chatThreadId]);

  // Hide resume bar whenever the soft keyboard is open.
  useEffect(() => {
    const showSub = Keyboard.addListener("keyboardDidShow", () => setKeyboardOpen(true));
    const hideSub = Keyboard.addListener("keyboardDidHide", () => setKeyboardOpen(false));
    return () => {
      showSub.remove();
      hideSub.remove();
    };
  }, []);

  // CHECK: Web contract used useOverlayHistory(subview !== "home"); in React Native we bind Android BackHandler
  // and provide an explicit Back button in the subview header.
  useEffect(() => {
    if (subview === "home") return;
    const sub = BackHandler.addEventListener("hardwareBackPress", () => {
      setSubview("home");
      return true;
    });
    return () => sub.remove();
  }, [subview]);

  // CHECK: Web contract used scrollRef.current?.scrollTo?.({ top: 0 }); React Native ScrollView uses { y: 0 }.
  useEffect(() => {
    scrollRef.current?.scrollTo({ y: 0, animated: false });
  }, [subview]);

  // Report decision and handling counts to mood store on change.
  const phoneMoodId = botId ?? DEFAULT_BOT_ID;
  const decisionsCount = view?.decisions.length ?? 0;
  const handlingCount = view?.handling.length ?? 0;
  useEffect(() => {
    helpers?.setSupervisorDecisions?.(phoneMoodId, decisionsCount, handlingCount);
  }, [helpers, phoneMoodId, decisionsCount, handlingCount]);

  // Snooze wake subscription.
  const rawSessions = snapshot?.sessions ?? [];
  useEffect(() => {
    if (!helpers?.scheduleSnoozeWake) return;
    const wakeHandler = onSnoozeWake ?? onRefresh;
    if (!wakeHandler) return;
    return helpers.scheduleSnoozeWake(rawSessions, now(), wakeHandler);
  }, [helpers, rawSessions, now, onSnoozeWake, onRefresh]);

  // Stable decision selection keyed by `${sessionRef}\u0000${promptId}`.
  const decisions = view?.decisions ?? [];
  const selectedDecisionIdx = useMemo(() => {
    if (decisions.length === 0) return 0;
    if (selectedDecisionKey !== null) {
      const idx = decisions.findIndex((d) => decisionKey(d) === selectedDecisionKey);
      if (idx >= 0) return idx;
    }
    return 0;
  }, [decisions, selectedDecisionKey]);

  const selectDecisionByIndex = (nextIndex: number) => {
    const target = decisions[nextIndex];
    if (target) {
      setSelectedDecisionKey(decisionKey(target));
    }
  };

  // Decision deep link: matches sessionRef across decisions (works in both non-chat and chat-first; fixes Defect #9).
  const focusedRef = useRef(focused);
  focusedRef.current = focused;
  useEffect(() => {
    if (!focused || !view) return;
    const matchIdx = view.decisions.findIndex((d) => d.sessionRef === focused.sessionRef);
    if (matchIdx >= 0) {
      const match = view.decisions[matchIdx];
      setSubview("home");
      setSelectedDecisionKey(decisionKey(match));
      setFocusedDecisionId(`decision:${match.promptId}`);
      focusedRef.current?.done();
      return;
    }
    const waitingMatch = view.waitingRows.some((w) => w.sessionRef === focused.sessionRef);
    if (waitingMatch) {
      setSubview("home");
      focusedRef.current?.done();
    }
  }, [focused, view]);

  // Active notice keys (fixes Defects #7 and #8: only pin timestamps when condition is actually active,
  // and include feedback error/notice keys so their timestamps do not drift).
  const missingText = panelMissingText(state, copy);
  const activeNoticeKeys = useMemo(() => {
    const keys: string[] = [];
    for (const item of leaseNotices) keys.push(item.key);
    if (missingText) keys.push("panel-missing");
    if (view?.setupRequired && !suppressSetupCard) keys.push("setup");
    if (view?.paused) keys.push("paused");
    if (view && view.unsupervisedHosts.length > 0) keys.push("unsupervised");
    if (feedback?.error) keys.push(`feedback-error:${feedback.error.id}`);
    if (feedback?.notice) keys.push(`feedback:${feedback.notice.id}`);
    if (state.kind === "offline") keys.push("offline");
    if (state.kind === "error") keys.push("panel-error");
    return keys;
  }, [
    leaseNotices,
    missingText,
    view,
    suppressSetupCard,
    feedback?.error,
    feedback?.notice,
    state.kind,
  ]);

  const activeKeysSignature = activeNoticeKeys.join("\u0001");
  useEffect(() => {
    setNoticeSeenAt((prev) => {
      const activeSet = new Set(activeNoticeKeys);
      let changed = false;
      const next: Record<string, number> = {};
      const stamp = now();
      for (const key of activeNoticeKeys) {
        if (prev[key] !== undefined) {
          next[key] = prev[key];
        } else {
          next[key] = stamp;
          changed = true;
        }
      }
      for (const existingKey of Object.keys(prev)) {
        if (!activeSet.has(existingKey)) {
          changed = true;
        }
      }
      return changed ? next : prev;
    });
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [activeKeysSignature]);

  const currentNow = now();

  // Build notices as SupervisorFeedEvent entries.
  const noticeEvents = useMemo<readonly SupervisorFeedEvent[]>(() => {
    const items: SupervisorFeedEvent[] = [];
    const seenAt = (key: string) => noticeSeenAt[key] ?? currentNow;

    for (const item of leaseNotices) {
      items.push({
        key: `notice:${item.key}`,
        atMs: seenAt(item.key),
        label: copy.headsUp,
        title: item.title,
        body: item.body,
        tone: item.tone ?? "info",
        role: "status",
      });
    }

    if (missingText) {
      items.push({
        key: "notice:panel-missing",
        atMs: seenAt("panel-missing"),
        label: copy.headsUp,
        title: missingText,
        tone: "warning",
        role: "status",
      });
    }

    if (view?.setupRequired && !suppressSetupCard) {
      items.push({
        key: "notice:setup",
        atMs: seenAt("setup"),
        label: copy.headsUp,
        title: copy.setupTitle,
        body: copy.setupBody,
        tone: "info",
        action: {
          label: copy.setupTitle,
          disabled: controls.setupPending,
          onPress: () => {
            void controls.turnOn();
          },
        },
      });
    }

    if (view?.paused) {
      items.push({
        key: "notice:paused",
        atMs: seenAt("paused"),
        label: copy.headsUp,
        title: copy.pausedTitle,
        body: copy.pausedBody,
        tone: "warning",
        action: {
          label: copy.resume,
          disabled: controls.pausing,
          onPress: () => {
            void controls.togglePause();
          },
        },
      });
    }

    if (view && view.unsupervisedHosts.length > 0) {
      const hostsLabel = view.unsupervisedHosts.map((h) => h.label || copy.yourComputer).join(", ");
      items.push({
        key: "notice:unsupervised",
        atMs: seenAt("unsupervised"),
        label: copy.headsUp,
        title: copy.unsupervisedTitle,
        body: copy.unsupervisedBody(hostsLabel),
        tone: "warning",
      });
    }

    if (state.kind === "offline") {
      items.push({
        key: "notice:offline",
        atMs: seenAt("offline"),
        label: copy.offlineTitle,
        title: state.message ?? copy.offlineBanner,
        tone: "warning",
        role: "alert",
      });
    }

    if (state.kind === "error") {
      items.push({
        key: "notice:panel-error",
        atMs: seenAt("panel-error"),
        label: copy.errorTitle,
        title: state.message,
        tone: "warning",
        role: "alert",
      });
    }

    if (feedback?.error) {
      const key = `feedback-error:${feedback.error.id}`;
      items.push({
        key: `notice:${key}`,
        atMs: seenAt(key),
        label: copy.headsUp,
        title: feedback.error.message,
        tone: "warning",
        role: "alert",
      });
    }

    if (feedback?.notice) {
      const key = `feedback:${feedback.notice.id}`;
      items.push({
        key: `notice:${key}`,
        atMs: seenAt(key),
        label: copy.headsUp,
        title: feedback.notice.message,
        tone: "info",
        role: "status",
      });
    }

    return items;
  }, [
    leaseNotices,
    missingText,
    view,
    suppressSetupCard,
    controls,
    state,
    feedback?.error,
    feedback?.notice,
    noticeSeenAt,
    currentNow,
    copy,
  ]);

  // Double-tap guarded undo handler (fixes Defect #13).
  const handleUndo = (entryId: string, summary: string) => {
    if (pendingUndoIds.has(entryId)) return;
    setPendingUndoIds((prev) => {
      const next = new Set(prev);
      next.add(entryId);
      return next;
    });
    const run = feedback
      ? feedback.report(actions.undo(entryId), copy.undoneNotice(summary))
      : actions.undo(entryId);
    void run.finally(() => {
      setPendingUndoIds((prev) => {
        const next = new Set(prev);
        next.delete(entryId);
        return next;
      });
    });
  };

  // Build chat-first feed: [...waitingRows, ...view.handling, ...view.log.all, ...notices].
  const chatFeed = useMemo<readonly SupervisorFeedEvent[]>(() => {
    if (!view) return noticeEvents;
    const waitingEvents: SupervisorFeedEvent[] = view.waitingRows.map((row) => ({
      key: `waiting:${row.sessionRef}`,
      atMs: row.stateSinceMs ?? currentNow,
      label: row.glyph === "failed" ? copy.stopped : copy.waiting,
      title: copy.waitingTitle(row.title),
      body: row.detail,
      tone: "warning",
      action: {
        label: copy.openTerminal,
        onPress: () => actions.openSession(row.sessionRef),
      },
      menu: triage ? buildTriageMenuActions(row, triage, copy) : undefined,
    }));

    const handlingEvents: SupervisorFeedEvent[] = view.handling.map((entry) => ({
      key: `handling:${entry.id}`,
      atMs: entry.createdAtMs,
      label: copy.workingOnIt,
      title: entry.title,
      body: entry.detail,
      tone: "info",
    }));

    const logEvents: SupervisorFeedEvent[] = view.log.all.map((entry) => {
      const timeText = helpers?.clockTime ? helpers.clockTime(entry.createdAtMs) : "";
      const meta = timeText ? `${timeText} · ${entry.basis}` : entry.basis;
      const body = entry.unverified ? `${copy.unverified} · ${meta}` : meta;
      return {
        key: `log:${entry.id}`,
        atMs: entry.createdAtMs,
        label: copy.doneToday,
        title: entry.summary,
        body,
        tone: "info",
        action: entry.undoable
          ? {
              label: copy.undo,
              disabled: pendingUndoIds.has(entry.id),
              onPress: () => handleUndo(entry.id, entry.summary),
            }
          : undefined,
      };
    });

    return [...waitingEvents, ...handlingEvents, ...logEvents, ...noticeEvents];
  }, [view, currentNow, copy, actions, triage, helpers, pendingUndoIds, noticeEvents]);

  // Decision shelf items for chat-first mode.
  const decisionShelfItems = useMemo<readonly DecisionShelfItem[]>(() => {
    return decisions.map((decision) => ({
      id: `decision:${decision.promptId}`,
      promptId: decision.promptId,
      sessionRef: decision.sessionRef,
      label: buildDecisionShelfLabel(decision, copy),
      tone: decision.blocking ? "danger" : "warning",
      kind: decision.origin === "inboxAsk" || decision.origin === "inboxSecret" ? "question" : "approval",
      content: (
        <SupervisorDecisionItem
          decision={decision}
          copy={copy}
          actions={actions}
          triage={triage}
          machineId={machineId}
          components={components}
        />
      ),
    }));
  }, [decisions, copy, actions, triage, machineId, components]);

  // Overflow menus for header.
  const supervisorMenu = useMemo<readonly SupervisorMenuAction[]>(() => {
    const items: SupervisorMenuAction[] = [];
    if (ready && view) {
      items.push({
        label: view.paused ? copy.resume : copy.pause,
        disabled: controls.pausing,
        onSelect: () => {
          void controls.togglePause();
        },
      });
    }
    if (onStartSession) {
      items.push({
        label: copy.newSession,
        onSelect: onStartSession,
      });
    }
    if (chatFirst && view) {
      items.push(
        {
          label: copy.allSessions,
          onSelect: () => {
            setSessionsInitialTab("all");
            setSubview("sessions");
          },
        },
        {
          label: copy.doneToday,
          onSelect: () => setSubview("activity"),
        },
        {
          label: copy.rules,
          onSelect: () => setSubview("rules"),
        },
      );
      if (hasOrchestration) {
        items.push({
          label: copy.agents,
          onSelect: () => setSubview("agents"),
        });
      }
      if (conversationMessageCount > 0) {
        items.push({
          label: copy.conversation,
          onSelect: () => setSubview("conversation"),
        });
      }
    }
    return items;
  }, [
    ready,
    view,
    copy,
    controls,
    onStartSession,
    chatFirst,
    hasOrchestration,
    conversationMessageCount,
  ]);

  const profileMenu = useMemo<readonly SupervisorMenuAction[]>(() => {
    const items: SupervisorMenuAction[] = [];
    if (onOpenAppearance) {
      items.push({ label: copy.appearance, onSelect: onOpenAppearance });
    }
    if (onOpenAccount) {
      items.push({ label: copy.account, onSelect: onOpenAccount });
    }
    return items;
  }, [onOpenAppearance, onOpenAccount, copy]);

  const subviewTitle = useMemo(() => {
    switch (subview) {
      case "sessions":
        return copy.allSessions;
      case "activity":
        return copy.doneToday;
      case "conversation":
        return copy.conversation;
      case "rules":
        return copy.rules;
      case "agents":
        return copy.agents;
      default:
        return copy.title;
    }
  }, [subview, copy]);

  const hideHeader = chatFirst && subview === "home" && activeChatThreadId !== null;

  const headerBlock = hideHeader ? null : (
    <View
      testID="supervisor-header"
      style={[styles.header, largeText && styles.headerStacked]}
    >
      <View style={styles.headerLeading}>
        {subview !== "home" ? (
          <IconButton
            testID="supervisor-back"
            icon="chevron"
            label={copy.back}
            onPress={() => setSubview("home")}
          />
        ) : null}
        <Text accessibilityRole="header" style={styles.headerTitle}>
          {subviewTitle}
        </Text>
        {subview === "home" && switcher ? <View style={styles.switcher}>{switcher}</View> : null}
      </View>

      <View style={[styles.headerActions, largeText && styles.headerActionsWrapped]}>
        {ready && !noCall && components?.renderCallButton
          ? components.renderCallButton({ voicePort })
          : null}
        {supervisorMenu.length > 0 ? (
          <MenuButton
            testID="phone-supervisor-more"
            label={copy.moreOptions}
            actions={supervisorMenu}
          />
        ) : null}
        {profileMenu.length === 1 && onOpenAccount && !onOpenAppearance ? (
          <Button
            testID="supervisor-account-button"
            kind="plain"
            label={copy.account}
            onPress={onOpenAccount}
          />
        ) : profileMenu.length > 0 ? (
          <MenuButton
            testID="supervisor-profile-menu"
            label={copy.profile}
            actions={profileMenu}
          />
        ) : null}
      </View>
    </View>
  );

  const visibleResume = keyboardOpen ? null : resume;

  // Activity content inside chat-first mode (consistent TRANSCRIPT_LIMIT = 200; fixes Defect #17).
  const chatActivityContent = snapshot ? (
    <View style={styles.sectionStack}>
      {hasPrView && components?.renderPrSection ? components.renderPrSection({ actions }) : null}
      {components?.renderRulesList
        ? components.renderRulesList({
            onChangeRule: async (instruction) => {
              await actions.converse(instruction, []);
            },
          })
        : null}
      {settings ?? null}
      {conversationMessageCount > 0 && components?.renderTranscriptSection
        ? components.renderTranscriptSection({
            limit: TRANSCRIPT_LIMIT,
            onExport: onExportTranscript,
          })
        : null}
    </View>
  ) : null;

  const renderNoticeLog = () => {
    const sorted = [...noticeEvents].sort((a, b) => a.atMs - b.atMs);
    if (sorted.length === 0) return null;
    return (
      <View testID="supervisor-notice-log" style={styles.noticeList}>
        {sorted.map((notice) => (
          <View
            key={notice.key}
            testID={notice.key}
            accessible
            accessibilityRole={notice.role === "alert" ? "alert" : "text"}
            accessibilityLiveRegion={notice.role === "alert" ? "assertive" : "polite"}
            style={styles.noticeCard}
          >
            <Text style={styles.noticeLabel}>{notice.label}</Text>
            <Text style={styles.noticeTitle}>{notice.title}</Text>
            {notice.body ? <Text style={styles.noticeBody}>{notice.body}</Text> : null}
            {notice.action ? (
              <View style={styles.noticeAction}>
                <Button
                  kind="secondary"
                  label={notice.action.label}
                  disabled={notice.action.disabled}
                  onPress={notice.action.onPress}
                />
              </View>
            ) : null}
          </View>
        ))}
      </View>
    );
  };

  // Subview rendering (non-home).
  if (subview !== "home") {
    let subviewBody: JSX.Element;
    if (subview === "sessions") {
      subviewBody = (
        <SupervisorSessionsScreen
          state={state}
          sessions={rawSessions}
          initialTab={sessionsInitialTab}
          copy={copy}
          triage={triage}
          onOpenSession={actions.openSession}
          onRefresh={onRefresh}
          refreshing={refreshing}
          onOpenMachines={onOpenMachines}
          renderHeldDraftIndicator={components?.renderHeldDraftIndicator}
        />
      );
    } else if (subview === "activity") {
      subviewBody = (
        <ScrollView
          ref={scrollRef}
          testID="supervisor-activity-subview"
          contentContainerStyle={styles.scrollContent}
          refreshControl={
            onRefresh ? <RefreshControl refreshing={refreshing} onRefresh={onRefresh} /> : undefined
          }
        >
          {view && view.handling.length > 0 ? (
            <RowGroup title={copy.workingOnIt}>
              {view.handling.map((entry) => (
                <View key={entry.id}>
                  <Row title={entry.title} detail={entry.detail} />
                  {entry.sessionRef && components?.renderStopControl ? (
                    <View style={styles.inlineAction}>
                      {components.renderStopControl({
                        title: entry.title,
                        onStop: () => actions.stop(entry.sessionRef as string),
                      })}
                    </View>
                  ) : null}
                </View>
              ))}
            </RowGroup>
          ) : null}

          {view && view.log.all.length > 0 ? (
            <RowGroup title={copy.doneToday}>
              {view.log.all.map((entry) => {
                const timeText = helpers?.clockTime ? helpers.clockTime(entry.createdAtMs) : "";
                const basisText = timeText ? `${timeText} · ${entry.basis}` : entry.basis;
                return (
                  <View key={entry.id}>
                    <Row
                      title={entry.summary}
                      overline={entry.unverified ? copy.unverified : undefined}
                      detail={basisText}
                    />
                    {entry.undoable ? (
                      <View style={styles.inlineAction}>
                        <Button
                          testID={`activity-undo-${entry.id}`}
                          kind="plain"
                          label={copy.undo}
                          busy={pendingUndoIds.has(entry.id)}
                          disabled={pendingUndoIds.has(entry.id)}
                          onPress={() => handleUndo(entry.id, entry.summary)}
                        />
                      </View>
                    ) : null}
                  </View>
                );
              })}
            </RowGroup>
          ) : (
            <EmptyState title={copy.doneToday} />
          )}
        </ScrollView>
      );
    } else if (subview === "rules") {
      subviewBody = (
        <ScrollView ref={scrollRef} testID="supervisor-rules-subview" contentContainerStyle={styles.scrollContent}>
          {components?.renderRulesList ? (
            components.renderRulesList({
              onChangeRule: async (instruction) => {
                await actions.converse(instruction, []);
              },
            })
          ) : (
            <EmptyState title={copy.rules} />
          )}
        </ScrollView>
      );
    } else if (subview === "agents") {
      subviewBody = (
        <ScrollView ref={scrollRef} testID="supervisor-agents-subview" contentContainerStyle={styles.scrollContent}>
          {hasOrchestration && components?.renderOrchestrationPanel ? (
            components.renderOrchestrationPanel()
          ) : (
            <EmptyState
              title={copy.reconnectingTitle}
              message={copy.reconnectingMessage}
              action={onOpenMachines ? { label: copy.openMachines, onPress: onOpenMachines } : undefined}
            />
          )}
        </ScrollView>
      );
    } else {
      // conversation subview
      subviewBody = (
        <View testID="supervisor-conversation-subview" style={styles.root}>
          <ScrollView ref={scrollRef} contentContainerStyle={styles.scrollContent}>
            {components?.renderTranscriptSection ? (
              components.renderTranscriptSection({
                limit: TRANSCRIPT_LIMIT,
                hideHeading: true,
                onExport: onExportTranscript,
              })
            ) : (
              <EmptyState title={copy.conversation} />
            )}
          </ScrollView>
          {ready && !chatFirst && components?.renderComposer
            ? components.renderComposer({
                sessions: rawSessions,
                voicePort: noCall ? null : voicePort,
                onSend: actions.converse,
              })
            : null}
        </View>
      );
    }

    return (
      <View testID={`supervisor-subview-${subview}`} style={styles.root}>
        {headerBlock}
        {subviewBody}
        {visibleResume}
      </View>
    );
  }

  // Home — Chat-first layout branch (Section 1 & 2).
  if (chat) {
    if (chatFirst && components?.renderChatPanel) {
      return (
        <View testID="supervisor-home-chat" style={styles.root}>
          {headerBlock}
          {/* CHECK: Defect #14 — pass onRefresh/refreshing into PhoneChatPanel so pull-to-refresh works in chat-first mode. */}
          {components.renderChatPanel({
            feed: chatFeed,
            decisionItems: decisionShelfItems,
            focusedDecisionId,
            activityContent: chatActivityContent,
            threadId: activeChatThreadId,
            onThreadChange: setActiveChatThreadId,
            voicePort: noCall ? null : voicePort,
            onRefresh,
            refreshing,
          })}
          {visibleResume}
        </View>
      );
    }

    // Not-ready chat screen (`phone-supervisor-notices`).
    return (
      <View testID="phone-supervisor-notices" style={styles.root}>
        {headerBlock}
        <ScrollView
          ref={scrollRef}
          contentContainerStyle={styles.scrollContent}
          refreshControl={
            onRefresh ? <RefreshControl refreshing={refreshing} onRefresh={onRefresh} /> : undefined
          }
        >
          {state.kind === "loading" ? <Loading label={copy.loading} /> : null}
          {renderNoticeLog()}
          {state.kind === "reconnecting" ? (
            <ErrorNote
              message={state.error ?? copy.reconnectingMessage}
              action={onOpenMachines ? { label: copy.openMachines, onPress: onOpenMachines } : undefined}
            />
          ) : null}
          {state.kind === "offline" && !snapshot ? (
            <EmptyState
              title={copy.offlineTitle}
              message={state.message ?? copy.offlineMessage}
              action={onRefresh ? { label: copy.tryAgain, onPress: onRefresh } : undefined}
            />
          ) : null}
          {state.kind === "error" && !snapshot ? (
            <EmptyState
              title={copy.errorTitle}
              message={state.message}
              action={onRefresh ? { label: copy.tryAgain, onPress: onRefresh } : undefined}
            />
          ) : null}
        </ScrollView>
        {visibleResume}
      </View>
    );
  }

  // Home — Legacy scroll layout branch (Section 1, 3, 4, 9).
  const { running: runningSessions } = partitionSessions(rawSessions);
  const runningPreview = runningSessions.slice(0, RUNNING_PREVIEW_LIMIT);

  const renderLegacyBody = () => {
    if (state.kind === "loading") {
      return <Loading label={copy.loading} />;
    }

    if (missingText) {
      return <EmptyState title={missingText} />;
    }

    if (state.kind === "reconnecting" && !view) {
      return (
        <EmptyState
          title={copy.reconnectingTitle}
          message={state.error ?? copy.reconnectingMessage}
          action={onOpenMachines ? { label: copy.openMachines, onPress: onOpenMachines } : undefined}
        />
      );
    }

    if (state.kind === "offline" && !view) {
      return (
        <EmptyState
          title={copy.offlineTitle}
          message={state.message ?? copy.offlineMessage}
          action={onRefresh ? { label: copy.tryAgain, onPress: onRefresh } : undefined}
        />
      );
    }

    if (state.kind === "error" && !view) {
      return (
        <EmptyState
          title={copy.errorTitle}
          message={state.message}
          action={onRefresh ? { label: copy.tryAgain, onPress: onRefresh } : undefined}
        />
      );
    }

    if (!view || !snapshot) {
      return <EmptyState title={copy.nothingNeedsYou} message={copy.questionsShowHere} />;
    }

    return (
      <View style={styles.sectionStack}>
        {/* Inline status notes when displaying cached snapshot during offline/reconnecting/error (fixes Defects #1-#2). */}
        {state.kind === "offline" ? (
          <ErrorNote
            message={state.message ?? copy.offlineBanner}
            action={onRefresh ? { label: copy.tryAgain, onPress: onRefresh } : undefined}
          />
        ) : null}
        {state.kind === "reconnecting" ? (
          <ErrorNote
            message={state.error ?? copy.reconnectingMessage}
            action={onOpenMachines ? { label: copy.openMachines, onPress: onOpenMachines } : undefined}
          />
        ) : null}
        {state.kind === "error" ? (
          <ErrorNote
            message={state.message}
            action={onRefresh ? { label: copy.tryAgain, onPress: onRefresh } : undefined}
          />
        ) : null}

        {/* Setup card when required */}
        {view.setupRequired && !suppressSetupCard ? (
          components?.renderSetupCard ? (
            components.renderSetupCard({
              pending: controls.setupPending,
              error: controls.setupError,
              onTurnOn: () => {
                void controls.turnOn();
              },
            })
          ) : (
            <View testID="supervisor-setup-card" style={styles.card}>
              <Text accessibilityRole="header" style={styles.cardTitle}>
                {copy.setupTitle}
              </Text>
              <Text style={styles.cardBody}>{copy.setupBody}</Text>
              {controls.setupError ? <ErrorNote message={controls.setupError} /> : null}
              <Button
                testID="supervisor-turn-on"
                kind="primary"
                wide={largeText}
                label={copy.setupTitle}
                busy={controls.setupPending}
                disabled={controls.setupPending}
                onPress={() => {
                  void controls.turnOn();
                }}
              />
            </View>
          )
        ) : null}

        {/* Feedback error / notice */}
        {feedback?.error ? <ErrorNote message={feedback.error.message} /> : null}

        {/* 1. Paused banner */}
        {view.paused ? (
          <View testID="supervisor-paused-banner" style={styles.card}>
            <Text accessibilityRole="header" style={styles.cardTitle}>
              {copy.pausedTitle}
            </Text>
            <Text style={styles.cardBody}>{copy.pausedBody}</Text>
            <Button
              testID="supervisor-resume-button"
              kind="primary"
              wide={largeText}
              label={copy.resume}
              busy={controls.pausing}
              disabled={controls.pausing}
              onPress={() => {
                void controls.togglePause();
              }}
            />
          </View>
        ) : null}

        {/* 2. Needs You (decision pager + waiting rows) or Empty card */}
        {needsYouCount(view) === 0 ? (
          <EmptyState title={copy.nothingNeedsYou} message={copy.questionsShowHere} />
        ) : (
          <View testID="supervisor-needs-you" style={styles.sectionStack}>
            <SupervisorDecisionPager
              decisions={view.decisions}
              selectedIndex={selectedDecisionIdx}
              onSelectIndex={selectDecisionByIndex}
              copy={copy}
              actions={actions}
              triage={triage}
              machineId={machineId}
              components={components}
            />
            <SupervisorWaitingList
              rows={view.waitingRows}
              copy={copy}
              onOpenSession={actions.openSession}
              triage={triage}
              renderHeldDraftIndicator={components?.renderHeldDraftIndicator}
            />
          </View>
        )}

        {/* 3. Unsupervised hosts */}
        {view.unsupervisedHosts.length > 0 ? (
          <RowGroup title={copy.unsupervisedTitle}>
            {view.unsupervisedHosts.map((host) => (
              <Row
                key={host.machineId}
                title={host.label || copy.yourComputer}
                detail={host.reason}
                status={{ kind: "offline", label: copy.unsupervisedTitle }}
                opens={Boolean(onOpenMachines)}
                onPress={onOpenMachines}
              />
            ))}
          </RowGroup>
        ) : null}

        {/* 4. Running preview (capped at 3 + "See all N") */}
        {runningSessions.length > 0 ? (
          <View testID="supervisor-running-preview">
            <RowGroup title={copy.running}>
              {runningPreview.map((session) => (
                <Row
                  key={session.sessionRef}
                  testID={`running-preview-${session.sessionRef}`}
                  title={session.title}
                  overline={session.projectName ?? session.hostLabel}
                  detail={session.detail}
                  status={{ kind: session.statusKind, label: session.statusLabel }}
                  opens
                  menu={triage ? buildTriageMenuActions(session, triage, copy) : undefined}
                  onPress={() => actions.openSession(session.sessionRef)}
                />
              ))}
            </RowGroup>
            {runningSessions.length > RUNNING_PREVIEW_LIMIT ? (
              <View style={styles.seeAllWrap}>
                <Button
                  testID="supervisor-see-all-running"
                  kind="plain"
                  label={copy.seeAll(runningSessions.length)}
                  onPress={() => {
                    setSessionsInitialTab("running");
                    setSubview("sessions");
                  }}
                />
              </View>
            ) : null}
          </View>
        ) : null}

        {/* 5. Supervisor sections navigation */}
        <RowGroup title={copy.sectionsHeading}>
          <Row
            testID="nav-all-sessions"
            title={copy.allSessions}
            value={String(rawSessions.length)}
            opens
            onPress={() => {
              setSessionsInitialTab("all");
              setSubview("sessions");
            }}
          />
          <Row
            testID="nav-activity"
            title={copy.doneToday}
            value={view.handling.length > 0 ? copy.handlingInProgress(view.handling.length) : undefined}
            opens
            onPress={() => setSubview("activity")}
          />
          <Row
            testID="nav-rules"
            title={copy.rules}
            value={copy.rulesOnCount(view.rulesOnCount)}
            opens
            onPress={() => setSubview("rules")}
          />
          {hasOrchestration ? (
            <Row
              testID="nav-agents"
              title={copy.agents}
              opens
              onPress={() => setSubview("agents")}
            />
          ) : null}
          {conversationMessageCount > 0 ? (
            <Row
              testID="nav-conversation"
              title={copy.conversation}
              opens
              onPress={() => setSubview("conversation")}
            />
          ) : null}
        </RowGroup>

        {/* 6. PR section */}
        {hasPrView && components?.renderPrSection ? components.renderPrSection({ actions }) : null}
      </View>
    );
  };

  return (
    <View testID="supervisor-home-legacy" style={styles.root}>
      {headerBlock}
      <ScrollView
        ref={scrollRef}
        testID="supervisor-home-scroll"
        contentInsetAdjustmentBehavior="automatic"
        keyboardShouldPersistTaps="handled"
        contentContainerStyle={styles.scrollContent}
        refreshControl={
          onRefresh ? <RefreshControl refreshing={refreshing} onRefresh={onRefresh} /> : undefined
        }
      >
        {renderLegacyBody()}
      </ScrollView>
      {ready && !chatFirst && components?.renderComposer
        ? components.renderComposer({
            sessions: rawSessions,
            voicePort: noCall ? null : voicePort,
            onSend: actions.converse,
          })
        : null}
      {visibleResume}
    </View>
  );
}

const styles = StyleSheet.create({
  root: { flex: 1 },
  header: {
    flexDirection: "row",
    alignItems: "center",
    justifyContent: "space-between",
    paddingHorizontal: 16,
    paddingVertical: 10,
    gap: 8,
  },
  headerStacked: {
    flexDirection: "column",
    alignItems: "stretch",
  },
  headerLeading: {
    flexDirection: "row",
    alignItems: "center",
    gap: 8,
    flexShrink: 1,
  },
  headerTitle: {
    fontSize: 22,
    fontWeight: "700",
    flexShrink: 1,
  },
  switcher: { flexShrink: 1 },
  headerActions: {
    flexDirection: "row",
    alignItems: "center",
    gap: 4,
  },
  headerActionsWrapped: {
    flexWrap: "wrap",
  },
  scrollContent: {
    paddingVertical: 12,
    gap: 16,
    flexGrow: 1,
  },
  sectionStack: { gap: 16 },
  card: {
    marginHorizontal: 16,
    padding: 16,
    borderRadius: 12,
    borderWidth: StyleSheet.hairlineWidth,
    borderColor: "#888888",
    gap: 8,
  },
  cardTitle: { fontSize: 17, fontWeight: "600" },
  cardBody: { fontSize: 15 },
  seeAllWrap: { paddingHorizontal: 16 },
  inlineAction: { paddingHorizontal: 16, paddingBottom: 8 },
  noticeList: { paddingHorizontal: 16, gap: 12 },
  noticeCard: {
    padding: 14,
    borderRadius: 12,
    borderWidth: StyleSheet.hairlineWidth,
    borderColor: "#888888",
    gap: 6,
  },
  noticeLabel: { fontSize: 12, fontWeight: "600" },
  noticeTitle: { fontSize: 16, fontWeight: "600" },
  noticeBody: { fontSize: 14 },
  noticeAction: { paddingTop: 4 },
});
