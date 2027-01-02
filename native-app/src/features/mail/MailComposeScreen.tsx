import { useCallback, useRef } from "react";
import { StyleSheet, useWindowDimensions, View } from "react-native";

import { Button } from "../../ui/Button";
import { EmptyState } from "../../ui/EmptyState";
import { ErrorNote } from "../../ui/ErrorNote";
import { Loading } from "../../ui/Loading";
import { Screen } from "../../ui/Screen";
import { Status } from "../../ui/Status";
import { Text } from "../../ui/Text";
import { LARGE_TEXT, space } from "../../ui/tokens";
import type { MailComposeScreenProps, RichTextEditorFlushResult } from "./composeTypes";
import { RecipientAutocomplete } from "./RecipientAutocomplete";
import { RichTextComposer } from "./RichTextComposer";

/**
 * Mail composer screen combining recipient autocomplete and the rich-text editor
 * with synchronous draft flush boundaries.
 *
 * CHECK: Section 1 compose shell (subject, from-address, reply/forward builder, send button)
 * and Section 2 full draft lifecycle (auto-save, load, delete, conflict resolution) are
 * marked NOT SHOWN in the contract, so this screen stays strictly within the shown contract.
 */
export function MailComposeScreen({
  status,
  errorMessage,
  onRetry,
  emptyAction,
  isOffline,
  accountId,
  recipientsValue,
  onRecipientsChange,
  onRecipientsPendingChange,
  bodyHtml,
  onBodyHtmlChange,
  onPendingEdit,
  flushRef,
  onFlushDraft,
  hasUnsavedEdits = false,
  autoFocusBody = false,
  mobile = true,
  parseRecipients,
  searchApi,
  EditorSurface,
  pickInlineImage,
  testID = "mail-compose-screen",
}: MailComposeScreenProps) {
  const largeText = useWindowDimensions().fontScale >= LARGE_TEXT;
  const internalFlushRef = useRef<(() => RichTextEditorFlushResult) | null>(null);
  const activeFlushRef = flushRef ?? internalFlushRef;

  const handleFlushDraft = useCallback(() => {
    const flushed = activeFlushRef.current?.() ?? { html: bodyHtml, hadPendingEdit: false };
    onFlushDraft?.(flushed);
  }, [activeFlushRef, bodyHtml, onFlushDraft]);

  if (status === "loading") {
    return (
      <Screen testID={testID}>
        <Loading label="Loading mail composer" />
      </Screen>
    );
  }

  if (status === "error") {
    return (
      <Screen testID={testID}>
        <ErrorNote
          message={errorMessage ?? "Could not load the composer. Please try again."}
          action={onRetry ? { label: "Try again", onPress: onRetry } : undefined}
        />
      </Screen>
    );
  }

  if (status === "empty") {
    return (
      <Screen testID={testID}>
        <EmptyState
          title="No mail account selected"
          message="Choose or connect an account before composing a message."
          action={emptyAction}
        />
      </Screen>
    );
  }

  return (
    <Screen testID={testID}>
      <View style={styles.page}>
        {isOffline ? (
          <View style={[styles.banner, largeText && styles.bannerStacked]}>
            <Status kind="offline" label="Offline" />
            <Text variant="secondary" color="textSecondary" style={styles.bannerText}>
              You can keep editing locally. Contact search will resume when you reconnect.
            </Text>
          </View>
        ) : null}

        <RecipientAutocomplete
          testID="compose-recipients"
          accountId={accountId}
          label="To"
          value={recipientsValue}
          onChange={onRecipientsChange}
          onPendingChange={onRecipientsPendingChange}
          parseRecipients={parseRecipients}
          searchApi={searchApi}
          isOffline={isOffline}
        />

        <RichTextComposer
          testID="compose-editor"
          content={bodyHtml}
          onChange={onBodyHtmlChange}
          onPendingEdit={onPendingEdit}
          flushRef={activeFlushRef}
          autoFocus={autoFocusBody}
          mobile={mobile}
          isOffline={isOffline}
          EditorSurface={EditorSurface}
          pickInlineImage={pickInlineImage}
        />

        {onFlushDraft ? (
          <View style={styles.actions}>
            <Button
              testID="compose-flush-draft"
              kind="secondary"
              wide
              label={hasUnsavedEdits ? "Save draft changes" : "Save draft"}
              onPress={handleFlushDraft}
            />
          </View>
        ) : null}
      </View>
    </Screen>
  );
}

const styles = StyleSheet.create({
  page: { gap: space.l },
  banner: {
    flexDirection: "row",
    alignItems: "center",
    gap: space.m,
    paddingHorizontal: space.l,
  },
  bannerStacked: { flexDirection: "column", alignItems: "flex-start" },
  bannerText: { flex: 1 },
  actions: { paddingHorizontal: space.l },
});
