import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { StyleSheet, TextInput, useWindowDimensions, View } from "react-native";

import { Button } from "../../ui/Button";
import { EmptyState } from "../../ui/EmptyState";
import { ErrorNote } from "../../ui/ErrorNote";
import { Loading } from "../../ui/Loading";
import { SwitchRow } from "../../ui/Row";
import { Screen } from "../../ui/Screen";
import { Status } from "../../ui/Status";
import { Text } from "../../ui/Text";
import { useTheme } from "../../ui/theme/ThemeProvider";
import { LARGE_TEXT, radius, space, TOUCH } from "../../ui/tokens";
import type {
  MailSignature,
  MailSignatureUpsertRequest,
  RichTextEditorFlushResult,
  SignaturesScreenProps,
} from "./composeTypes";
import { RichTextComposer } from "./RichTextComposer";

type PaneState =
  | { readonly status: "loading" }
  | { readonly status: "unavailable"; readonly message: string }
  | { readonly status: "error"; readonly message: string }
  | { readonly status: "ready"; readonly signatures: readonly MailSignature[] };

type EditingSignature = {
  readonly id?: string;
  readonly account_id: string | null;
  readonly name: string;
  readonly body_html: string;
  readonly is_default: boolean;
};

/**
 * Mail signatures management screen: list, live sanitized preview, create/edit, and delete.
 */
export function SignaturesScreen({
  accountId = null,
  isOffline,
  api,
  sanitizeEmailHtml,
  htmlToPlainText,
  confirmDelete,
  EditorSurface,
  HtmlPreview,
  pickInlineImage,
  testID = "signatures-screen",
}: SignaturesScreenProps) {
  const { colors } = useTheme();
  const largeText = useWindowDimensions().fontScale >= LARGE_TEXT;

  const [paneState, setPaneState] = useState<PaneState>({ status: "loading" });
  const [editingSig, setEditingSig] = useState<EditingSignature | null>(null);
  const [hasPendingBodyEdit, setHasPendingBodyEdit] = useState(false);
  const [saving, setSaving] = useState(false);
  const [deletingId, setDeletingId] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);

  const mountedRef = useRef(true);
  const hasLoadedRef = useRef(false);
  const loadRequestIdRef = useRef(0);
  const savingRef = useRef(false);
  const deletingRef = useRef(false);
  const editorFlushRef = useRef<(() => Promise<RichTextEditorFlushResult>) | null>(null);
  const sanitizedHtmlCacheRef = useRef<ReadonlyMap<string, string>>(new Map());

  const loadSignatures = useCallback(async () => {
    const requestId = ++loadRequestIdRef.current;
    if (!hasLoadedRef.current) {
      setPaneState({ status: "loading" });
    }
    try {
      const response = await api.listSignatures(accountId);
      if (!mountedRef.current || requestId !== loadRequestIdRef.current) return;
      if (!response.ok) {
        if (response.unavailable) {
          setPaneState({
            status: "unavailable",
            message: response.error ?? "Signatures are currently unavailable.",
          });
        } else {
          setPaneState({
            status: "error",
            message: response.error ?? "Could not load signatures.",
          });
        }
        return;
      }
      hasLoadedRef.current = true;
      setPaneState({ status: "ready", signatures: response.signatures ?? [] });
    } catch {
      if (!mountedRef.current || requestId !== loadRequestIdRef.current) return;
      setPaneState({ status: "error", message: "Could not load signatures." });
    }
  }, [accountId, api]);

  useEffect(() => {
    mountedRef.current = true;
    void loadSignatures();
    const unsubscribe = api.subscribeSignaturesChanged?.(() => {
      void loadSignatures();
    });
    return () => {
      mountedRef.current = false;
      unsubscribe?.();
    };
  }, [api, loadSignatures]);

  const signatures = paneState.status === "ready" ? paneState.signatures : [];

  // Prune sanitized HTML cache to current signatures.
  const sanitizedBySignatureId = useMemo(() => {
    const nextCache = new Map<string, string>();
    const byId = new Map<string, string>();
    for (const sig of signatures) {
      const cached = sanitizedHtmlCacheRef.current.get(sig.body_html);
      const sanitized = cached ?? sanitizeEmailHtml(sig.body_html);
      nextCache.set(sig.body_html, sanitized);
      byId.set(sig.id, sanitized);
    }
    sanitizedHtmlCacheRef.current = nextCache;
    return byId;
  }, [sanitizeEmailHtml, signatures]);

  const editingPreviewHtml = useMemo(() => {
    if (!editingSig) return "";
    return sanitizeEmailHtml(editingSig.body_html);
  }, [editingSig, sanitizeEmailHtml]);

  const hasValidBody = useMemo(() => {
    if (!editingSig) return false;
    // Allow saving while a debounced edit is in flight (fixes Section 5 Defect #1).
    if (hasPendingBodyEdit) return true;
    return htmlToPlainText(editingPreviewHtml).trim().length > 0;
  }, [editingPreviewHtml, editingSig, hasPendingBodyEdit, htmlToPlainText]);

  const startCreate = useCallback(() => {
    // Clear stale error banner when starting a new form (fixes Section 5 Defect #5).
    setError(null);
    setHasPendingBodyEdit(false);
    setEditingSig({
      account_id: accountId,
      name: "",
      body_html: "",
      is_default: false,
    });
  }, [accountId]);

  const startEdit = useCallback((sig: MailSignature) => {
    setError(null);
    setHasPendingBodyEdit(false);
    setEditingSig({
      id: sig.id,
      account_id: sig.account_id,
      name: sig.name,
      body_html: sig.body_html,
      is_default: sig.is_default,
    });
  }, []);

  const cancelEdit = useCallback(() => {
    if (savingRef.current || saving) return;
    setEditingSig(null);
    setHasPendingBodyEdit(false);
    setError(null);
  }, [saving]);

  const saveSignature = useCallback(async () => {
    if (savingRef.current || deletingRef.current || saving || !editingSig) return;
    if (isOffline) {
      setError("You are offline. Reconnect to save signature changes.");
      return;
    }

    savingRef.current = true;
    setSaving(true);
    setError(null);
    try {
      const flushed = editorFlushRef.current ? await editorFlushRef.current() : undefined;
      if (!mountedRef.current) return;

      const rawBodyHtml = flushed ? flushed.html : editingSig.body_html;
      const trimmedName = editingSig.name.trim();
      const sanitizedHtml = sanitizeEmailHtml(rawBodyHtml);
      const plainText = htmlToPlainText(sanitizedHtml).trim();

      // Consistent non-empty trimmed name and non-empty plain-text body validation (fixes Defect #2).
      if (!trimmedName || !plainText) {
        setError("Please enter both a signature name and signature text.");
        return;
      }

      const request: MailSignatureUpsertRequest = {
        ...(editingSig.id ? { id: editingSig.id } : {}),
        account_id: editingSig.account_id ?? accountId,
        name: trimmedName,
        body_html: sanitizedHtml,
        body_text: plainText,
        is_default: editingSig.is_default,
      };
      const result = await api.upsertSignature(request);
      if (!mountedRef.current) return;
      if (!result.ok) {
        setError(result.error ?? "Could not save the signature.");
        return;
      }
      setEditingSig(null);
      setHasPendingBodyEdit(false);
      await loadSignatures();
    } catch {
      if (!mountedRef.current) return;
      setError("Could not save the signature. Please try again.");
    } finally {
      savingRef.current = false;
      if (mountedRef.current) {
        setSaving(false);
      }
    }
  }, [accountId, api, editingSig, htmlToPlainText, isOffline, loadSignatures, sanitizeEmailHtml, saving]);

  const handleDelete = useCallback(
    async (sig: MailSignature) => {
      // Double-tap guard, try/catch, and mount check (fixes Section 5 Defect #3).
      if (deletingRef.current || savingRef.current || deletingId !== null || saving) return;
      if (isOffline) {
        setError("You are offline. Reconnect to delete a signature.");
        return;
      }
      deletingRef.current = true;
      setDeletingId(sig.id);
      setError(null);
      try {
        const confirmed = await confirmDelete({
          title: `Delete "${sig.name}"?`,
          message: "This action cannot be undone.",
          confirmLabel: "Delete",
          cancelLabel: "Cancel",
          destructive: true,
        });
        if (!mountedRef.current || !confirmed) return;

        const result = await api.deleteSignature(sig.id);
        if (!mountedRef.current) return;
        if (!result.ok) {
          setError(result.error ?? "Could not delete the signature.");
          return;
        }
        if (editingSig?.id === sig.id) {
          setEditingSig(null);
          setHasPendingBodyEdit(false);
        }
        await loadSignatures();
      } catch {
        if (!mountedRef.current) return;
        setError("Could not delete the signature. Please try again.");
      } finally {
        deletingRef.current = false;
        if (mountedRef.current) {
          setDeletingId(null);
        }
      }
    },
    [api, confirmDelete, deletingId, editingSig?.id, isOffline, loadSignatures, saving],
  );

  if (paneState.status === "loading") {
    return (
      <Screen testID={testID}>
        <Loading label="Loading signatures" />
      </Screen>
    );
  }

  if (paneState.status === "unavailable" || paneState.status === "error") {
    return (
      <Screen testID={testID}>
        <ErrorNote
          message={paneState.message}
          action={{ label: "Retry", onPress: () => void loadSignatures() }}
        />
      </Screen>
    );
  }

  const canSave =
    !saving &&
    !isOffline &&
    editingSig !== null &&
    editingSig.name.trim().length > 0 &&
    hasValidBody;

  return (
    <Screen testID={testID}>
      <View style={styles.page}>
        <View style={[styles.header, largeText && styles.headerStacked]}>
          <Text variant="title" accessibilityRole="header">
            Signatures
          </Text>
          {isOffline ? <Status kind="offline" label="Offline" /> : null}
          <Button
            testID="add-signature-button"
            kind="primary"
            label="Add signature"
            wide={largeText}
            disabled={isOffline || saving || deletingId !== null}
            onPress={startCreate}
          />
        </View>

        {error ? <ErrorNote message={error} /> : null}

        {signatures.length === 0 ? (
          <EmptyState
            title="No signatures yet"
            message="Create a signature to automatically append to your outgoing mail."
            action={
              !isOffline && !editingSig
                ? { label: "Add signature", onPress: startCreate }
                : undefined
            }
          />
        ) : (
          <View style={styles.list}>
            {signatures.map((sig) => {
              const sanitized = sanitizedBySignatureId.get(sig.id) ?? "";
              const isDeletingThis = deletingId === sig.id;
              return (
                <View
                  key={sig.id}
                  testID={`signature-card-${sig.id}`}
                  style={[styles.card, { backgroundColor: colors.surface, borderColor: colors.border }]}
                >
                  <View style={[styles.cardHeader, largeText && styles.cardHeaderStacked]}>
                    <Text variant="headline" style={styles.cardTitle}>
                      {sig.name}
                    </Text>
                    {sig.is_default ? <Status kind="done" label="Default" /> : null}
                  </View>

                  <HtmlPreview
                    testID={`signature-preview-${sig.id}`}
                    html={sanitized}
                    accessibilityLabel={`Preview of ${sig.name}`}
                  />

                  <View style={[styles.cardActions, largeText && styles.cardActionsStacked]}>
                    <Button
                      testID={`edit-signature-${sig.id}`}
                      kind="secondary"
                      label="Edit"
                      wide={largeText}
                      disabled={saving || deletingId !== null}
                      onPress={() => startEdit(sig)}
                    />
                    <Button
                      testID={`delete-signature-${sig.id}`}
                      kind="destructive"
                      label="Delete"
                      wide={largeText}
                      busy={isDeletingThis}
                      disabled={isOffline || saving || (deletingId !== null && !isDeletingThis)}
                      onPress={() => void handleDelete(sig)}
                    />
                  </View>
                </View>
              );
            })}
          </View>
        )}

        {editingSig ? (
          <View
            testID="signature-editor-card"
            style={[styles.editorCard, { backgroundColor: colors.surface, borderColor: colors.border }]}
          >
            <Text variant="headline" accessibilityRole="header" style={styles.editorSection}>
              {editingSig.id ? "Edit signature" : "New signature"}
            </Text>

            <View style={styles.editorSection}>
              <Text variant="caption" color="textSecondary">
                Signature name
              </Text>
              <TextInput
                testID="signature-name-input"
                accessibilityLabel="Signature name"
                editable={!saving}
                value={editingSig.name}
                onChangeText={(name) =>
                  setEditingSig((prev) => (prev ? { ...prev, name } : prev))
                }
                placeholder="Work"
                placeholderTextColor={colors.textTertiary}
                style={[styles.nameInput, { color: colors.text, borderColor: colors.inputBorder }]}
              />
            </View>

            <RichTextComposer
              key={editingSig.id ?? "new"}
              testID="signature-rich-text-editor"
              content={editingSig.body_html}
              onChange={(body_html) => {
                setHasPendingBodyEdit(false);
                setEditingSig((prev) => (prev ? { ...prev, body_html } : prev));
              }}
              onPendingEdit={() => setHasPendingBodyEdit(true)}
              flushRef={editorFlushRef}
              editable={!saving}
              isOffline={isOffline}
              placeholder="Write your signature"
              sanitizeEmailHtml={sanitizeEmailHtml}
              EditorSurface={EditorSurface}
              pickInlineImage={pickInlineImage}
            />

            <View style={styles.editorSection}>
              <Text variant="caption" color="textSecondary">
                Preview
              </Text>
              <View style={[styles.previewBox, { borderColor: colors.border }]}>
                <HtmlPreview
                  testID="signature-live-preview"
                  html={editingPreviewHtml}
                  accessibilityLabel="Live signature preview"
                />
              </View>
            </View>

            <SwitchRow
              testID="signature-default-switch"
              title="Set as default"
              on={editingSig.is_default}
              disabled={saving}
              onChange={(is_default) =>
                setEditingSig((prev) => (prev ? { ...prev, is_default } : prev))
              }
            />

            <View style={[styles.editorActions, largeText && styles.cardActionsStacked]}>
              <Button
                testID="signature-cancel-button"
                kind="plain"
                label="Cancel"
                wide={largeText}
                disabled={saving}
                onPress={cancelEdit}
              />
              <Button
                testID="signature-save-button"
                kind="primary"
                label="Save"
                wide={largeText}
                busy={saving}
                disabled={!canSave}
                onPress={() => void saveSignature()}
              />
            </View>
          </View>
        ) : null}
      </View>
    </Screen>
  );
}

const styles = StyleSheet.create({
  page: { gap: space.l },
  header: {
    flexDirection: "row",
    alignItems: "center",
    justifyContent: "space-between",
    gap: space.m,
    paddingHorizontal: space.l,
  },
  headerStacked: { flexDirection: "column", alignItems: "stretch" },
  list: { gap: space.m, paddingHorizontal: space.l },
  card: {
    padding: space.l,
    gap: space.m,
    borderRadius: radius.card,
    borderWidth: StyleSheet.hairlineWidth,
  },
  cardHeader: { flexDirection: "row", alignItems: "center", justifyContent: "space-between", gap: space.s },
  cardHeaderStacked: { flexDirection: "column", alignItems: "flex-start" },
  cardTitle: { flexShrink: 1 },
  cardActions: { flexDirection: "row", gap: space.s },
  cardActionsStacked: { flexDirection: "column", alignItems: "stretch" },
  editorCard: {
    marginHorizontal: space.l,
    paddingVertical: space.l,
    gap: space.m,
    borderRadius: radius.card,
    borderWidth: StyleSheet.hairlineWidth,
  },
  editorSection: { paddingHorizontal: space.l, gap: space.xs },
  nameInput: {
    minHeight: TOUCH,
    paddingHorizontal: space.m,
    borderRadius: radius.control,
    borderWidth: StyleSheet.hairlineWidth,
    fontSize: 16,
  },
  previewBox: {
    padding: space.m,
    borderRadius: radius.control,
    borderWidth: StyleSheet.hairlineWidth,
    minHeight: 48,
  },
  editorActions: {
    flexDirection: "row",
    justifyContent: "flex-end",
    gap: space.s,
    paddingHorizontal: space.l,
  },
});
