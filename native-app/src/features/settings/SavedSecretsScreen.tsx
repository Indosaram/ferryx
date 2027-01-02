import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { StyleSheet, useWindowDimensions, View } from "react-native";

import { Button, IconButton } from "../../ui/Button";
import { EmptyState } from "../../ui/EmptyState";
import { ErrorNote } from "../../ui/ErrorNote";
import { haptic as defaultHaptic } from "../../ui/haptics";
import { Loading } from "../../ui/Loading";
import { RowGroup } from "../../ui/Row";
import { Screen } from "../../ui/Screen";
import { Status } from "../../ui/Status";
import { Text } from "../../ui/Text";
import { TextField } from "../../ui/TextField";
import { useTheme } from "../../ui/theme/ThemeProvider";
import { LARGE_TEXT, space } from "../../ui/tokens";
import type {
  NativeSecretErrorCode,
  SavedSecretsScreenProps,
  SavedSecretsStrings,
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

type RetryAction = "refresh" | "save" | { readonly kind: "delete"; readonly name: string };
type ErrorState = {
  readonly code: NativeSecretErrorCode;
  readonly message: string;
  readonly retry?: RetryAction;
} | null;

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

export function SavedSecretsScreen({
  isNativeCompanion = true,
  offline = false,
  store,
  haptic = defaultHaptic,
  deleteIcon = "delete",
  strings: stringOverrides,
}: SavedSecretsScreenProps) {
  const { colors } = useTheme();
  const { fontScale } = useWindowDimensions();
  const isLargeText = fontScale >= LARGE_TEXT;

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
  const [valueResetKey, setValueResetKey] = useState<number>(0);
  const [pendingDelete, setPendingDelete] = useState<string | null>(null);

  // Secret value stays out of React state; only boolean `hasValue` and a remount key are tracked in state.
  const valueTextRef = useRef<string>("");
  const inFlightRef = useRef<boolean>(false);
  const mountedRef = useRef<boolean>(true);
  const listRequestIdRef = useRef<number>(0);

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      listRequestIdRef.current += 1;
      valueTextRef.current = "";
    };
  }, []);

  const wipeValue = useCallback(() => {
    valueTextRef.current = "";
    setHasValue(false);
    setValueResetKey((current) => current + 1);
  }, []);

  const refresh = useCallback(async () => {
    const requestId = ++listRequestIdRef.current;
    try {
      const listed = await store.listNames();
      if (!mountedRef.current || listRequestIdRef.current !== requestId) return;
      setNames(listed);
      setError(null);
    } catch (err: unknown) {
      if (!mountedRef.current || listRequestIdRef.current !== requestId) return;
      setError({ ...mapSecretError(err, copy.errors), retry: "refresh" });
    } finally {
      if (mountedRef.current && listRequestIdRef.current === requestId) {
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
    if (inFlightRef.current || initialLoading) return;
    const trimmedName = draftName.trim();
    const secretValue = valueTextRef.current;

    if (!SECRET_NAME_PATTERN.test(trimmedName)) {
      haptic("error");
      setError({ code: "INVALID_SECRET_NAME", message: copy.errors.INVALID_SECRET_NAME });
      return;
    }
    if (secretValue.length === 0) {
      haptic("error");
      setError({ code: "INVALID_SECRET_VALUE", message: copy.errors.INVALID_SECRET_VALUE });
      return;
    }

    inFlightRef.current = true;
    setBusy(true);
    setError(null);
    try {
      await store.save(trimmedName, secretValue);
      if (!mountedRef.current) return;
      wipeValue();
      setDraftName("");
      haptic("success");
      await refresh();
    } catch (err: unknown) {
      if (!mountedRef.current) return;
      haptic("error");
      setError({ ...mapSecretError(err, copy.errors), retry: "save" });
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
      haptic("commit");
      await refresh();
    } catch (err: unknown) {
      if (!mountedRef.current) return;
      haptic("error");
      setError({ ...mapSecretError(err, copy.errors), retry: { kind: "delete", name } });
    } finally {
      inFlightRef.current = false;
      if (mountedRef.current) {
        setBusy(false);
      }
    }
  };

  if (!isNativeCompanion) {
    return (
      <Screen testID="mobile-secrets-screen">
        <View style={styles.section}>
          <Text variant="title" accessibilityRole="header">
            {copy.heading}
          </Text>
          <Text testID="mobile-secrets-capability" variant="secondary" color="textSecondary">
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
          <Text variant="title" accessibilityRole="header">
            {copy.heading}
          </Text>
          <Text variant="secondary" color="textSecondary">
            {copy.helperCopy}
          </Text>
          {offline ? (
            <View testID="mobile-secrets-offline" style={styles.offlineBanner}>
              <Status kind="offline" label={copy.offlineStatus} />
              <Text variant="caption" color="textSecondary">
                {copy.offlineHint}
              </Text>
            </View>
          ) : null}
        </View>

        {error ? (
          <View testID="mobile-secrets-error">
            <ErrorNote
              message={error.message}
              action={
                initialLoading || !error.retry
                  ? undefined
                  : {
                      label: copy.retryAction,
                      onPress: () => {
                        if (error.retry === "refresh") {
                          void refresh();
                        } else if (error.retry === "save") {
                          void handleSave();
                        } else if (error.retry) {
                          void handleConfirmDelete(error.retry.name);
                        }
                      },
                    }
              }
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
                      variant="mono"
                      numberOfLines={isLargeText ? undefined : 1}
                      ellipsizeMode="tail"
                      style={styles.secretName}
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
                      <Text variant="secondary">{copy.confirmDeleteTitle(name)}</Text>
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
          <TextField
            testID="secret-name-input"
            label={copy.nameLabel}
            placeholder={copy.namePlaceholder}
            value={draftName}
            onChangeText={(text) => {
              setDraftName(text);
              if (error) setError(null);
            }}
            disabled={busy || initialLoading}
            code
            autoCapitalize="none"
            autoCorrect={false}
            spellCheck={false}
            autoComplete="off"
          />
          <TextField
            key={valueResetKey}
            testID="secret-value-input"
            label={copy.valueLabel}
            placeholder={copy.valuePlaceholder}
            secureTextEntry
            disabled={busy || initialLoading}
            autoCapitalize="none"
            autoCorrect={false}
            spellCheck={false}
            autoComplete="off"
            onChangeText={(text) => {
              valueTextRef.current = text;
              setHasValue(text.length > 0);
              if (error) setError(null);
            }}
          />
          <View style={styles.saveWrap}>
            <Button
              testID="save-secret-button"
              kind="primary"
              wide
              label={copy.saveButton}
              busy={busy}
              disabled={busy || initialLoading || draftName.trim() === "" || !hasValue}
              onPress={() => void handleSave()}
            />
          </View>
        </View>
      </View>
    </Screen>
  );
}

const styles = StyleSheet.create({
  page: { gap: space.l },
  section: { paddingHorizontal: space.l, gap: space.s },
  offlineBanner: { gap: space.xs, paddingTop: space.xs },
  secretRowWrap: { width: "100%" },
  secretRow: {
    minHeight: 48,
    paddingLeft: space.l,
    paddingRight: space.s,
    paddingVertical: space.s,
    flexDirection: "row",
    alignItems: "center",
    justifyContent: "space-between",
    gap: space.m,
  },
  secretRowStacked: { flexDirection: "column", alignItems: "flex-start" },
  secretName: { flex: 1 },
  confirmBox: {
    paddingHorizontal: space.l,
    paddingVertical: space.m,
    borderTopWidth: StyleSheet.hairlineWidth,
    gap: space.m - 2,
  },
  confirmActions: { flexDirection: "row", gap: space.s },
  confirmActionsStacked: { flexDirection: "column" },
  form: { gap: space.m },
  saveWrap: { paddingHorizontal: space.l },
});
