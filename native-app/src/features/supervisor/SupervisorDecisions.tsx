import { useEffect, useMemo, useRef, useState } from "react";
import { PanResponder, StyleSheet, Text, useWindowDimensions, View } from "react-native";

import { Button } from "../../ui/Button";
import { ErrorNote } from "../../ui/ErrorNote";
import { QuestionCard } from "../../ui/QuestionCard";
import { Row, RowGroup } from "../../ui/Row";
import {
  buildTriageMenuActions,
  DECISION_SWIPE_AXIS_RATIO,
  DECISION_SWIPE_PX,
  decisionKey,
  LARGE_TEXT_SCALE,
  sortInboxOptions,
  type SupervisorActions,
  type SupervisorCopy,
  type SupervisorDecision,
  type SupervisorExternalComponents,
  type SupervisorSession,
  type SupervisorTriageActions,
} from "./types";

export type DecisionItemRendererProps = {
  readonly decision: SupervisorDecision;
  readonly copy: SupervisorCopy;
  readonly actions: SupervisorActions;
  readonly triage?: SupervisorTriageActions;
  readonly machineId?: string | null;
  readonly components?: SupervisorExternalComponents;
};

/**
 * Renders one decision according to its origin (inboxAsk, inboxSecret, or sessionApproval).
 * Avoids Defect #11 (local-only secret denial) and Defect #12 (falling through to LiveDecision
 * when inboxSecret metadata is missing).
 */
export function SupervisorDecisionItem({
  decision,
  copy,
  actions,
  triage,
  machineId,
  components,
}: DecisionItemRendererProps) {
  const [answerState, setAnswerState] = useState<{ readonly choice: number; readonly state: "sending" | "sent" } | undefined>(undefined);
  const [answerError, setAnswerError] = useState<string | null>(null);
  const [secretBusy, setSecretBusy] = useState(false);
  const [localDenied, setLocalDenied] = useState(false);

  // Reset local submission UI whenever the active prompt changes.
  useEffect(() => {
    setAnswerState(undefined);
    setAnswerError(null);
    setSecretBusy(false);
    setLocalDenied(false);
  }, [decision.promptId]);

  if (decision.origin === "inboxAsk" && triage) {
    const sorted = sortInboxOptions(decision.options ?? []);
    const recommendedIndex = sorted.findIndex((opt) => opt.recommended);
    const from = decision.sessionTitle
      ? decision.hostLabel
        ? `${decision.sessionTitle} · ${decision.hostLabel}`
        : decision.sessionTitle
      : undefined;

    const handleAnswer = (choiceIdx: number) => {
      const option = sorted[choiceIdx];
      if (!option || answerState !== undefined) return;
      setAnswerState({ choice: choiceIdx, state: "sending" });
      setAnswerError(null);
      void triage
        .answerInbox(decision.promptId, option.label, option.index)
        .then(() => {
          setAnswerState({ choice: choiceIdx, state: "sent" });
        })
        .catch((err: unknown) => {
          setAnswerState(undefined);
          setAnswerError(err instanceof Error ? err.message : copy.errorTitle);
        });
    };

    return (
      <View testID={`decision-inbox-ask-${decision.promptId}`} style={styles.decisionBlock}>
        {/* CHECK: QuestionCard displays 1-based numbers; option.index is preserved in the triage callback. */}
        <QuestionCard
          question={decision.question ?? copy.needsYourAnswer}
          from={from}
          detail={decision.detail}
          choices={sorted.map((opt) => opt.label)}
          recommended={recommendedIndex >= 0 ? recommendedIndex : undefined}
          answer={answerState}
          onAnswer={handleAnswer}
        />
        {answerError ? <ErrorNote message={answerError} /> : null}
        <View style={styles.openTerminalWrap}>
          <Button
            testID={`decision-open-terminal-${decision.promptId}`}
            kind="plain"
            label={copy.openTerminal}
            onPress={() => actions.openSession(decision.sessionRef)}
          />
        </View>
      </View>
    );
  }

  if (decision.origin === "inboxSecret") {
    const meta = decision.secretMeta ?? null;
    // CHECK: Defect #12 — do NOT fall through to LiveDecision when triage, machineId, or secretMeta is missing.
    if (!triage || !machineId || !meta) {
      return (
        <View testID={`decision-secret-unavailable-${decision.promptId}`} style={styles.decisionBlock}>
          <ErrorNote message={copy.secretUnavailable} />
        </View>
      );
    }

    const isDenied = localDenied || Boolean(triage.deniedSecretIds?.has(decision.promptId));

    const handleShare = async (sealedPayload: string) => {
      if (secretBusy || isDenied) return;
      setSecretBusy(true);
      setAnswerError(null);
      try {
        await triage.shareSecret(meta.askId, meta.requestId, sealedPayload);
      } catch (err: unknown) {
        setAnswerError(err instanceof Error ? err.message : copy.errorTitle);
      } finally {
        setSecretBusy(false);
      }
    };

    const handleDeny = async () => {
      if (secretBusy || isDenied) return;
      setSecretBusy(true);
      setAnswerError(null);
      try {
        await triage.denySecret(decision.promptId);
        setLocalDenied(true);
      } catch (err: unknown) {
        setAnswerError(err instanceof Error ? err.message : copy.errorTitle);
      } finally {
        setSecretBusy(false);
      }
    };

    if (isDenied) {
      return (
        <View
          testID={`decision-secret-denied-${decision.promptId}`}
          accessible
          accessibilityRole="text"
          accessibilityLiveRegion="polite"
          style={styles.deniedBox}
        >
          <Text style={styles.deniedText}>{copy.secretDenied}</Text>
        </View>
      );
    }

    if (components?.renderSecretRequestCard) {
      return (
        <View testID={`decision-secret-${decision.promptId}`} style={styles.decisionBlock}>
          {components.renderSecretRequestCard({
            decision,
            meta,
            machineId,
            denied: isDenied,
            busy: secretBusy,
            onShare: handleShare,
            onDeny: handleDeny,
          })}
          {answerError ? <ErrorNote message={answerError} /> : null}
        </View>
      );
    }

    return (
      <View testID={`decision-secret-fallback-${decision.promptId}`} style={styles.decisionBlock}>
        <ErrorNote message={copy.secretUnavailable} />
      </View>
    );
  }

  if (components?.renderLiveDecision) {
    return (
      <View testID={`decision-live-${decision.promptId}`} style={styles.decisionBlock}>
        {components.renderLiveDecision({ decision, actions })}
      </View>
    );
  }

  return (
    <View testID={`decision-generic-${decision.promptId}`} style={styles.decisionBlock}>
      <RowGroup>
        <Row
          title={decision.question ?? decision.sessionTitle ?? copy.needsYourAnswer}
          overline={decision.hostLabel}
          detail={decision.detail}
          opens
          onPress={() => actions.openSession(decision.sessionRef)}
        />
      </RowGroup>
    </View>
  );
}

export type SupervisorDecisionPagerProps = {
  readonly decisions: readonly SupervisorDecision[];
  readonly selectedIndex: number;
  readonly onSelectIndex: (nextIndex: number) => void;
  readonly copy: SupervisorCopy;
  readonly actions: SupervisorActions;
  readonly triage?: SupervisorTriageActions;
  readonly machineId?: string | null;
  readonly components?: SupervisorExternalComponents;
};

/**
 * Non-chat decision pager with horizontal swipe (>= 48px, |dx| >= |dy| * 1.5), Prev/Next controls,
 * and unique promptId keying (avoids Defect #10).
 */
export function SupervisorDecisionPager({
  decisions,
  selectedIndex,
  onSelectIndex,
  copy,
  actions,
  triage,
  machineId,
  components,
}: SupervisorDecisionPagerProps) {
  const { fontScale } = useWindowDimensions();
  const largeText = fontScale >= LARGE_TEXT_SCALE;
  const count = decisions.length;
  const safeIndex = count === 0 ? 0 : Math.min(Math.max(selectedIndex, 0), count - 1);
  const active = decisions[safeIndex];

  const stateRef = useRef({ safeIndex, count, onSelectIndex });
  stateRef.current = { safeIndex, count, onSelectIndex };

  const panResponder = useMemo(
    () =>
      PanResponder.create({
        onMoveShouldSetPanResponder: (_evt, gesture) => {
          if (stateRef.current.count < 2) return false;
          return (
            Math.abs(gesture.dx) >= DECISION_SWIPE_PX &&
            Math.abs(gesture.dx) >= Math.abs(gesture.dy) * DECISION_SWIPE_AXIS_RATIO
          );
        },
        onPanResponderRelease: (_evt, gesture) => {
          const { safeIndex: idx, count: total, onSelectIndex: select } = stateRef.current;
          if (total < 2) return;
          if (
            Math.abs(gesture.dx) < DECISION_SWIPE_PX ||
            Math.abs(gesture.dx) < Math.abs(gesture.dy) * DECISION_SWIPE_AXIS_RATIO
          ) {
            return;
          }
          if (gesture.dx < 0 && idx < total - 1) {
            select(idx + 1);
          } else if (gesture.dx > 0 && idx > 0) {
            select(idx - 1);
          }
        },
      }),
    [],
  );

  if (!active) return null;

  return (
    <View testID="decision-pager" {...panResponder.panHandlers} style={styles.pager}>
      {/* Keyed by full sessionRef + promptId (fixes Defect #10). */}
      <View key={decisionKey(active)}>
        <SupervisorDecisionItem
          decision={active}
          copy={copy}
          actions={actions}
          triage={triage}
          machineId={machineId}
          components={components}
        />
      </View>

      {count > 1 ? (
        <View style={[styles.pagerControls, largeText && styles.pagerControlsStacked]}>
          <Button
            testID="decision-prev"
            kind="secondary"
            label={copy.previousDecision}
            disabled={safeIndex === 0}
            wide={largeText}
            onPress={() => onSelectIndex(Math.max(0, safeIndex - 1))}
          />
          <Text
            testID="decision-counter"
            accessibilityLiveRegion="polite"
            style={styles.counterText}
          >
            {copy.decisionCounter(safeIndex + 1, count)}
          </Text>
          <Button
            testID="decision-next"
            kind="secondary"
            label={copy.nextDecision}
            disabled={safeIndex >= count - 1}
            wide={largeText}
            onPress={() => onSelectIndex(Math.min(count - 1, safeIndex + 1))}
          />
        </View>
      ) : null}
    </View>
  );
}

export type SupervisorWaitingListProps = {
  readonly rows: readonly SupervisorSession[];
  readonly copy: SupervisorCopy;
  readonly onOpenSession: (sessionRef: string) => void;
  readonly triage?: SupervisorTriageActions;
  readonly renderHeldDraftIndicator?: SupervisorExternalComponents["renderHeldDraftIndicator"];
};

/** Non-chat waiting rows with tap-to-open, long-press triage menu, and held draft indicator. */
export function SupervisorWaitingList({
  rows,
  copy,
  onOpenSession,
  triage,
  renderHeldDraftIndicator,
}: SupervisorWaitingListProps) {
  if (rows.length === 0) return null;
  return (
    <View testID="waiting-row-list">
      <RowGroup title={copy.waiting}>
        {rows.map((session) => {
          const menu = triage ? buildTriageMenuActions(session, triage, copy) : undefined;
          const draftId = session.heldDraftRequestId ?? null;
          return (
            <View key={session.sessionRef}>
              <Row
                testID={`waiting-row-${session.sessionRef}`}
                title={session.title}
                overline={session.projectName ?? session.hostLabel}
                detail={session.detail}
                status={{
                  kind: session.glyph === "failed" ? "failed" : "waiting",
                  label: session.glyph === "failed" ? copy.stopped : copy.waiting,
                }}
                opens
                menu={menu}
                onPress={() => onOpenSession(session.sessionRef)}
              />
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
        })}
      </RowGroup>
    </View>
  );
}

const styles = StyleSheet.create({
  decisionBlock: { gap: 8 },
  openTerminalWrap: { paddingHorizontal: 16 },
  deniedBox: {
    marginHorizontal: 16,
    padding: 16,
    borderRadius: 12,
    borderWidth: StyleSheet.hairlineWidth,
    borderColor: "#999999",
  },
  deniedText: { fontSize: 15 },
  pager: { gap: 12 },
  pagerControls: {
    flexDirection: "row",
    alignItems: "center",
    justifyContent: "space-between",
    paddingHorizontal: 16,
    gap: 8,
  },
  pagerControlsStacked: {
    flexDirection: "column",
    alignItems: "stretch",
  },
  counterText: { fontSize: 14, textAlign: "center" },
  heldDraftWrap: { paddingHorizontal: 16, paddingBottom: 8 },
});
