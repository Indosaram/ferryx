// The screens of an open message. The navigator that gets them needs a `MailStoreProvider`, a
// `MailNoticeProvider` and, for what other parts of mail do, a `ReaderPortsProvider` above it:
//
//   navigation.navigate("MailMessage", { emailId });
import { createNativeStackNavigator } from "@react-navigation/native-stack";
import type { ComponentProps } from "react";

import { Loading, useSheetOptions } from "../../../ui";
import { useMailStoreNow } from "../data";
import { MessageScreen } from "./MessageScreen";
import type { ReaderParams } from "./params";
import { AddressSheet, DelegateSheet, LabelSheet } from "./sheets";
import { ToolbarSheet } from "./Toolbar";
import { readerWords } from "./words";

export type { ReaderParams } from "./params";
export { MailNoticeProvider } from "./Notices";
export { type ComposeStart, type ReaderPorts, ReaderPortsProvider } from "./ports";

const Stack = createNativeStackNavigator<ReaderParams>();

/** A notice can open a message before the store of its place is there. */
function OpenedMessage(props: ComponentProps<typeof MessageScreen>) {
  return useMailStoreNow() ? <MessageScreen {...props} /> : <Loading label={readerWords.loading} />;
}

export function useReaderScreens() {
  const sheet = useSheetOptions();
  return (
    <>
      <Stack.Screen name="MailMessage" component={OpenedMessage} options={{ title: readerWords.title }} />
      <Stack.Screen name="MailAddress" component={AddressSheet} options={sheet()} />
      <Stack.Screen name="MailLabels" component={LabelSheet} options={sheet({ detents: [0.6, 1] })} />
      <Stack.Screen name="MailDelegate" component={DelegateSheet} options={sheet({ detents: [1] })} />
      <Stack.Screen name="MailToolbar" component={ToolbarSheet} options={sheet({ detents: [0.6, 1] })} />
    </>
  );
}
