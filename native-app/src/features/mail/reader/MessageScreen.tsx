import type { NativeStackScreenProps } from "@react-navigation/native-stack";
import { useState } from "react";

import { needsSignIn, useAccounts, useMessage } from "../data";
import { EmptyState, Loading } from "../../../ui";
import { Conversation } from "./Conversation";
import type { ReaderParams } from "./params";
import { usePorts } from "./ports";
import { readerWords as say } from "./words";

export function MessageScreen({ route: { params } }: NativeStackScreenProps<ReaderParams, "MailMessage">) {
  const { value, error, refresh } = useMessage(params.emailId);
  const { signIn } = usePorts();
  const accounts = useAccounts().value;
  const [refreshing, setRefreshing] = useState(false);

  if (value) {
    const pull = async () => {
      setRefreshing(true);
      await refresh();
      setRefreshing(false);
    };
    return <Conversation key={value.email.id} detail={value} refreshing={refreshing} onRefresh={() => void pull()} />;
  }
  if (!error) return <Loading label={say.loading} />;
  const again = { label: say.retry, onPress: () => void refresh() };
  if (!needsSignIn(error)) return <EmptyState title={say.failed} action={again} />;
  const accountId = typeof error.details?.accountId === "string" ? error.details.accountId : accounts?.length === 1 ? accounts[0]?.id : undefined;
  const email = accounts?.find(({ id }) => id === accountId)?.email;
  return (
    <EmptyState
      title={say.signIn.title}
      message={email ? say.signIn.named(email) : say.signIn.unnamed}
      action={signIn && accountId ? { label: say.signIn.action, onPress: () => signIn(accountId) } : again}
    />
  );
}
