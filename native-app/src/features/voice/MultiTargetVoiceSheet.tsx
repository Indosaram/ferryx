import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { StyleSheet, Text, TextInput, useWindowDimensions, View } from "react-native";

import { Button } from "../../ui/Button";
import { EmptyState } from "../../ui/EmptyState";
import { ErrorNote } from "../../ui/ErrorNote";
import { Loading } from "../../ui/Loading";
import { Row, RowGroup } from "../../ui/Row";
import { Sheet } from "../../ui/Sheet";
import { Status } from "../../ui/Status";
import { Touch } from "../../ui/Touch";

import type {
  DictionaryHintsConfig,
  DispatchResult,
  MultiTargetVoiceSheetProps,
  VoiceLanguage,
  VoiceSendModeId,
  VoiceSendModeOption,
  VoiceThemeTokens,
} from "./types";
import {
  allTargetsSucceeded,
  DEFAULT_DICTIONARY_CONFIG,
  DEFAULT_SCHEDULED_SEND_MINUTES,
  defaultMapDeliveryStatusKind,
  filterInitialSessionIds,
  joinUtterance,
  parseDictionaryDraft,
  toggleSessionId,
} from "./voiceLogic";

const DEFAULT_THEME: VoiceThemeTokens = {
  surface: "#F5F5F7",
  control: "#E5E5EA",
  primary: "#007AFF",
  onPrimary: "#FFFFFF",
  text: "#111111",
  textSecondary: "#555555",
  border: "#D1D1D6",
  inputBorder: "#C7C7CC",
  danger: "#D70015",
  largeTextScale: 1.35,
};

const DEFAULT_SEND_MODES: readonly VoiceSendModeOption[] = [
  { id: "afterTurn", label: "After current turn", labelKo: "현재 턴 후 보내기" },
  { id: "inMinutes", label: "In minutes", labelKo: "분 후 보내기" },
];

interface VoiceCopy {
  readonly title: string;
  readonly loadingSessions: string;
  readonly emptyTitle: string;
  readonly emptyMessage: string;
  readonly retryLoad: string;
  readonly offlineBanner: string;
  readonly offlineDetail: string;
  readonly sessionsHeading: string;
  readonly sessionFallback: string;
  readonly transcriptLabel: string;
  readonly transcriptPlaceholderMic: string;
  readonly transcriptPlaceholderType: string;
  readonly startDictation: string;
  readonly stopDictation: string;
  readonly dictationUnavailable: string;
  readonly sendModeHeading: string;
  readonly inMinutes: (minutes: number) => string;
  readonly send: string;
  readonly sendToMany: (count: number) => string;
  readonly outcomesHeading: string;
  readonly newMessage: string;
  readonly retryFailed: (count: number) => string;
  readonly dispatchFailed: string;
  readonly dictionary: string;
  readonly dictionaryInstructions: (arrow: string, maxEntries: number, maxLength: number) => string;
  readonly dictionaryInputLabel: string;
  readonly dictionarySave: string;
  readonly dictionarySaved: string;
  readonly dictionarySaveFailed: string;
  readonly dictionaryOverLongSkipped: (count: number) => string;
  readonly dictionaryExtraSkipped: (count: number) => string;
  readonly confirmCloseMessage: string;
  readonly confirmCloseKeep: string;
  readonly confirmCloseDiscard: string;
}

function getCopy(language: VoiceLanguage): VoiceCopy {
  if (language === "ko") {
    return {
      title: "세션에 받아쓰기",
      loadingSessions: "세션 불러오는 중",
      emptyTitle: "사용 가능한 세션이 없습니다",
      emptyMessage: "메시지를 보낼 활성 세션을 시작한 뒤 다시 시도하세요.",
      retryLoad: "다시 시도",
      offlineBanner: "오프라인",
      offlineDetail: "네트워크에 연결되어 있지 않아 메시지를 보낼 수 없습니다. 작성한 내용은 유지됩니다.",
      sessionsHeading: "대상 세션",
      sessionFallback: "세션",
      transcriptLabel: "받아쓰기 내용",
      transcriptPlaceholderMic: "마이크를 탭하고 말하세요…",
      transcriptPlaceholderType: "메시지 입력…",
      startDictation: "받아쓰기 시작",
      stopDictation: "받아쓰기 중지",
      dictationUnavailable: "받아쓰기를 사용할 수 없음",
      sendModeHeading: "전송 방식",
      inMinutes: (minutes) => `${minutes}분 후`,
      send: "보내기",
      sendToMany: (count) => `${count}개 세션에 보내기`,
      outcomesHeading: "전송 결과",
      newMessage: "새 메시지",
      retryFailed: (count) => `실패 재시도 (${count})`,
      dispatchFailed: "메시지를 보내지 못했습니다. 다시 시도해 주세요.",
      dictionary: "사전",
      dictionaryInstructions: (arrow, maxEntries, maxLength) =>
        `한 줄에 단어 또는 이름 하나씩 입력하거나 '들은 말 ${arrow} 올바른 말' 형식으로 입력하세요. (최대 ${maxEntries}개, 항목당 ${maxLength}자)`,
      dictionaryInputLabel: "사전 힌트 목록",
      dictionarySave: "저장",
      dictionarySaved: "저장했습니다.",
      // CHECK: Web contract says "페이지를 닫을 때까지 적용됩니다." ("until you close the page").
      // On native Expo, consider changing "페이지" to "앱" ("app") during product copy review.
      dictionarySaveFailed: "이 기기에 사전을 저장하지 못했습니다. 페이지를 닫을 때까지 적용됩니다.",
      dictionaryOverLongSkipped: (count) => `${count}개 항목이 너무 길어 건너뛰었습니다.`,
      dictionaryExtraSkipped: (count) => `제한을 초과한 ${count}개 항목을 건너뛰었습니다.`,
      confirmCloseMessage: "보내지 않은 메시지가 있습니다. 닫고 내용을 버릴까요?",
      confirmCloseKeep: "계속 작성",
      confirmCloseDiscard: "버리고 닫기",
    };
  }
  return {
    title: "Dictate to sessions",
    loadingSessions: "Loading sessions",
    emptyTitle: "No sessions available",
    emptyMessage: "Start an active session to dictate a message, then try again.",
    retryLoad: "Try again",
    offlineBanner: "Offline",
    offlineDetail: "You are offline and cannot send right now. Your draft stays here.",
    sessionsHeading: "Target sessions",
    sessionFallback: "Session",
    transcriptLabel: "Dictation transcript",
    transcriptPlaceholderMic: "Tap the microphone and speak…",
    transcriptPlaceholderType: "Type the message…",
    startDictation: "Start dictation",
    stopDictation: "Stop dictation",
    dictationUnavailable: "Dictation unavailable",
    sendModeHeading: "Send timing",
    inMinutes: (minutes) => `In ${minutes} min`,
    send: "Send",
    sendToMany: (count) => `Send to ${count} sessions`,
    outcomesHeading: "Delivery status",
    newMessage: "New message",
    retryFailed: (count) => `Retry failed (${count})`,
    dispatchFailed: "Could not send the message. Try again.",
    dictionary: "Dictionary",
    dictionaryInstructions: (arrow, maxEntries, maxLength) =>
      `One word or name per line, or heard ${arrow} Correct. (Up to ${maxEntries} entries, ${maxLength} chars each.)`,
    dictionaryInputLabel: "Dictionary hints",
    dictionarySave: "Save",
    dictionarySaved: "Saved.",
    // CHECK: Web contract says "until you close the page". On native Expo, consider "until you close the app".
    dictionarySaveFailed: "Could not save the dictionary on this device. It applies until you close the page.",
    dictionaryOverLongSkipped: (count) => `${count} too long, skipped.`,
    dictionaryExtraSkipped: (count) => `${count} extra entries skipped.`,
    confirmCloseMessage: "You have an unsent message. Discard it and close?",
    confirmCloseKeep: "Keep editing",
    confirmCloseDiscard: "Discard and close",
  };
}

/**
 * Multi-target voice dictation sheet.
 * Mounts its interactive body only while `open` is true, per contract.
 */
export function MultiTargetVoiceSheet(props: MultiTargetVoiceSheetProps) {
  if (!props.open) return null;
  return <VoiceSheetBody {...props} />;
}

function VoiceSheetBody({
  onClose,
  sessions,
  initialSessionIds,
  loading = false,
  slowLoading,
  loadError = null,
  onRetryLoad,
  offline = false,
  autoStart = false,
  dictation,
  sendModes = DEFAULT_SEND_MODES,
  scheduledSendMinutes = DEFAULT_SCHEDULED_SEND_MINUTES,
  onDispatch,
  onRetry,
  dictionaryHints,
  dictionaryConfig,
  onSaveDictionary,
  language = "en",
  deps,
}: MultiTargetVoiceSheetProps) {
  const theme = useMemo<VoiceThemeTokens>(
    () => ({ ...DEFAULT_THEME, ...(deps?.theme ?? {}) }),
    [deps?.theme],
  );
  const copy = useMemo(() => getCopy(language), [language]);
  const { fontScale } = useWindowDimensions();
  const isLargeText = fontScale >= theme.largeTextScale;

  const resolvedDictConfig = useMemo<DictionaryHintsConfig>(
    () => ({
      maxEntries: dictionaryConfig?.maxEntries ?? DEFAULT_DICTIONARY_CONFIG.maxEntries,
      maxLength: dictionaryConfig?.maxLength ?? DEFAULT_DICTIONARY_CONFIG.maxLength,
      mapArrow: dictionaryConfig?.mapArrow ?? DEFAULT_DICTIONARY_CONFIG.mapArrow,
    }),
    [dictionaryConfig?.mapArrow, dictionaryConfig?.maxEntries, dictionaryConfig?.maxLength],
  );

  const [targets, setTargets] = useState<string[]>(() => filterInitialSessionIds(initialSessionIds, sessions));
  const initialAppliedRef = useRef(sessions.length > 0);
  const initialSessionIdsRef = useRef(initialSessionIds);
  initialSessionIdsRef.current = initialSessionIds;
  const [text, setText] = useState("");
  const committedRef = useRef("");
  const [sendMode, setSendMode] = useState<VoiceSendModeId>("afterTurn");
  const [sending, setSending] = useState(false);
  const inflightRef = useRef(false);
  const mountedRef = useRef(true);
  const [result, setResult] = useState<DispatchResult | null>(null);
  const [dispatchError, setDispatchError] = useState<string | null>(null);
  const [dictionaryOpen, setDictionaryOpen] = useState(false);
  const joinedHints = useMemo(() => dictionaryHints.join("\n"), [dictionaryHints]);
  const [dictionaryDraft, setDictionaryDraft] = useState(joinedHints);
  const [dictionaryDirty, setDictionaryDirty] = useState(false);
  const prevJoinedHintsRef = useRef(joinedHints);
  const [confirmingClose, setConfirmingClose] = useState(false);

  const resultLocked = result !== null && result.outcomes.length > 0;
  const controlsLocked = sending || resultLocked;
  const controlsLockedRef = useRef(controlsLocked);
  controlsLockedRef.current = controlsLocked;
  const dictationBlockedByOffline = offline && dictation.requiresNetwork === true;
  const canDictate = dictation.available && !dictationBlockedByOffline && !sending;
  const canPressMic = (dictation.dictating && !sending) || canDictate;
  const dictatingRef = useRef(dictation.dictating);
  dictatingRef.current = dictation.dictating;
  const dictationStopRef = useRef(dictation.stop);
  dictationStopRef.current = dictation.stop;

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      if (dictatingRef.current) {
        dictatingRef.current = false;
        dictationStopRef.current();
      }
    };
  }, []);

  useEffect(() => {
    if (dictationBlockedByOffline && dictation.dictating) {
      dictatingRef.current = false;
      dictationStopRef.current();
    }
  }, [dictationBlockedByOffline, dictation.dictating]);

  useEffect(() => {
    if (joinedHints !== prevJoinedHintsRef.current) {
      prevJoinedHintsRef.current = joinedHints;
      if (!dictionaryDirty) {
        setDictionaryDraft(joinedHints);
      }
    }
  }, [dictionaryDirty, joinedHints]);

  // Keep selected targets valid if `sessions` updates while the sheet is open.
  useEffect(() => {
    if (!initialAppliedRef.current && sessions.length > 0) {
      initialAppliedRef.current = true;
      setTargets(filterInitialSessionIds(initialSessionIdsRef.current, sessions));
      return;
    }
    setTargets((current) => {
      const valid = new Set(sessions.map((session) => session.sessionId));
      const next = current.filter((id) => valid.has(id));
      if (next.length === current.length) return current;
      return next;
    });
  }, [sessions]);

  // Subscribe to live partial and final dictation events.
  useEffect(() => {
    return dictation.subscribe({
      onPartial: (partial) => {
        if (controlsLockedRef.current || inflightRef.current) return;
        setText(joinUtterance(committedRef.current, partial));
      },
      onFinal: (finalText) => {
        if (controlsLockedRef.current || inflightRef.current) return;
        const nextCommitted = joinUtterance(committedRef.current, finalText);
        committedRef.current = nextCommitted;
        setText(nextCommitted);
      },
    });
  }, [dictation]);

  // Auto-start dictation once on open when requested and ready.
  const autoStartFiredRef = useRef(false);
  const startRef = useRef(dictation.start);
  startRef.current = dictation.start;
  useEffect(() => {
    if (autoStartFiredRef.current) return;
    if (!autoStart || loading || loadError !== null || sessions.length === 0) return;
    if (!dictation.available || dictationBlockedByOffline) return;
    autoStartFiredRef.current = true;
    startRef.current();
  }, [autoStart, dictation.available, dictationBlockedByOffline, loadError, loading, sessions.length]);

  const startNewMessage = useCallback(() => {
    setResult(null);
    setDispatchError(null);
    committedRef.current = "";
    setText("");
  }, []);

  const handleToggleTarget = useCallback(
    (sessionId: string) => {
      if (controlsLocked) return;
      deps?.haptic?.("commit");
      setTargets((current) => toggleSessionId(current, sessionId));
    },
    [controlsLocked, deps],
  );

  const handleChangeText = useCallback(
    (nextText: string) => {
      if (controlsLocked) return;
      // CHECK: React Native multiline TextInput handles Hangul/Korean IME composition natively
      // without intercepting Enter to submit. If a hardware-keyboard Enter-to-send shortcut is
      // added later, it must guard against active IME composition.
      committedRef.current = nextText;
      setText(nextText);
      if (confirmingClose && nextText.trim().length === 0) {
        setConfirmingClose(false);
      }
    },
    [confirmingClose, controlsLocked],
  );

  const handleToggleMic = useCallback(() => {
    if (!canPressMic) return;
    if (!dictation.dictating && resultLocked) {
      startNewMessage();
    }
    deps?.haptic?.("commit");
    dictation.toggle();
  }, [canPressMic, deps, dictation, resultLocked, startNewMessage]);

  const handleSend = useCallback(async () => {
    // Synchronous ref guard prevents double-tap dispatch in the same render tick.
    if (inflightRef.current || sending || resultLocked || offline || targets.length === 0 || !text.trim()) {
      return;
    }
    inflightRef.current = true;
    setSending(true);
    setDispatchError(null);
    setConfirmingClose(false);
    if (dictation.dictating) {
      dictatingRef.current = false;
      dictation.stop();
    }
    try {
      const next = await onDispatch({
        sessionIds: targets,
        text,
        sendMode,
        scheduledSendMinutes,
      });
      if (!mountedRef.current) return;
      setResult(next);
      if (allTargetsSucceeded(next.outcomes)) {
        committedRef.current = "";
        setText("");
        deps?.haptic?.("success");
      } else {
        deps?.haptic?.("error");
      }
    } catch {
      if (!mountedRef.current) return;
      setDispatchError(copy.dispatchFailed);
      deps?.haptic?.("error");
    } finally {
      inflightRef.current = false;
      if (mountedRef.current) {
        setSending(false);
      }
    }
  }, [
    copy.dispatchFailed,
    deps,
    dictation,
    offline,
    onDispatch,
    resultLocked,
    scheduledSendMinutes,
    sendMode,
    sending,
    targets,
    text,
  ]);

  const handleRetry = useCallback(async () => {
    if (inflightRef.current || sending || offline || !result || result.retryableSessionIds.length === 0) {
      return;
    }
    inflightRef.current = true;
    setSending(true);
    setDispatchError(null);
    try {
      const next = await onRetry(result);
      if (!mountedRef.current) return;
      setResult(next);
      if (allTargetsSucceeded(next.outcomes)) {
        committedRef.current = "";
        setText("");
        deps?.haptic?.("success");
      } else {
        deps?.haptic?.("error");
      }
    } catch {
      if (!mountedRef.current) return;
      setDispatchError(copy.dispatchFailed);
      deps?.haptic?.("error");
    } finally {
      inflightRef.current = false;
      if (mountedRef.current) {
        setSending(false);
      }
    }
  }, [copy.dispatchFailed, deps, offline, onRetry, result, sending]);

  const handleRequestClose = useCallback(() => {
    const hasUnsentWork = sending || (text.trim().length > 0 && !resultLocked);
    if (hasUnsentWork && !confirmingClose) {
      setConfirmingClose(true);
      return;
    }
    if (dictation.dictating) {
      dictatingRef.current = false;
      dictation.stop();
    }
    onClose();
  }, [confirmingClose, dictation, onClose, resultLocked, sending, text]);

  const handleDiscardAndClose = useCallback(() => {
    if (dictation.dictating) {
      dictatingRef.current = false;
      dictation.stop();
    }
    setConfirmingClose(false);
    onClose();
  }, [dictation, onClose]);

  const mapStatusKind = deps?.mapDeliveryStatusKind ?? defaultMapDeliveryStatusKind;
  const sendLabel = targets.length > 1 ? copy.sendToMany(targets.length) : copy.send;
  const sendDisabled = sending || resultLocked || offline || targets.length === 0 || text.trim().length === 0;

  const sessionLabelById = useMemo(() => {
    const map = new Map<string, string>();
    for (const session of sessions) {
      if (session.label && session.label.trim().length > 0) {
        map.set(session.sessionId, session.label);
      }
    }
    return map;
  }, [sessions]);

  const dictationErrorMessage = dictation.error
    ? dictation.error.detail
      ? `${dictation.error.message} ${dictation.error.detail}`
      : dictation.error.message
    : null;

  // CHECK: Shared `Sheet` component hardcodes `label="Close"` on its internal close IconButton
  // rather than accepting a localized `closeLabel` prop.
  return (
    <Sheet title={copy.title} onClose={handleRequestClose}>
      <View testID="voice-sheet-body" style={styles.container}>
        {confirmingClose ? (
          <View
            testID="close-confirmation"
            accessibilityLiveRegion="polite"
            style={[styles.confirmBanner, { backgroundColor: theme.surface, borderColor: theme.border }]}
          >
            <Text style={[styles.confirmText, { color: theme.text }]}>{copy.confirmCloseMessage}</Text>
            <View style={[styles.actionRow, isLargeText && styles.actionColumn]}>
              <Button
                testID="confirm-keep-editing"
                kind="secondary"
                label={copy.confirmCloseKeep}
                wide={isLargeText}
                onPress={() => setConfirmingClose(false)}
              />
              <Button
                testID="confirm-discard-close"
                kind="destructive"
                label={copy.confirmCloseDiscard}
                wide={isLargeText}
                onPress={handleDiscardAndClose}
              />
            </View>
          </View>
        ) : null}

        {offline ? (
          <View testID="offline-banner" style={styles.offlineSection}>
            <View style={styles.offlineBadge}>
              <Status kind="offline" label={copy.offlineBanner} />
            </View>
            <ErrorNote message={copy.offlineDetail} />
          </View>
        ) : null}

        {loading ? (
          <Loading label={copy.loadingSessions} slow={slowLoading} />
        ) : loadError !== null ? (
          <View testID="load-error" style={styles.stateBlock}>
            <ErrorNote
              message={loadError}
              action={onRetryLoad ? { label: copy.retryLoad, onPress: onRetryLoad } : undefined}
            />
          </View>
        ) : sessions.length === 0 ? (
          <EmptyState
            title={copy.emptyTitle}
            message={copy.emptyMessage}
            action={onRetryLoad ? { label: copy.retryLoad, onPress: onRetryLoad } : undefined}
          />
        ) : (
          <>
            {/* Target session chips */}
            <View style={styles.section}>
              <Text accessibilityRole="header" style={[styles.sectionTitle, { color: theme.textSecondary }]}>
                {copy.sessionsHeading}
              </Text>
              <View style={styles.chipWrap}>
                {sessions.map((session) => {
                  const selected = targets.includes(session.sessionId);
                  const label = session.label?.trim() || copy.sessionFallback;
                  return (
                    <Touch
                      key={session.sessionId}
                      testID={`session-chip-${session.sessionId}`}
                      accessibilityRole="checkbox"
                      accessibilityLabel={label}
                      accessibilityState={{ checked: selected, disabled: controlsLocked }}
                      disabled={controlsLocked}
                      feedback="dim"
                      onPress={() => handleToggleTarget(session.sessionId)}
                      style={[
                        styles.chip,
                        {
                          backgroundColor: selected ? theme.primary : theme.control,
                          borderColor: selected ? theme.primary : theme.border,
                        },
                        isLargeText && styles.chipLargeText,
                        controlsLocked && styles.disabled,
                      ]}
                    >
                      <Text style={[styles.chipText, { color: selected ? theme.onPrimary : theme.text }]}>
                        {label}
                      </Text>
                    </Touch>
                  );
                })}
              </View>
            </View>

            {/* Transcript editor */}
            <View style={styles.section}>
              <Text style={[styles.sectionTitle, { color: theme.textSecondary }]}>{copy.transcriptLabel}</Text>
              <TextInput
                testID="voice-transcript-input"
                accessibilityLabel={copy.transcriptLabel}
                multiline
                editable={!controlsLocked}
                value={text}
                onChangeText={handleChangeText}
                placeholder={dictation.available ? copy.transcriptPlaceholderMic : copy.transcriptPlaceholderType}
                placeholderTextColor={theme.textSecondary}
                textAlignVertical="top"
                style={[
                  styles.transcriptInput,
                  {
                    color: theme.text,
                    backgroundColor: theme.surface,
                    borderColor: theme.inputBorder,
                  },
                  controlsLocked && styles.disabled,
                ]}
              />
            </View>

            {/* Dictation error */}
            {dictationErrorMessage !== null ? (
              // CHECK: Shared `ErrorNote` has no `errorCode` / `detail` prop (unlike web `data-error-code`).
              // The error code is preserved in accessibilityHint / testID wrapper for diagnostics.
              <View testID="dictation-error" accessibilityHint={dictation.error?.code}>
                <ErrorNote message={dictationErrorMessage} />
              </View>
            ) : null}

            {/* Primary controls: Mic + Send */}
            <View
              testID="primary-actions"
              style={[styles.section, styles.actionRow, isLargeText && styles.actionColumn]}
            >
              <Button
                testID="voice-mic-button"
                kind={dictation.dictating ? "destructive" : "secondary"}
                label={
                  !dictation.available
                    ? copy.dictationUnavailable
                    : dictation.dictating
                      ? copy.stopDictation
                      : copy.startDictation
                }
                disabled={!canPressMic}
                wide={isLargeText}
                onPress={handleToggleMic}
              />
              <Button
                testID="voice-send-button"
                kind="primary"
                label={sendLabel}
                busy={sending}
                disabled={sendDisabled}
                wide={isLargeText}
                onPress={() => void handleSend()}
              />
            </View>

            {/* Send mode radio group */}
            <RowGroup title={copy.sendModeHeading}>
              {sendModes.map((option) => {
                const optionLabel =
                  option.id === "inMinutes"
                    ? copy.inMinutes(scheduledSendMinutes)
                    : language === "ko" && option.labelKo
                      ? option.labelKo
                      : option.label;
                return (
                  <Row
                    key={option.id}
                    testID={`send-mode-${option.id}`}
                    title={optionLabel}
                    selected={sendMode === option.id}
                    disabled={controlsLocked}
                    onPress={() => {
                      if (controlsLocked) return;
                      deps?.haptic?.("commit");
                      setSendMode(option.id);
                    }}
                  />
                );
              })}
            </RowGroup>

            {/* Dispatch exception error */}
            {dispatchError !== null ? (
              <View testID="dispatch-error" style={styles.stateBlock}>
                <ErrorNote message={dispatchError} />
              </View>
            ) : null}

            {/* Delivery outcomes */}
            {resultLocked && result !== null ? (
              <View testID="outcomes-section">
                <RowGroup title={copy.outcomesHeading}>
                  {result.outcomes.map((outcome) => {
                    const label =
                      outcome.sessionLabel?.trim() ||
                      sessionLabelById.get(outcome.sessionId) ||
                      copy.sessionFallback;
                    return (
                      <Row
                        key={outcome.requestId ?? outcome.sessionId}
                        testID={`outcome-${outcome.sessionId}`}
                        title={label}
                        status={{
                          kind: mapStatusKind(outcome.state.state),
                          label: outcome.state.label,
                        }}
                      />
                    );
                  })}
                </RowGroup>
                <View
                  testID="outcome-actions"
                  style={[styles.section, styles.actionRow, isLargeText && styles.actionColumn]}
                >
                  <Button
                    testID="voice-new-message-button"
                    kind="secondary"
                    label={copy.newMessage}
                    disabled={sending}
                    wide={isLargeText}
                    onPress={startNewMessage}
                  />
                  {result.retryableSessionIds.length > 0 ? (
                    <Button
                      testID="voice-retry-failed-button"
                      kind="primary"
                      label={copy.retryFailed(result.retryableSessionIds.length)}
                      busy={sending}
                      disabled={sending || offline}
                      wide={isLargeText}
                      onPress={() => void handleRetry()}
                    />
                  ) : null}
                </View>
              </View>
            ) : null}

            {/* Dictionary panel toggle & editor */}
            <View style={styles.section}>
              <Touch
                testID="dictionary-toggle"
                accessibilityRole="button"
                accessibilityLabel={copy.dictionary}
                accessibilityState={{ expanded: dictionaryOpen }}
                feedback="dim"
                onPress={() => setDictionaryOpen((open) => !open)}
                style={styles.dictionaryToggle}
              >
                <Text style={[styles.dictionaryToggleText, { color: theme.primary }]}>
                  {copy.dictionary}
                </Text>
              </Touch>
              {dictionaryOpen ? (
                <DictionaryHintsPanel
                  draft={dictionaryDraft}
                  config={resolvedDictConfig}
                  copy={copy}
                  theme={theme}
                  isLargeText={isLargeText}
                  onChangeDraft={(next) => {
                    setDictionaryDraft(next);
                    setDictionaryDirty(true);
                  }}
                  onSaveComplete={(entries, persisted) => {
                    setDictionaryDirty(false);
                    if (persisted) {
                      setDictionaryDraft(entries.join("\n"));
                    }
                  }}
                  onSave={onSaveDictionary}
                />
              ) : null}
            </View>
          </>
        )}
      </View>
    </Sheet>
  );
}

interface DictionaryHintsPanelProps {
  readonly draft: string;
  readonly config: DictionaryHintsConfig;
  readonly copy: VoiceCopy;
  readonly theme: VoiceThemeTokens;
  readonly isLargeText: boolean;
  readonly onChangeDraft: (next: string) => void;
  readonly onSaveComplete: (entries: readonly string[], persisted: boolean) => void;
  readonly onSave: (entries: readonly string[]) => Promise<boolean>;
}

function DictionaryHintsPanel({
  draft,
  config,
  copy,
  theme,
  isLargeText,
  onChangeDraft,
  onSaveComplete,
  onSave,
}: DictionaryHintsPanelProps) {
  const [saving, setSaving] = useState(false);
  const [notice, setNotice] = useState<string | null>(null);
  const [noticeIsError, setNoticeIsError] = useState(false);
  const savingRef = useRef(false);
  const mountedRef = useRef(true);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  const parsed = useMemo(
    () => parseDictionaryDraft(draft, config.maxEntries, config.maxLength),
    [config.maxEntries, config.maxLength, draft],
  );

  const handleSave = useCallback(async () => {
    if (savingRef.current || saving) return;
    savingRef.current = true;
    setSaving(true);
    setNotice(null);
    setNoticeIsError(false);
    try {
      const persisted = await onSave(parsed.entries);
      if (!mountedRef.current) return;
      onSaveComplete(parsed.entries, persisted);
      setNotice(persisted ? copy.dictionarySaved : copy.dictionarySaveFailed);
      setNoticeIsError(!persisted);
    } catch {
      if (!mountedRef.current) return;
      setNotice(copy.dictionarySaveFailed);
      setNoticeIsError(true);
    } finally {
      savingRef.current = false;
      if (mountedRef.current) {
        setSaving(false);
      }
    }
  }, [copy.dictionarySaveFailed, copy.dictionarySaved, onSave, onSaveComplete, parsed.entries, saving]);

  return (
    <View testID="dictionary-panel" style={[styles.dictionaryPanel, { backgroundColor: theme.surface, borderColor: theme.border }]}>
      <Text style={[styles.dictionaryHelp, { color: theme.textSecondary }]}>
        {copy.dictionaryInstructions(config.mapArrow, config.maxEntries, config.maxLength)}
      </Text>
      <TextInput
        testID="dictionary-input"
        accessibilityLabel={copy.dictionaryInputLabel}
        multiline
        editable={!saving}
        value={draft}
        onChangeText={(next) => {
          onChangeDraft(next);
          setNotice(null);
        }}
        textAlignVertical="top"
        style={[
          styles.dictionaryInput,
          { color: theme.text, borderColor: theme.inputBorder },
        ]}
      />
      {parsed.overLongCount > 0 ? (
        <Text testID="dictionary-overlong-warning" style={[styles.dictionaryWarning, { color: theme.danger }]}>
          {copy.dictionaryOverLongSkipped(parsed.overLongCount)}
        </Text>
      ) : null}
      {parsed.extraSkippedCount > 0 ? (
        <Text testID="dictionary-extra-warning" style={[styles.dictionaryWarning, { color: theme.danger }]}>
          {copy.dictionaryExtraSkipped(parsed.extraSkippedCount)}
        </Text>
      ) : null}
      <View style={[styles.actionRow, isLargeText && styles.actionColumn]}>
        <Button
          testID="dictionary-save-button"
          kind="secondary"
          label={copy.dictionarySave}
          busy={saving}
          disabled={saving}
          wide={isLargeText}
          onPress={() => void handleSave()}
        />
      </View>
      {notice !== null ? (
        <Text
          testID="dictionary-notice"
          accessibilityLiveRegion="polite"
          accessibilityRole={noticeIsError ? "alert" : "text"}
          style={[styles.dictionaryNotice, { color: noticeIsError ? theme.danger : theme.textSecondary }]}
        >
          {notice}
        </Text>
      ) : null}
    </View>
  );
}

const styles = StyleSheet.create({
  container: {
    gap: 16,
    paddingBottom: 20,
  },
  section: {
    paddingHorizontal: 16,
    gap: 8,
  },
  sectionTitle: {
    fontSize: 13,
    fontWeight: "600",
  },
  stateBlock: {
    paddingVertical: 8,
  },
  offlineSection: {
    gap: 8,
  },
  offlineBadge: {
    paddingHorizontal: 16,
  },
  confirmBanner: {
    marginHorizontal: 16,
    padding: 12,
    borderRadius: 12,
    borderWidth: StyleSheet.hairlineWidth,
    gap: 12,
  },
  confirmText: {
    fontSize: 15,
  },
  chipWrap: {
    flexDirection: "row",
    flexWrap: "wrap",
    gap: 8,
  },
  chip: {
    minHeight: 44,
    paddingHorizontal: 14,
    paddingVertical: 10,
    borderRadius: 20,
    borderWidth: StyleSheet.hairlineWidth,
    justifyContent: "center",
  },
  chipLargeText: {
    width: "100%",
  },
  chipText: {
    fontSize: 15,
    fontWeight: "500",
  },
  transcriptInput: {
    minHeight: 112,
    padding: 12,
    borderRadius: 12,
    borderWidth: StyleSheet.hairlineWidth,
    fontSize: 16,
  },
  actionRow: {
    flexDirection: "row",
    alignItems: "center",
    gap: 10,
    flexWrap: "wrap",
  },
  actionColumn: {
    flexDirection: "column",
    alignItems: "stretch",
  },
  disabled: {
    opacity: 0.45,
  },
  dictionaryToggle: {
    minHeight: 44,
    justifyContent: "center",
    alignSelf: "flex-start",
    paddingVertical: 8,
  },
  dictionaryToggleText: {
    fontSize: 15,
    fontWeight: "600",
  },
  dictionaryPanel: {
    padding: 12,
    borderRadius: 12,
    borderWidth: StyleSheet.hairlineWidth,
    gap: 10,
  },
  dictionaryHelp: {
    fontSize: 13,
  },
  dictionaryInput: {
    minHeight: 96,
    padding: 10,
    borderRadius: 8,
    borderWidth: StyleSheet.hairlineWidth,
    fontSize: 15,
  },
  dictionaryWarning: {
    fontSize: 13,
  },
  dictionaryNotice: {
    fontSize: 13,
  },
});
