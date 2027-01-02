import { useNavigation } from "@react-navigation/native";
import { useLayoutEffect } from "react";
import { StyleSheet, View } from "react-native";

import { strings } from "../../strings";
import { headerActions, IconButton, type MenuAction, MenuButton, space, Text } from "../../ui";

export type SessionHeaderProps = { readonly title: string; readonly menu: readonly MenuAction[]; readonly onAll: () => void; /** How an agent is shown now; without it there is no other way. */ readonly shown?: "chat" | "terminal"; readonly onSwitch: () => void };

const other = (shown: "chat" | "terminal") => (shown === "chat" ? ({ icon: "terminal", label: strings.sessions.showTerminal } as const) : ({ icon: "chat", label: strings.sessions.showChat } as const));

/** Draws nothing itself: it fills the system header of the screen. */
export function NativeHeader({ title, menu, onAll, shown, onSwitch }: SessionHeaderProps) {
  const navigation = useNavigation();
  useLayoutEffect(() => {
    navigation.setOptions({ title, ...headerActions([...(shown ? [{ ...other(shown), onPress: onSwitch }] : []), { icon: "sessions", label: strings.worktrees.allSessions, onPress: onAll }, { icon: "more", label: strings.worktrees.actions, menu }]) });
  }, [navigation, title, menu, onAll, shown, onSwitch]);
  // Once the session is gone, its name and its actions go too.
  useLayoutEffect(() => () => navigation.setOptions({ title: "", ...headerActions([]) }), [navigation]);
  return null;
}

export function InlineHeader({ title, menu, onAll, shown, onSwitch }: SessionHeaderProps) {
  return (
    <View style={styles.line}>
      <Text variant="headline" accessibilityRole="header" numberOfLines={1} style={styles.title}>{title}</Text>
      {shown ? <IconButton {...other(shown)} onPress={onSwitch} /> : null}
      <IconButton icon="sessions" label={strings.worktrees.allSessions} onPress={onAll} />
      <MenuButton label={strings.worktrees.actions} actions={menu} />
    </View>
  );
}

const styles = StyleSheet.create({
  line: { flexDirection: "row", alignItems: "center", paddingLeft: space.l, paddingRight: space.s },
  title: { flex: 1 },
});
