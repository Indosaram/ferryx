import { useRef, useState } from "react";
import { StyleSheet, useWindowDimensions, View } from "react-native";

import { Button } from "../../ui/Button";
import { EmptyState } from "../../ui/EmptyState";
import { ErrorNote } from "../../ui/ErrorNote";
import { Loading } from "../../ui/Loading";
import { Row, RowGroup } from "../../ui/Row";
import { Screen } from "../../ui/Screen";
import { Status, type StatusProps } from "../../ui/Status";
import { SchedulePickerSheet } from "./SchedulePickerSheet";
import { reportHandoffOutcome } from "./ScheduledSendPromptSheet";
import type { ScheduleHandoffScreenProps, SendLaterItem } from "./types";

function handoffStatusOf(
  row: SendLaterItem,
  formatDateTime: (iso: string) => string,
): { readonly status: StatusProps; readonly detail: string } {
  if (row.status === "handing_off") {
    return {
      status: { kind: "working", label: "Checking" },
      detail: "Checking status with your computer…",
    };
  }
  if (row.last_error === "uncertain") {
    return {
      status: { kind: "waiting", label: "Uncertain" },
      detail: "Could not confirm whether your computer sent this email.",
    };
  }
  if (row.last_error === "failed") {
    return {
      status: { kind: "failed", label: "Failed" },
      detail: "Your computer could not send this email.",
    };
  }
  return {
    status: { kind: "waiting", label: "Waiting" },
    detail: `Waiting on ${row.handoff_label ?? "computer"} for ${formatDateTime(row.scheduled_at)}`,
  };
}

/**
 * Shows phone-scheduled emails eligible to hand off to a paired computer and
 * emails currently handed off.
 *
 * Fixes Section 8 defects:
 * - Uses a synchronous `busyRef` guard so rapid double-taps cannot enqueue
 *   duplicate actions, open multiple copy confirmations, or prematurely clear `busy`.
 * - Surfaces `eligibilityError` with a retry action instead of silently keeping
 *   stale account IDs.
 *
 * CHECK: Contract Section 6c hides `ScheduleHandoffPanel` when both `offers`
 * and `handed` are empty. As a standalone native screen, renders `EmptyState`
 * instead of blank output.
 *
 * CHECK: Contract Section 6c allows copying to a local draft even when
 * `QueryScheduleHandoff` fails offline. Verify whether that can risk duplicate
 * sends if the paired computer already sent the message.
 */
export function ScheduleHandoffScreen({
  items,
  computer,
  eligibleAccountIds,
  eligibilityError,
  loading,
  offline,
  error,
  onRefresh,
  onRetryEligibility,
  onHandOff,
  onTakeBack,
  onRescheduleOnComputer,
  onCancelOnComputer,
  onDropHandoff,
  onCopyToDraft,
  onNotify,
  deps,
}: ScheduleHandoffScreenProps) {
  const { fontScale } = useWindowDimensions();
  const largeText = fontScale >= deps.tokens.largeTextScale;

  const [busy, setBusy] = useState(false);
  const [pendingCopyRow, setPendingCopyRow] = useState<SendLaterItem | null>(null);
  const [rescheduleRow, setRescheduleRow] = useState<SendLaterItem | null>(null);
  const busyRef = useRef(false);

  const runExclusive = async (work: () => Promise<void>) => {
    if (busyRef.current) return;
    busyRef.current = true;
    setBusy(true);
    try {
      await work();
    } catch {
      deps.haptic("error");
      onNotify("error", "Could not complete schedule handoff action.");
    } finally {
      busyRef.current = false;
      setBusy(false);
    }
  };

  const offers = computer
    ? items.filter(
        (item) =>
          item.mode === "confirm" &&
          item.status === "pending" &&
          eligibleAccountIds.has(item.account_id),
      )
    : [];

  const handed = items.filter(
    (item) => item.status === "handing_off" || item.status === "handed_off",
  );

  if (rescheduleRow) {
    return (
      <SchedulePickerSheet
        notice={`Update send time on ${rescheduleRow.handoff_label ?? computer?.label ?? "computer"}.`}
        offline={offline}
        onSelectTime={(scheduledAtIso) =>
          runExclusive(async () => {
            const changed = await onRescheduleOnComputer(rescheduleRow.id, scheduledAtIso);
            if (!changed) {
              onNotify("warning", "Too late — this message was already processed.");
            }
            setRescheduleRow(null);
          })
        }
        onClose={() => setRescheduleRow(null)}
        onNotify={onNotify}
        deps={deps}
      />
    );
  }

  return (
    <Screen testID="schedule-handoff-screen">
      <View style={[styles.page, { gap: deps.tokens.space.m }]}>
        {offline ? (
          <View style={[styles.banner, { paddingHorizontal: deps.tokens.space.l }]}>
            <Status kind="offline" label="Offline — computer handoff requires a connection" />
          </View>
        ) : null}

        {error ? (
          <ErrorNote
            message={error}
            action={onRefresh ? { label: "Try again", onPress: onRefresh } : undefined}
          />
        ) : null}

        {eligibilityError ? (
          <ErrorNote
            message={eligibilityError}
            action={
              onRetryEligibility
                ? { label: "Retry check", onPress: onRetryEligibility }
                : undefined
            }
          />
        ) : null}

        {pendingCopyRow ? (
          <View testID="handoff-copy-confirm" style={{ gap: deps.tokens.space.s }}>
            <ErrorNote message="Copy this message to a new local draft? If your computer already sent or is sending it, copying could lead to a duplicate." />
            <View
              style={[
                styles.confirmActions,
                { paddingHorizontal: deps.tokens.space.l, gap: deps.tokens.space.s },
                largeText ? styles.stacked : styles.inline,
              ]}
            >
              <Button
                testID="confirm-copy-draft"
                kind="destructive"
                wide={largeText}
                label="Copy to draft"
                busy={busy}
                onPress={() =>
                  void runExclusive(async () => {
                    const result = await onCopyToDraft(pendingCopyRow.id);
                    if (result === "copied") {
                      deps.haptic("success");
                      onNotify("success", "Copied to a local draft.");
                    } else if (result === "sent") {
                      onNotify("success", "Your computer already sent this message.");
                    } else {
                      onNotify("warning", "Your computer is currently sending this message.");
                    }
                    setPendingCopyRow(null);
                  })
                }
              />
              <Button
                testID="cancel-copy-draft"
                kind="secondary"
                wide={largeText}
                label="Cancel"
                disabled={busy}
                onPress={() => setPendingCopyRow(null)}
              />
            </View>
          </View>
        ) : null}

        {loading ? (
          <Loading label="Loading scheduled handoffs" />
        ) : offers.length === 0 && handed.length === 0 ? (
          <EmptyState
            title="No scheduled handoffs"
            message={
              computer
                ? `Eligible phone-scheduled emails can be handed off to ${computer.label}.`
                : "Pair a computer to hand off scheduled emails."
            }
            action={onRefresh ? { label: "Refresh", onPress: onRefresh } : undefined}
          />
        ) : (
          <>
            {offers.length > 0 && computer ? (
              <RowGroup title={`Ready to hand off to ${computer.label}`}>
                {offers.map((row) => (
                  <View key={row.id} style={styles.offerBlock}>
                    <Row
                      testID={`handoff-offer-${row.id}`}
                      title={row.subject.trim() || "(No subject)"}
                      detail={deps.formatScheduleDateTime(row.scheduled_at)}
                    />
                    <View
                      style={[
                        styles.rowActions,
                        { paddingHorizontal: deps.tokens.space.l, paddingBottom: deps.tokens.space.m },
                      ]}
                    >
                      <Button
                        testID={`handoff-offer-btn-${row.id}`}
                        kind="primary"
                        wide={largeText}
                        label={`Hand off to ${computer.label}`}
                        busy={busy}
                        disabled={busy || offline}
                        onPress={() =>
                          void runExclusive(async () => {
                            const outcome = await onHandOff(row.id);
                            reportHandoffOutcome(outcome, onNotify);
                          })
                        }
                      />
                    </View>
                  </View>
                ))}
              </RowGroup>
            ) : null}

            {handed.length > 0 ? (
              <RowGroup title="Handed off to computer">
                {handed.map((row) => {
                  const owner = Boolean(computer && computer.key === row.handoff_host);
                  const unsure = row.last_error === "uncertain";
                  const canReschedule =
                    owner && !unsure && row.status === "handed_off" && !row.last_error;
                  const meta = handoffStatusOf(row, deps.formatScheduleDateTime);

                  return (
                    <View key={row.id} style={styles.handedBlock}>
                      <Row
                        testID={`handoff-row-${row.id}`}
                        title={row.subject.trim() || "(No subject)"}
                        detail={meta.detail}
                        status={meta.status}
                      />
                      <View
                        style={[
                          styles.rowActions,
                          largeText ? styles.stacked : styles.wrapped,
                          {
                            paddingHorizontal: deps.tokens.space.l,
                            paddingBottom: deps.tokens.space.m,
                            gap: deps.tokens.space.s,
                          },
                        ]}
                      >
                        {owner && !unsure ? (
                          <>
                            <Button
                              testID={`handoff-take-back-${row.id}`}
                              kind="secondary"
                              wide={largeText}
                              label="Take back"
                              disabled={busy || offline}
                              onPress={() =>
                                void runExclusive(async () => {
                                  const outcome = await onTakeBack(row.id);
                                  reportHandoffOutcome(outcome, onNotify);
                                })
                              }
                            />
                            {canReschedule ? (
                              <Button
                                testID={`handoff-change-time-${row.id}`}
                                kind="secondary"
                                wide={largeText}
                                label="Change time"
                                disabled={busy || offline}
                                onPress={() => {
                                  if (busyRef.current) return;
                                  setRescheduleRow(row);
                                }}
                              />
                            ) : null}
                            <Button
                              testID={`handoff-cancel-${row.id}`}
                              kind="destructive"
                              wide={largeText}
                              label="Cancel"
                              disabled={busy || offline}
                              onPress={() =>
                                void runExclusive(async () => {
                                  const outcome = await onCancelOnComputer(row.id);
                                  reportHandoffOutcome(outcome, onNotify);
                                })
                              }
                            />
                          </>
                        ) : null}

                        {unsure ? (
                          <Button
                            testID={`handoff-remove-${row.id}`}
                            kind="destructive"
                            wide={largeText}
                            label="Remove"
                            disabled={busy}
                            onPress={() =>
                              void runExclusive(async () => {
                                await onDropHandoff(row.id);
                                deps.haptic("commit");
                              })
                            }
                          />
                        ) : null}

                        <Button
                          testID={`handoff-copy-${row.id}`}
                          kind="plain"
                          wide={largeText}
                          label="Copy"
                          disabled={busy}
                          onPress={() => {
                            if (busyRef.current) return;
                            setPendingCopyRow(row);
                          }}
                        />
                      </View>
                    </View>
                  );
                })}
              </RowGroup>
            ) : null}
          </>
        )}
      </View>
    </Screen>
  );
}

const styles = StyleSheet.create({
  page: { paddingBottom: 16 },
  banner: { flexDirection: "row", alignItems: "center" },
  offerBlock: { width: "100%" },
  handedBlock: { width: "100%" },
  rowActions: { flexDirection: "row", alignItems: "center" },
  wrapped: { flexDirection: "row", flexWrap: "wrap" },
  confirmActions: { alignItems: "stretch" },
  inline: { flexDirection: "row", flexWrap: "wrap" },
  stacked: { flexDirection: "column", alignItems: "stretch" },
});
