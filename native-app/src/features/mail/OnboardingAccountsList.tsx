import { useCallback, useRef, useState } from "react";
import { StyleSheet, useWindowDimensions, View } from "react-native";

import { IconButton } from "../../ui/Button";
import { ErrorNote } from "../../ui/ErrorNote";
import { Icon } from "../../ui/Icon";
import { RowGroup } from "../../ui/Row";
import { Status } from "../../ui/Status";
import { Text } from "../../ui/Text";
import { LARGE_TEXT, space } from "../../ui/tokens";
import type { OnboardingAccount, OnboardingAccountsListProps } from "./types";

/**
 * Connected accounts list used during mail onboarding.
 * Returns `null` when `accounts.length === 0` per contract.
 */
export function OnboardingAccountsList({
  accounts,
  busy = false,
  offline = false,
  error,
  onDeleteAccount,
  deleteIcon = "close",
  testID = "onboarding-accounts-list",
}: OnboardingAccountsListProps) {
  const largeText = useWindowDimensions().fontScale >= LARGE_TEXT;
  const deletingRef = useRef<Set<string>>(new Set());
  const [deletingIds, setDeletingIds] = useState<ReadonlySet<string>>(() => new Set());

  const handleDelete = useCallback(
    async (account: OnboardingAccount) => {
      if (busy || offline || deletingRef.current.has(account.id)) return;
      deletingRef.current.add(account.id);
      setDeletingIds(new Set(deletingRef.current));
      try {
        await onDeleteAccount(account);
      } finally {
        deletingRef.current.delete(account.id);
        setDeletingIds(new Set(deletingRef.current));
      }
    },
    [busy, offline, onDeleteAccount],
  );

  if (accounts.length === 0) {
    return null;
  }

  return (
    <View testID={testID} style={styles.container}>
      {offline ? (
        <View testID={`${testID}-offline`} style={styles.banner}>
          <Status kind="offline" label="Offline: account changes unavailable." />
        </View>
      ) : null}
      {error ? <ErrorNote message={error} /> : null}
      <RowGroup title="Connected accounts">
        {accounts.map((account) => {
          const isDisabled = busy || offline || deletingIds.has(account.id);
          return (
            <View
              key={account.id}
              testID={`onboarding-account-${account.id}`}
              style={[styles.row, largeText && styles.rowStacked]}
            >
              <View style={styles.identity}>
                <Icon name="check" size={20} color="success" label="Connected" />
                <Text numberOfLines={largeText ? 2 : 1} style={styles.email}>
                  {account.email}
                </Text>
              </View>
              {/* CHECK: Contract uses a trash icon; falling back to confirmed `close` icon unless `deleteIcon` is provided. */}
              <IconButton
                testID={`onboarding-delete-${account.id}`}
                icon={deleteIcon}
                label={`Remove ${account.email}`}
                color="danger"
                disabled={isDisabled}
                onPress={() => void handleDelete(account)}
              />
            </View>
          );
        })}
      </RowGroup>
    </View>
  );
}

const styles = StyleSheet.create({
  container: { gap: space.s },
  banner: { paddingHorizontal: space.l },
  row: {
    flexDirection: "row",
    alignItems: "center",
    justifyContent: "space-between",
    paddingHorizontal: space.l,
    paddingVertical: space.s,
    gap: space.m,
  },
  rowStacked: {
    flexDirection: "column",
    alignItems: "flex-start",
  },
  identity: {
    flex: 1,
    flexDirection: "row",
    alignItems: "center",
    gap: space.s,
  },
  email: {
    flex: 1,
  },
});
