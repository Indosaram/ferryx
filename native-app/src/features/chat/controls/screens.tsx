import type { NavigationProp } from "@react-navigation/native";
import { createNativeStackNavigator } from "@react-navigation/native-stack";

import { useSheetOptions } from "../../../ui";
import { SavedDraftsSheet } from "../composer/SavedDraftsSheet";
import { ChatDisplaySheet } from "./ChatDisplaySheet";
import { ChatSettingsSheet } from "./ChatSettingsSheet";
import { NewChatSheet } from "./NewChatSheet";

/** `chat` is `deskKey` of the chat below the sheet. */
export type ChatSheetParams = {
  ChatSettings: { chat: string };
  SavedDrafts: { chat: string };
  ChatDisplay: undefined;
  /** In a worktree, or in that of a session. With `chat` its draft becomes the first message. */
  NewChat: { machine: string; worktree?: string; session?: string; chat?: string };
};
export type ChatSheetNavigation = NavigationProp<ChatSheetParams>;

const Stack = createNativeStackNavigator<ChatSheetParams>();

export function useChatSheets() {
  const sheet = useSheetOptions();
  const tall = sheet({ detents: [0.6, 1] });
  return (
    <>
      <Stack.Screen name="ChatSettings" component={ChatSettingsSheet} options={tall} />
      <Stack.Screen name="SavedDrafts" component={SavedDraftsSheet} options={tall} />
      <Stack.Screen name="ChatDisplay" component={ChatDisplaySheet} options={tall} />
      <Stack.Screen name="NewChat" component={NewChatSheet} options={tall} />
    </>
  );
}
