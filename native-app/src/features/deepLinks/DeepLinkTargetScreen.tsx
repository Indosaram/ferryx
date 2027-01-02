import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { StyleSheet, View } from "react-native";

import { Button } from "../../ui/Button";
import { EmptyState } from "../../ui/EmptyState";
import { ErrorNote } from "../../ui/ErrorNote";
import { List } from "../../ui/List";
import { Loading } from "../../ui/Loading";
import { QuestionCard } from "../../ui/QuestionCard";
import { Row, RowGroup } from "../../ui/Row";
import { Screen } from "../../ui/Screen";
import {
  classifyMarkdownHref,
  useDecisionDeepLink,
  useFocusedDecision,
  withFocusedRowFirst,
} from "./deepLinkLogic";
import type {
  DeepLinkCardItem,
  DeepLinkTargetScreenProps,
  MarkdownLinkItem,
} from "./types";

export function DeepLinkTargetScreen({
  panel,
  appOrigin,
  status,
  errorMessage,
  slowLoadingMessage,
  online,
  armed,
  cards,
  markdownLinks,
  refreshing = false,
  deps,
  markdownActions,
  onRefresh,
  onRetry,
  onOpenCard,
  onAnswerQuestion,
  onNavigatePanel,
  onFocusExpired,
  onBridgeError,
}: DeepLinkTargetScreenProps) {
  const [expiredNotice, setExpiredNotice] = useState<string | null>(null);
  const [highlightedSessionRef, setHighlightedSessionRef] = useState<string | null>(null);
  const renderedRefs = useRef<Set<string>>(new Set());

  const handleLink = useCallback(
    (next: Parameters<NonNullable<DeepLinkTargetScreenProps["onNavigatePanel"]>>[0]) => {
      setExpiredNotice(null);
      if (next.panel !== panel) {
        setHighlightedSessionRef(null);
        onNavigatePanel?.(next);
      }
    },
    [panel, onNavigatePanel],
  );

  const handleExpire = useCallback(
    (expired: Parameters<NonNullable<DeepLinkTargetScreenProps["onFocusExpired"]>>[0]) => {
      setExpiredNotice("The linked session could not be found before the link expired.");
      onFocusExpired?.(expired);
    },
    [onFocusExpired],
  );

  const { focus, acknowledge } = useDecisionDeepLink({
    origin: appOrigin,
    armed: armed && online,
    deps,
    onLink: handleLink,
    onExpire: handleExpire,
    onBridgeError,
  });

  useEffect(() => {
    if (focus !== null && focus.panel !== panel) {
      acknowledge(focus.seq);
    }
  }, [focus, panel, acknowledge]);

  const cardRefs = useMemo(() => cards.map((card) => card.sessionRef), [cards]);

  const { targetSessionRef, done } = useFocusedDecision({
    focus,
    panel,
    cardRefs,
    acknowledge,
  });

  const displayFocusedRef =
    targetSessionRef ??
    (highlightedSessionRef !== null && cardRefs.includes(highlightedSessionRef)
      ? highlightedSessionRef
      : null);

  const orderedCards = useMemo(
    () => withFocusedRowFirst(cards, displayFocusedRef),
    [cards, displayFocusedRef],
  );

  useEffect(() => {
    const present = new Set(cardRefs);
    for (const ref of renderedRefs.current) {
      if (!present.has(ref)) {
        renderedRefs.current.delete(ref);
      }
    }
  }, [cardRefs]);

  useEffect(() => {
    if (targetSessionRef === null) return;
    if (renderedRefs.current.has(targetSessionRef) && done(renderedRefs.current)) {
      setHighlightedSessionRef(targetSessionRef);
    }
  }, [targetSessionRef, done]);

  const markRendered = useCallback(
    (sessionRef: string) => {
      renderedRefs.current.add(sessionRef);
      if (targetSessionRef === sessionRef && done(renderedRefs.current)) {
        setHighlightedSessionRef(sessionRef);
      }
    },
    [targetSessionRef, done],
  );

  if (status === "loading" && cards.length === 0) {
    return (
      <Screen testID="deep-link-screen-loading">
        <Loading
          label={panel === "decision" ? "Loading decisions" : "Loading sessions"}
          slow={
            slowLoadingMessage
              ? { message: slowLoadingMessage, onRetry }
              : undefined
          }
        />
      </Screen>
    );
  }

  if (status === "error" && cards.length === 0) {
    return (
      <Screen testID="deep-link-screen-error">
        <View style={styles.section}>
          <ErrorNote
            message={errorMessage ?? "Unable to load linked items."}
            action={{ label: "Try again", onPress: onRetry }}
          />
        </View>
      </Screen>
    );
  }

  const header = (
    <View style={styles.header}>
      {!online ? (
        <ErrorNote
          message="You are offline. Deep-link focus is paused until connection returns."
          action={{ label: "Retry", onPress: onRetry }}
        />
      ) : null}
      {online && !armed ? (
        <ErrorNote message="Sign in to open linked sessions." />
      ) : null}
      {status === "error" ? (
        <ErrorNote
          message={errorMessage || "Unable to load linked items."}
          action={{ label: "Try again", onPress: onRetry }}
        />
      ) : null}
      {expiredNotice ? (
        <ErrorNote
          message={expiredNotice}
          action={{ label: "Dismiss", onPress: () => setExpiredNotice(null) }}
        />
      ) : null}
      {markdownLinks.length > 0 ? (
        <MarkdownLinksSection
          links={markdownLinks}
          actions={markdownActions}
          online={online}
        />
      ) : null}
    </View>
  );

  return (
    <List<DeepLinkCardItem>
      testID="deep-link-list"
      data={orderedCards}
      keyOf={(item) => item.sessionRef}
      estimatedItemSize={88}
      header={header}
      onRefresh={onRefresh}
      refreshing={refreshing}
      empty={
        <EmptyState
          title={panel === "decision" ? "No pending decisions" : "No active sessions"}
          message={
            online
              ? "Notifications and links will appear here when ready."
              : "Reconnect to check for updates."
          }
          action={{ label: "Refresh", onPress: onRetry }}
        />
      }
      renderItem={(item) => {
        const isFocused = item.sessionRef === displayFocusedRef;
        return (
          <View
            testID={`session-card-${item.sessionRef}`}
            onLayout={() => markRendered(item.sessionRef)}
            style={styles.cardWrap}
          >
            {item.question && onAnswerQuestion ? (
              <QuestionCard
                question={item.question.prompt}
                from={item.projectName ?? item.title}
                detail={item.detail}
                choices={item.question.choices}
                recommended={item.question.recommended}
                answer={item.question.answer}
                onAnswer={(choice) => onAnswerQuestion(item.sessionRef, choice)}
              />
            ) : (
              <Row
                testID={`session-row-${item.sessionRef}`}
                overline={item.projectName}
                title={item.title}
                detail={item.detail}
                selected={isFocused ? true : undefined}
                status={{ kind: item.statusKind, label: item.statusLabel }}
                opens
                onPress={() => onOpenCard(item.sessionRef)}
              />
            )}
          </View>
        );
      }}
    />
  );
}

function MarkdownLinksSection({
  links,
  actions,
  online,
}: {
  readonly links: readonly MarkdownLinkItem[];
  readonly actions?: DeepLinkTargetScreenProps["markdownActions"];
  readonly online: boolean;
}) {
  return (
    <RowGroup title="Links">
      {links.map((item) => {
        const classified = classifyMarkdownHref(item.href);

        if (classified.kind === "file") {
          const { path, line } = classified.target;
          const canOpen = Boolean(actions?.onOpenFile);
          const displayTitle = item.label ?? path;
          const lineDetail = line !== undefined ? `Line ${line}` : undefined;
          // CHECK: Contract defect noted that `MarkdownFileLink` remained an active focusable
          // button when `onOpenFile` was undefined. Passing `disabled={!canOpen}` disables it cleanly.
          return (
            <Row
              key={item.id}
              testID={`markdown-file-link-${item.id}`}
              title={displayTitle}
              detail={lineDetail}
              value={path !== displayTitle ? path : undefined}
              disabled={!canOpen}
              opens={canOpen}
              onPress={
                canOpen
                  ? () => actions?.onOpenFile?.(path, line)
                  : undefined
              }
            />
          );
        }

        if (classified.kind === "external") {
          const canOpen = online && Boolean(actions?.onOpenExternal);
          return (
            <Row
              key={item.id}
              testID={`markdown-external-link-${item.id}`}
              title={item.label ?? classified.url}
              detail={online ? classified.url : "Offline — cannot open external link"}
              disabled={!canOpen}
              opens={canOpen}
              onPress={
                canOpen
                  ? () => actions?.onOpenExternal?.(classified.url)
                  : undefined
              }
            />
          );
        }

        return (
          <Row
            key={item.id}
            testID={`markdown-blocked-link-${item.id}`}
            title={item.label ?? "Unsupported link"}
            detail="Blocked unsafe or unsupported link"
            icon="error"
            disabled
          />
        );
      })}
    </RowGroup>
  );
}

const styles = StyleSheet.create({
  section: { paddingVertical: 16 },
  header: { gap: 12, paddingTop: 12, paddingBottom: 8 },
  cardWrap: { paddingVertical: 4 },
});
