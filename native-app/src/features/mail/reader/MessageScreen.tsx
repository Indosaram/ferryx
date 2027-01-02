import type { NativeStackScreenProps } from "@react-navigation/native-stack";
import { useState } from "react";

import { mailError, needsSignIn, reconnectAccount, useAccounts, useMailStore, useMessage } from "../data";
import { EmptyState, Loading } from "../../../ui";
import { Conversation } from "./Conversation";
import type { ReaderParams } from "./params";
import { readerWords as say } from "./words";

export function MessageScreen({ route: { params } }: NativeStackScreenProps<ReaderParams, "MailMessage">) {
  const { value, error, refresh } = useMessage(params.emailId);
  const { source } = useMailStore();
  const accounts = useAccounts().value;
  const [refreshing, setRefreshing] = useState(false);
  const [signingIn, setSigningIn] = useState(false);
  const [refused, setRefused] = useState(false);

  if (value) {
    const pull = async () => {
      setRefreshing(true);
      await refresh();
      setRefreshing(false);
    };
    return <Conversation key={value.email.id} detail={value} refreshing={refreshing} onRefresh={() => void pull()} />;
  }
  if (!error || signingIn) return <Loading label={say.loading} />;
  const again = { label: say.retry, onPress: () => void refresh() };
  if (!needsSignIn(error)) return <EmptyState title={say.failed} action={again} />;
  const accountId = typeof error.details?.accountId === "string" ? error.details.accountId : accounts?.length === 1 ? accounts[0]?.id : undefined;
  const email = accounts?.find(({ id }) => id === accountId)?.email;
  const signIn = async (account: string) => {
    setSigningIn(true);
    setRefused(false);
    try {
      await reconnectAccount(source, account);
      await refresh();
    } catch (failure) {
      setRefused(mailError(failure).code !== "OAUTH_CANCELLED");
    } finally {
      setSigningIn(false);
    }
  };
  return (
    <EmptyState
      title={say.signIn.title}
      message={refused ? say.signIn.refused : email ? say.signIn.named(email) : say.signIn.unnamed}
      action={accountId ? { label: say.signIn.action, onPress: () => void signIn(accountId) } : again}
    />
  );
}
