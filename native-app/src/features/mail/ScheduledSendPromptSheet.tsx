import { useEffect, useRef, useState } from "react";
import { StyleSheet, Text, View } from "react-native";

import { Button } from "../../ui/Button";
import { EmptyState } from "../../ui/EmptyState";
import { ErrorNote } from "../../ui/ErrorNote";
import { Loading } from "../../ui/Loading";
import { Row, RowGroup } from "../../ui/Row";
import { Sheet } from "../../ui/Sheet";
import { Status } from "../../ui/Status";
import { SchedulePickerSheet } from "./SchedulePickerSheet";
import type { HandoffOutcome, NotifyFn, ScheduledSendPromptSheetProps, SendLaterItem } from "./types";

type PromptBusyAction = "send" | "handoff" | "reschedule" | "cancel" | null;

function formatRecipients(raw: string): string {
  try {
    const parsed: unknown = JSON.parse(raw);
    if (Array.isArray(parsed) && parsed.every((item): item is string => typeof item === "string")) {
      return parsed.join(", ");
    }
  } catch {
    // Fall back to raw string per contract Section 6b.
  }
  return raw;
}

export function reportHandoffOutcome(outcome: HandoffOutcome, onNotify: NotifyFn): void {
  if (outcome.kind === "refused") {
    onNotify("error", "The paired computer refused the scheduled send handoff.");
  } else if (outcome.kind === "checking") {
    onNotify("warning", "Checking handoff status with your computer.");
  } else if (outcome.kind === "owned") {
    if (outcome.state === "sent") {
      onNotify("success", "Your computer already sent this message.");
    } else if (outcome.state === "sending" || outcome.state === "uncertain") {
      onNotify("warning", "Your computer is currently handling this message.");
    }
  }
}

/**
 * Due-time confirmation prompt for phone-scheduled emails (`mode === "confirm"`).
 *
 * Uses a synchronous `busyRef` guard, blocks dismissal while an action is in flight,
 * and avoids the unsafe cast on `cancelScheduledSend` (fixes Section 8 defect).
 *
 * CHECK: Contract Section 6b clears `dismissedIds` on web `document` `visibilitychange`
 * -> `"visible"`. On React Native, the host controller should clear `dismissedIds` on
 * `AppState` `"active"` or notification tap.
 *
 * CHECK: Contract Section 6b uses `app.undoTooLate` warning copy when send/reschedule/cancel
 * reports `changed === false` or `cancelled === false`. Verify if schedule-specific wording
 * is preferred.
 */
export function ScheduledSendPromptSheet({
  items,
  tappedId,
  dismissedIds,
  computer,
  eligibleAccountIds,
  loading,
  offline,
  error,
  onSendNow,
  onHandOff,
  onReschedule,
  onCancel,
  onDismiss,
  onRetry,
  onNotify,
  deps,
}: ScheduledSendPromptSheetProps) {
  const nowFn = deps.now ?? Date.now;
  const [busyAction, setBusyAction] = useState<PromptBusyAction>(null);
  const [rescheduleId, setRescheduleId] = useState<string | null>(null);
  const busyRef = useRef(false);

  const dismissedSet = new Set(dismissedIds);
  const nowMs = nowFn();
  const due: SendLaterItem[] = items.filter((item) => {
    if (item.mode !== "confirm" || item.status !== "pending") return false;
    if (dismissedSet.has(item.id)) return false;
    const dueMs = Date.parse(item.scheduled_at);
    return item.id === tappedId || (!Number.isNaN(dueMs) && dueMs <= nowMs);
  });

  const current = (tappedId ? due.find((item) => item.id === tappedId) : undefined) ?? due[0] ?? null;
  const rescheduleTarget = rescheduleId ? (due.find((item) => item.id === rescheduleId) ?? null) : null;
  const canHandOff = Boolean(current && computer && eligibleAccountIds.has(current.account_id));

  useEffect(() => {
    if (rescheduleId !== null && !rescheduleTarget) {
      setRescheduleId(null);
    }
  }, [rescheduleId, rescheduleTarget]);

  const runAction = async (action: Exclude<PromptBusyAction, null>, work: () => Promise<void>) => {
    if (busyRef.current) return;
    busyRef.current = true;
    setBusyAction(action);
    try {
      await work();
    } catch {
      deps.haptic("error");
      onNotify("error", "Failed to update scheduled email.");
    } finally {
      busyRef.current = false;
      setBusyAction(null);
    }
  };

  const handleClose = () => {
    if (busyRef.current) return;
    if (current) {
      onDismiss(current.id);
    }
  };

  if (rescheduleTarget) {
    return (
      <SchedulePickerSheet
        notice="Phone-scheduled emails ask for confirmation when they are due."
        offline={offline}
        onSelectTime={(scheduledAtIso) =>
          runAction("reschedule", async () => {
            const answer = await onReschedule(rescheduleTarget.id, scheduledAtIso);
            if (!answer.changed) {
              onNotify("warning", "Too late — this message was already processed.");
            }
            setRescheduleId(null);
          })
        }
        onClose={() => setRescheduleId(null)}
        onNotify={onNotify}
        deps={deps}
      />
    );
  }

  return (
    <Sheet title="Ready to send?" onClose={handleClose}>
      <View style={[styles.body, { gap: deps.tokens.space.m }]}>
        {offline ? (
          <View style={[styles.banner, { paddingHorizontal: deps.tokens.space.l }]}>
            <Status kind="offline" label="Offline — reconnect to send or reschedule" />
          </View>
        ) : null}

        {error ? (
          <ErrorNote
            message={error}
            action={onRetry ? { label: "Try again", onPress: onRetry } : undefined}
          />
        ) : null}

        {loading ? (
          <Loading label="Loading due scheduled emails" />
        ) : !current ? (
          <EmptyState
            title="No emails due right now"
            message="Scheduled emails awaiting your confirmation will appear here when due."
          />
        ) : (
          <>
            {current.last_error ? (
              <ErrorNote message="This email was not sent on the previous attempt." />
            ) : null}

            <RowGroup title="Message details">
              <Row title="To" detail={formatRecipients(current.to_addresses)} />
              <Row title="Subject" detail={current.subject.trim() || "(No subject)"} />
              <Row title="Scheduled for" value={deps.formatScheduleDateTime(current.scheduled_at)} />
            </RowGroup>

            {current.body_text.trim().length > 0 ? (
              <View
                style={[
                  styles.previewBox,
                  {
                    marginHorizontal: deps.tokens.space.l,
                    padding: deps.tokens.space.m,
                    backgroundColor: deps.colors.surface,
                    borderColor: deps.colors.border,
                    borderRadius: deps.tokens.radius.control,
                  },
                ]}
              >
                <Text
                  testID="scheduled-body-preview"
                  accessibilityLabel="Message preview"
                  style={[styles.previewText, { color: deps.colors.text }]}
                >
                  {current.body_text}
                </Text>
              </View>
            ) : null}

            <View style={[styles.actions, { paddingHorizontal: deps.tokens.space.l, gap: deps.tokens.space.s }]}>
              <Button
                testID="scheduled-send-now"
                kind="primary"
                wide
                label="Send now"
                busy={busyAction === "send"}
                disabled={busyAction !== null || offline}
                onPress={() =>
                  void runAction("send", async () => {
                    const answer = await onSendNow(current.id);
                    if (!answer.changed && answer.status !== "sending") {
                      onNotify("warning", "Too late — this message was already processed.");
                      return;
                    }
                    if (answer.changed && answer.status === "pending") {
                      onNotify("warning", "This email was not sent. Try again later.");
                      onDismiss(current.id);
                      return;
                    }
                    deps.haptic("success");
                  })
                }
              />

              {canHandOff && computer ? (
                <Button
                  testID="scheduled-handoff"
                  kind="secondary"
                  wide
                  label={`Hand off to ${computer.label}`}
                  busy={busyAction === "handoff"}
                  disabled={busyAction !== null || offline}
                  onPress={() =>
                    void runAction("handoff", async () => {
                      const outcome = await onHandOff(current.id);
                      reportHandoffOutcome(outcome, onNotify);
                    })
                  }
                />
              ) : null}

              <Button
                testID="scheduled-change-time"
                kind="secondary"
                wide
                label="Change time"
                disabled={busyAction !== null || offline}
                onPress={() => setRescheduleId(current.id)}
              />

              <Button
                testID="scheduled-cancel"
                kind="destructive"
                wide
                label="Cancel scheduled send"
                busy={busyAction === "cancel"}
                disabled={busyAction !== null || offline}
                onPress={() =>
                  void runAction("cancel", async () => {
                    const answer = await onCancel(current.id);
                    if (answer.cancelled === false) {
                      onNotify("warning", "Too late — this message was already processed.");
                      return;
                    }
                    deps.haptic("commit");
                  })
                }
              />

              <Button
                testID="scheduled-later"
                kind="plain"
                wide
                label="Later"
                disabled={busyAction !== null}
                onPress={handleClose}
              />
            </View>
          </>
        )}
      </View>
    </Sheet>
  );
}

const styles = StyleSheet.create({
  body: { paddingBottom: 16 },
  banner: { flexDirection: "row", alignItems: "center" },
  previewBox: { borderWidth: StyleSheet.hairlineWidth },
  previewText: { fontSize: 15, lineHeight: 22 },
  actions: { alignItems: "stretch" },
});
