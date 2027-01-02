import { useMemo } from "react";
import { StyleSheet, View } from "react-native";

import { EmptyState } from "../../ui/EmptyState";
import { ErrorNote } from "../../ui/ErrorNote";
import { Loading } from "../../ui/Loading";
import { Row, RowGroup } from "../../ui/Row";
import { Screen } from "../../ui/Screen";
import {
  buildSidebarLiveSignals,
  formatDurationCompact,
  sidebarAttentionByMachine,
  useLiveStopwatch,
  usePaneActivityClaim,
} from "./liveStatusLogic";
import type {
  ActivitySummary,
  ChatPaneStatusItem,
  LiveStatusScreenProps,
  WorktreeNode,
} from "./types";

export function LiveStatusScreen({
  status,
  errorMessage,
  slowLoadingMessage,
  online,
  model,
  selection,
  inventory,
  pinnedHostId,
  pinnedSessions,
  machineIds,
  supervisor,
  panes,
  deps,
  onRetry,
  onSelectWorktree,
  onSelectPane,
}: LiveStatusScreenProps) {
  const attentionByMachine = useMemo(
    () =>
      sidebarAttentionByMachine(
        pinnedHostId,
        pinnedSessions,
        machineIds,
        deps.attentionBySessionIdOf,
      ),
    [pinnedHostId, pinnedSessions, machineIds, deps.attentionBySessionIdOf],
  );

  const pinnedAttention =
    pinnedHostId !== null ? attentionByMachine?.[pinnedHostId] : undefined;

  const signals = useMemo(
    () =>
      buildSidebarLiveSignals(
        model,
        selection,
        inventory,
        pinnedAttention,
        supervisor,
        deps,
      ),
    [model, selection, inventory, pinnedAttention, supervisor, deps],
  );

  const hasWorktrees = model.projects.some((project) => project.worktrees.length > 0);
  const hasContent = hasWorktrees || panes.length > 0;

  if (status === "loading" && !hasContent) {
    return (
      <Screen testID="live-status-loading">
        <Loading
          label="Loading live status"
          slow={
            slowLoadingMessage
              ? { message: slowLoadingMessage, onRetry }
              : undefined
          }
        />
      </Screen>
    );
  }

  if (status === "error" && !hasContent) {
    return (
      <Screen testID="live-status-error">
        <View style={styles.banner}>
          <ErrorNote
            message={errorMessage ?? "Unable to load live status."}
            action={{ label: "Try again", onPress: onRetry }}
          />
        </View>
      </Screen>
    );
  }

  if (!hasContent) {
    return (
      <Screen testID="live-status-empty">
        {!online ? (
          <View style={styles.banner}>
            <ErrorNote
              message="You are offline. Live signals will resume when reconnected."
              action={{ label: "Retry", onPress: onRetry }}
            />
          </View>
        ) : null}
        <EmptyState
          title="No active worktrees"
          message={
            online
              ? "Live activity and pane timers will appear here once sessions start."
              : "Reconnect to sync live status."
          }
          action={{ label: "Refresh", onPress: onRetry }}
        />
      </Screen>
    );
  }

  return (
    <Screen testID="live-status-screen">
      {!online ? (
        <View style={styles.banner}>
          <ErrorNote
            message="You are offline. Showing last known live status."
            action={{ label: "Retry", onPress: onRetry }}
          />
        </View>
      ) : null}
      {status === "error" ? (
        <View style={styles.banner}>
          <ErrorNote
            message={errorMessage || "Unable to load live status."}
            action={{ label: "Try again", onPress: onRetry }}
          />
        </View>
      ) : null}

      {model.projects.map((project) =>
        project.worktrees.length === 0 ? null : (
          <RowGroup key={project.id} title={project.name}>
            {project.worktrees.map((node) => {
              const key = deps.worktreeActivityKey(node.workspaceId, node.path);
              const summary =
                signals.activityByWorktreeKey[key] ??
                signals.activityByWorktreePath[node.path];
              const isSelected =
                signals.activeWorkspaceId === node.workspaceId &&
                signals.activePath === node.path;
              const typing = signals.isSupervisorTyping?.(node.path) ?? false;

              return (
                <WorktreeStatusRow
                  key={key}
                  node={node}
                  summary={summary}
                  selected={isSelected}
                  supervisorTyping={typing}
                  online={online}
                  now={deps.now}
                  onPress={() => onSelectWorktree(node.workspaceId, node.path)}
                />
              );
            })}
          </RowGroup>
        ),
      )}

      {panes.length > 0 ? (
        <RowGroup title="Chat Panes">
          {panes.map((pane) => (
            <PaneStatusRow
              key={pane.id}
              pane={pane}
              online={online}
              now={deps.now}
              onSelect={onSelectPane}
            />
          ))}
        </RowGroup>
      ) : null}
    </Screen>
  );
}

function WorktreeStatusRow({
  node,
  summary,
  selected,
  supervisorTyping,
  online,
  now,
  onPress,
}: {
  readonly node: WorktreeNode;
  readonly summary: ActivitySummary | undefined;
  readonly selected: boolean;
  readonly supervisorTyping: boolean;
  readonly online: boolean;
  readonly now?: () => number;
  readonly onPress: () => void;
}) {
  const elapsed = useLiveStopwatch(
    summary?.startedAt ?? null,
    online && (summary?.running ?? false),
    now,
  );
  const durationValue =
    elapsed !== null
      ? formatDurationCompact(elapsed, online && (summary?.running ?? false))
      : undefined;

  const detailParts: string[] = [];
  if (supervisorTyping) detailParts.push("Supervisor typing…");
  if (summary?.detail) detailParts.push(summary.detail);

  return (
    <Row
      testID={`worktree-row-${node.workspaceId}-${node.path}`}
      title={node.label}
      overline={node.path}
      detail={detailParts.length > 0 ? detailParts.join(" · ") : undefined}
      value={durationValue}
      status={
        !online
          ? { kind: "offline", label: "Offline" }
          : summary?.status
      }
      selected={selected}
      onPress={onPress}
    />
  );
}

function PaneStatusRow({
  pane,
  online,
  now,
  onSelect,
}: {
  readonly pane: ChatPaneStatusItem;
  readonly online: boolean;
  readonly now?: () => number;
  readonly onSelect?: (paneId: string) => void;
}) {
  const { active, claimNow } = usePaneActivityClaim(pane.visible);
  const liveRunning = online && pane.running;
  const elapsed = useLiveStopwatch(pane.startedAt, liveRunning, now);
  const value =
    elapsed !== null ? formatDurationCompact(elapsed, liveRunning) : undefined;

  return (
    <Row
      testID={`pane-row-${pane.id}`}
      title={pane.title}
      detail={
        pane.visible
          ? active
            ? "Active pane"
            : "Visible pane"
          : "Hidden pane"
      }
      value={value}
      selected={active}
      disabled={!pane.visible}
      onPress={() => {
        claimNow();
        onSelect?.(pane.id);
      }}
    />
  );
}

const styles = StyleSheet.create({
  banner: { paddingBottom: 16 },
});
