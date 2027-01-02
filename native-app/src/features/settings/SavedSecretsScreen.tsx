import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { Platform, StyleSheet, Text, TextInput, useWindowDimensions, View } from "react-native";

import { Button, IconButton } from "../../ui/Button";
import { EmptyState } from "../../ui/EmptyState";
import { ErrorNote } from "../../ui/ErrorNote";
import { Loading } from "../../ui/Loading";
import { RowGroup } from "../../ui/Row";
import { Screen } from "../../ui/Screen";
import { Status } from "../../ui/Status";
import {
  DEFAULT_SURFACE_COLORS,
  LARGE_TEXT_SCALE,
  type NativeSecretErrorCode,
  type SavedSecretsScreenProps,
  type SavedSecretsStrings,
} from "./types";

export const SECRET_NAME_PATTERN = /^[A-Za-z0-9_.-]{1,200}$/;

const DEFAULT_STRINGS: SavedSecretsStrings = {
  heading: "Saved secrets",
  nonNativeNotice:
    "Saving secrets behind Face ID or fingerprint needs the Ferryx mobile app (com.ferryx.mobile). In this browser you can still answer a secret request once by hand; it is never stored here.",
  helperCopy:
    "Agents can ask for these by name. Each share needs Face ID or your fingerprint and is sealed to the asking machine. Values are never shown again.",
  loadingLabel: "Loading saved secrets",
  emptyTitle: "No secrets saved on this device.",
  offlineStatus: "Offline",
  offlineHint: "Saved secrets stay on this device and can still be managed offline.",
  nameLabel: "Secret name",
  namePlaceholder: "Name, e.g. GITHUB_TOKEN",
  valueLabel: "Secret value",
  valuePlaceholder: "Value",
  saveButton: "Save with Face ID / Biometrics",
  deleteLabel: (name) => `Delete ${name}`,
  confirmDeleteTitle: (name) => `Delete "${name}" from this device?`,
  confirmDeleteAction: "Delete",
  cancelAction: "Cancel",
  retryAction: "Try again",
  errors: {
    USER_CANCELLED: "Cancelled.",
    BIOMETRIC_UNAVAILABLE: "Set up Face ID or fingerprint unlock on this device first.",
    BIOMETRY_LOCKED: "Biometrics are locked. Unlock the device with its passcode, then try again.",
    INVALID_SECRET_NAME: "Use letters, digits, '_', '.' or '-' for the name.",
    INVALID_SECRET_VALUE: "The value is empty or too long.",
    SECRET_NOT_FOUND: "That secret is no longer saved.",
    SECRET_STORE_FAILED: "The secret store failed.",
  },
};

type ErrorState = { readonly code: NativeSecretErrorCode; readonly message: string } | null;

const KNOWN_CODES: ReadonlySet<string> = new Set<NativeSecretErrorCode>([
  "USER_CANCELLED",
  "BIOMETRIC_UNAVAILABLE",
  "BIOMETRY_LOCKED",
  "INVALID_SECRET_NAME",
  "INVALID_SECRET_VALUE",
  "SECRET_NOT_FOUND",
  "SECRET_STORE_FAILED",
]);

function mapSecretError(error: unknown, errors: SavedSecretsStrings["errors"]): { code: NativeSecretErrorCode; message: string } {
  if (typeof error === "object" && error !== null && "code" in error) {
    const rawCode = (error as { code?: unknown }).code;
    if (typeof rawCode === "string" && KNOWN_CODES.has(rawCode)) {
      const code = rawCode as NativeSecretErrorCode;
      return { code, message: errors[code] };
    }
  }
  return { code: "SECRET_STORE_FAILED", message: errors.SECRET_STORE_FAILED };
}

/**
 * Saved Secrets Settings screen backed by local biometric Keychain / Keystore.
 * Fixes contract defects: initial loading state, validates before wiping secret value,
 * keeps busy through refresh, delete confirmation, unmount guard, synchronous double-tap
 * guard, clears error on edit, and i18n-ready strings.
 */
export function SavedSecretsScreen({
  isNativeCompanion = true,
  offline = false,
  store,
  haptic,
  deleteIcon = "close",
  strings: stringOverrides,
  colors = DEFAULT_SURFACE_COLORS,
}: SavedSecretsScreenProps) {
  const { fontScale } = useWindowDimensions();
  const isLargeText = fontScale >= LARGE_TEXT_SCALE;

  const copy: SavedSecretsStrings = useMemo(
    () => ({
      ...DEFAULT_STRINGS,
      ...stringOverrides,
      errors: {
        ...DEFAULT_STRINGS.errors,
        ...stringOverrides?.errors,
      },
    }),
    [stringOverrides],
  );

  const [names, setNames] = useState<readonly string[]>([]);
  const [initialLoading, setInitialLoading] = useState<boolean>(isNativeCompanion);
  const [busy, setBusy] = useState<boolean>(false);
  const [error, setError] = useState<ErrorState>(null);
  const [draftName, setDraftName] = useState<string>("");
  const [hasValue, setHasValue] = useState<boolean>(false);
  const [pendingDelete, setPendingDelete] = useState<string | null>(null);

  // Secret value stays out of React state; only boolean `hasValue` is tracked in state.
  const valueTextRef = useRef<string>("");
  const valueInputRef = useRef<TextInput>(null);
  const inFlightRef = useRef<boolean>(false);
  const mountedRef = useRef<boolean>(true);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      valueTextRef.current = "";
    };
  }, []);

  const wipeValue = useCallback(() => {
    valueTextRef.current = "";
    valueInputRef.current?.clear();
    setHasValue(false);
  }, []);

  const refresh = useCallback(async () => {
    try {
      const listed = await store.listNames();
      if (!mountedRef.current) return;
      setNames(listed);
      setError(null);
    } catch (err: unknown) {
      if (!mountedRef.current) return;
      setError(mapSecretError(err, copy.errors));
    } finally {
      if (mountedRef.current) {
        setInitialLoading(false);
      }
    }
  }, [store, copy.errors]);

  useEffect(() => {
    if (!isNativeCompanion) {
      setInitialLoading(false);
      return;
    }
    setInitialLoading(true);
    void refresh();
  }, [isNativeCompanion, refresh]);

  const handleSave = async () => {
    if (inFlightRef.current) return;
    const trimmedName = draftName.trim();
    const secretValue = valueTextRef.current;

    if (!SECRET_NAME_PATTERN.test(trimmedName)) {
      haptic?.("error");
      setError({ code: "INVALID_SECRET_NAME", message: copy.errors.INVALID_SECRET_NAME });
      return;
    }
    if (secretValue.length === 0) {
      haptic?.("error");
      setError({ code: "INVALID_SECRET_VALUE", message: copy.errors.INVALID_SECRET_VALUE });
      return;
    }

    inFlightRef.current = true;
    setBusy(true);
    setError(null);
    try {
      await store.save(trimmedName, secretValue);
      if (!mountedRef.current) return;
      // Only wipe secret value after save succeeds so typos or USER_CANCELLED do not force retyping.
      wipeValue();
      setDraftName("");
      haptic?.("success");
      await refresh();
    } catch (err: unknown) {
      if (!mountedRef.current) return;
      haptic?.("error");
      setError(mapSecretError(err, copy.errors));
    } finally {
      inFlightRef.current = false;
      if (mountedRef.current) {
        setBusy(false);
      }
    }
  };

  const handleConfirmDelete = async (name: string) => {
    if (inFlightRef.current) return;
    inFlightRef.current = true;
    setBusy(true);
    setError(null);
    try {
      await store.remove(name);
      if (!mountedRef.current) return;
      setPendingDelete(null);
      haptic?.("commit");
      await refresh();
    } catch (err: unknown) {
      if (!mountedRef.current) return;
      haptic?.("error");
      setError(mapSecretError(err, copy.errors));
    } finally {
      inFlightRef.current = false;
      if (mountedRef.current) {
        setBusy(false);
      }
    }
  };

  // CHECK: In a native Expo build, non-native state only applies if this screen is also rendered on web.
  if (!isNativeCompanion) {
    return (
      <Screen testID="mobile-secrets-screen">
        <View style={styles.section}>
          <Text accessibilityRole="header" style={[styles.heading, { color: colors.text }]}>
            {copy.heading}
          </Text>
          <Text testID="mobile-secrets-capability" style={[styles.helper, { color: colors.textSecondary }]}>
            {copy.nonNativeNotice}
          </Text>
        </View>
      </Screen>
    );
  }

  return (
    <Screen testID="mobile-secrets-screen">
      <View style={styles.page}>
        <View style={styles.section}>
          <Text accessibilityRole="header" style={[styles.heading, { color: colors.text }]}>
            {copy.heading}
          </Text>
          <Text style={[styles.helper, { color: colors.textSecondary }]}>{copy.helperCopy}</Text>
          {offline ? (
            <View testID="mobile-secrets-offline" style={styles.offlineBanner}>
              <Status kind="offline" label={copy.offlineStatus} />
              <Text style={[styles.offlineText, { color: colors.textSecondary }]}>{copy.offlineHint}</Text>
            </View>
          ) : null}
        </View>

        {error ? (
          <View testID="mobile-secrets-error" accessibilityLabel={`${error.code}: ${error.message}`}>
            <ErrorNote
              message={error.message}
              action={initialLoading ? undefined : { label: copy.retryAction, onPress: () => void refresh() }}
            />
          </View>
        ) : null}

        {initialLoading ? (
          <Loading label={copy.loadingLabel} />
        ) : names.length === 0 ? (
          <View testID="mobile-secrets-empty">
            <EmptyState title={copy.emptyTitle} />
          </View>
        ) : (
          <RowGroup>
            {names.map((name) => {
              const confirming = pendingDelete === name;
              return (
                <View key={name} style={styles.secretRowWrap}>
                  <View style={[styles.secretRow, isLargeText && styles.secretRowStacked]}>
                    <Text
                      numberOfLines={isLargeText ? undefined : 1}
                      ellipsizeMode="tail"
                      style={[styles.secretName, { color: colors.text }]}
                    >
                      {name}
                    </Text>
                    <IconButton
                      testID={`delete-secret-${name}`}
                      icon={deleteIcon}
                      label={copy.deleteLabel(name)}
                      color="danger"
                      disabled={busy}
                      onPress={() => {
                        setError(null);
                        setPendingDelete(confirming ? null : name);
                      }}
                    />
                  </View>
                  {confirming ? (
                    <View
                      testID={`confirm-delete-${name}`}
                      style={[styles.confirmBox, { borderTopColor: colors.border }]}
                    >
                      <Text style={[styles.confirmText, { color: colors.text }]}>
                        {copy.confirmDeleteTitle(name)}
                      </Text>
                      <View style={[styles.confirmActions, isLargeText && styles.confirmActionsStacked]}>
                        <Button
                          testID={`confirm-delete-yes-${name}`}
                          kind="destructive"
                          label={copy.confirmDeleteAction}
                          busy={busy}
                          disabled={busy}
                          wide={isLargeText}
                          onPress={() => void handleConfirmDelete(name)}
                        />
                        <Button
                          testID={`confirm-delete-cancel-${name}`}
                          kind="secondary"
                          label={copy.cancelAction}
                          disabled={busy}
                          wide={isLargeText}
                          onPress={() => setPendingDelete(null)}
                        />
                      </View>
                    </View>
                  ) : null}
                </View>
              );
            })}
          </RowGroup>
        )}

        <View style={styles.form}>
          <TextInput
            testID="secret-name-input"
            accessibilityLabel={copy.nameLabel}
            placeholder={copy.namePlaceholder}
            placeholderTextColor={colors.textSecondary}
            value={draftName}
            onChangeText={(text) => {
              setDraftName(text);
              if (error) setError(null);
            }}
            editable={!busy}
            autoCapitalize="none"
            autoCorrect={false}
            spellCheck={false}
            autoComplete="off"
            style={[styles.input, { color: colors.text, borderColor: colors.inputBorder, backgroundColor: colors.surface }]}
          />
          <TextInput
            ref={valueInputRef}
            testID="secret-value-input"
            accessibilityLabel={copy.valueLabel}
            placeholder={copy.valuePlaceholder}
            placeholderTextColor={colors.textSecondary}
            secureTextEntry
            editable={!busy}
            autoCapitalize="none"
            autoCorrect={false}
            spellCheck={false}
            autoComplete="off"
            onChangeText={(text) => {
              valueTextRef.current = text;
              setHasValue(text.length > 0);
              if (error) setError(null);
            }}
            style={[styles.input, { color: colors.text, borderColor: colors.inputBorder, backgroundColor: colors.surface }]}
          />
          <Button
            testID="save-secret-button"
            kind="primary"
            wide
            label={copy.saveButton}
            busy={busy}
            disabled={busy || draftName.trim() === "" || !hasValue}
            onPress={() => void handleSave()}
          />
        </View>
      </View>
    </Screen>
  );
}

const styles = StyleSheet.create({
  page: { gap: 16 },
  section: { paddingHorizontal: 16, gap: 8 },
  heading: { fontSize: 22, fontWeight: "700" },
  helper: { fontSize: 15, lineHeight: 21 },
  offlineBanner: { gap: 4, paddingTop: 4 },
  offlineText: { fontSize: 14 },
  secretRowWrap: { width: "100%" },
  secretRow: {
    minHeight: 48,
    paddingLeft: 16,
    paddingRight: 8,
    paddingVertical: 8,
    flexDirection: "row",
    alignItems: "center",
    justifyContent: "space-between",
    gap: 12,
  },
  secretRowStacked: { flexDirection: "column", alignItems: "flex-start" },
  secretName: {
    flex: 1,
    fontSize: 15,
    fontFamily: Platform.OS === "ios" ? "Menlo" : "monospace",
  },
  confirmBox: {
    paddingHorizontal: 16,
    paddingVertical: 12,
    borderTopWidth: StyleSheet.hairlineWidth,
    gap: 10,
  },
  confirmText: { fontSize: 15 },
  confirmActions: { flexDirection: "row", gap: 8 },
  confirmActionsStacked: { flexDirection: "column" },
  form: { paddingHorizontal: 16, gap: 12 },
  input: {
    minHeight: 48,
    paddingHorizontal: 14,
    paddingVertical: 12,
    borderRadius: 10,
    borderWidth: StyleSheet.hairlineWidth,
    fontSize: 16,
  },
});
