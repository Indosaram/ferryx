import { useEffect, useState } from "react";
import { RefreshControl, ScrollView, StyleSheet, Text, useWindowDimensions, View } from "react-native";

import { EmptyState } from "../../ui/EmptyState";
import { ErrorNote } from "../../ui/ErrorNote";
import { Loading } from "../../ui/Loading";
import { MenuButton } from "../../ui/MenuButton";
import { Row, RowGroup } from "../../ui/Row";
import { Touch } from "../../ui/Touch";
import {
  buildTriageMenuActions,
  LARGE_TEXT_SCALE,
  partitionSessions,
  type SessionsFilterTab,
  type SupervisorSession,
  type SupervisorSessionsScreenProps,
} from "./types";

/**
 * Sessions subview with All / Waiting / Running tabs, grouped buckets (Waiting -> Running -> Finished),
 * per-tab empty states (fixes Defect #15), triage menus, held draft clearing, and pull-to-refresh.
 */
export function SupervisorSessionsScreen({
  state,
  sessions,
  initialTab = "all",
  copy,
  triage,
  onOpenSession,
  onRefresh,
  refreshing = false,
  onOpenMachines,
  renderHeldDraftIndicator,
}: SupervisorSessionsScreenProps) {
  const [tab, setTab] = useState<SessionsFilterTab>(initialTab);
  const { fontScale } = useWindowDimensions();
  const largeText = fontScale >= LARGE_TEXT_SCALE;

  useEffect(() => {
    setTab(initialTab);
  }, [initialTab]);

  if (state.kind === "loading") {
    return <Loading label={copy.loading} />;
  }

  if (state.kind === "offline" && sessions.length === 0) {
    return (
      <EmptyState
        title={copy.offlineTitle}
        message={state.message ?? copy.offlineMessage}
        action={onRefresh ? { label: copy.tryAgain, onPress: onRefresh } : undefined}
      />
    );
  }

  if (state.kind === "error" && sessions.length === 0) {
    return (
      <EmptyState
        title={copy.errorTitle}
        message={state.message}
        action={onRefresh ? { label: copy.tryAgain, onPress: onRefresh } : undefined}
      />
    );
  }

  const { waiting, running, finished } = partitionSessions(sessions);

  const tabs: readonly { readonly id: SessionsFilterTab; readonly label: string }[] = [
    { id: "all", label: copy.tabAll(sessions.length) },
    { id: "waiting", label: copy.tabWaiting(waiting.length) },
    { id: "running", label: copy.tabRunning(running.length) },
  ];

  const showWaiting = (tab === "all" || tab === "waiting") && waiting.length > 0;
  const showRunning = (tab === "all" || tab === "running") && running.length > 0;
  const showFinished = tab === "all" && finished.length > 0;

  const isEmptyForTab =
    (tab === "all" && sessions.length === 0) ||
    (tab === "waiting" && waiting.length === 0) ||
    (tab === "running" && running.length === 0);

  const emptyMessage =
    tab === "waiting"
      ? copy.noWaitingSessions
      : tab === "running"
        ? copy.noRunningSessions
        : copy.noSessions;

  const renderSessionRow = (session: SupervisorSession) => {
    const menu = triage ? buildTriageMenuActions(session, triage, copy) : undefined;
    const draftId = session.heldDraftRequestId ?? null;
    return (
      <View key={session.sessionRef} style={styles.sessionRowContainer}>
        <View style={styles.sessionRowMain}>
          <Row
            testID={`session-row-${session.sessionRef}`}
            title={session.title}
            overline={session.projectName ?? session.hostLabel}
            detail={session.detail}
            status={{ kind: session.statusKind, label: session.statusLabel }}
            opens
            menu={menu}
            onPress={() => onOpenSession(session.sessionRef)}
          />
        </View>
        {/* Visible menu button paired with long-press Row menu for discoverability & accessibility. */}
        {menu ? (
          <View style={styles.triageButton}>
            <MenuButton
              testID={`session-triage-${session.sessionRef}`}
              label={copy.triageMenuLabel(session.title)}
              actions={menu}
            />
          </View>
        ) : null}
        {draftId && renderHeldDraftIndicator ? (
          <View style={styles.heldDraftWrap}>
            {renderHeldDraftIndicator({
              sessionRef: session.sessionRef,
              summary: session.heldDraftSummary,
              onClear: triage
                ? () => {
                    void triage.clearUnknownDraft(session.sessionRef, draftId);
                  }
                : undefined,
            })}
          </View>
        ) : null}
      </View>
    );
  };

  return (
    <ScrollView
      testID="supervisor-sessions-screen"
      contentInsetAdjustmentBehavior="automatic"
      keyboardShouldPersistTaps="handled"
      contentContainerStyle={styles.content}
      refreshControl={
        onRefresh ? <RefreshControl refreshing={refreshing} onRefresh={onRefresh} /> : undefined
      }
    >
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

      <View
        testID="sessions-tablist"
        accessibilityRole="tablist"
        style={[styles.tabBar, largeText && styles.tabBarStacked]}
      >
        {tabs.map((item) => {
          const selected = tab === item.id;
          return (
            <Touch
              key={item.id}
              testID={`sessions-tab-${item.id}`}
              accessibilityRole="tab"
              accessibilityLabel={item.label}
              accessibilityState={{ selected }}
              onPress={() => setTab(item.id)}
              style={[
                styles.tab,
                largeText && styles.tabStacked,
                selected && styles.tabSelected,
              ]}
            >
              <Text style={[styles.tabLabel, selected && styles.tabLabelSelected]}>
                {item.label}
              </Text>
            </Touch>
          );
        })}
      </View>

      {/* Fixes Defect #15: show empty state for filtered tabs when empty, not only when allSessions.length === 0. */}
      {isEmptyForTab ? (
        <EmptyState title={emptyMessage} />
      ) : (
        <>
          {showWaiting ? <RowGroup title={copy.waiting}>{waiting.map(renderSessionRow)}</RowGroup> : null}
          {showRunning ? <RowGroup title={copy.running}>{running.map(renderSessionRow)}</RowGroup> : null}
          {showFinished ? <RowGroup title={copy.finished}>{finished.map(renderSessionRow)}</RowGroup> : null}
        </>
      )}
    </ScrollView>
  );
}

const styles = StyleSheet.create({
  content: { paddingVertical: 16, gap: 16, flexGrow: 1 },
  tabBar: {
    flexDirection: "row",
    paddingHorizontal: 16,
    gap: 8,
  },
  tabBarStacked: {
    flexDirection: "column",
  },
  tab: {
    flex: 1,
    minHeight: 48,
    paddingHorizontal: 12,
    paddingVertical: 10,
    borderRadius: 12,
    borderWidth: StyleSheet.hairlineWidth,
    borderColor: "#888888",
    alignItems: "center",
    justifyContent: "center",
  },
  tabStacked: {
    flex: 0,
    alignSelf: "stretch",
  },
  tabSelected: {
    borderWidth: 2,
    borderColor: "#1a73e8",
  },
  tabLabel: {
    fontSize: 15,
    textAlign: "center",
  },
  tabLabelSelected: {
    fontWeight: "600",
  },
  sessionRowContainer: {
    flexDirection: "row",
    flexWrap: "wrap",
    alignItems: "center",
  },
  sessionRowMain: { flex: 1, minWidth: 200 },
  triageButton: { paddingRight: 8 },
  heldDraftWrap: { width: "100%", paddingHorizontal: 16, paddingBottom: 8 },
});
