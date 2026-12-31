import { StyleSheet, View } from "react-native";

import { IconButton } from "./Button";
import { Icon } from "./Icon";
import type { IconName } from "./icons";
import { Menu } from "./Menu";
import type { MenuAction } from "./menuTypes";
import { TOUCH } from "./tokens";

export type MenuButtonProps = { label: string; actions: readonly MenuAction[]; icon?: IconName; testID?: string };

/** An icon that opens a menu. */
export function MenuButton({ label, actions, icon = "more", testID }: MenuButtonProps) {
  return (
    <Menu actions={actions}>
      {open =>
        open ? (
          <IconButton testID={testID} icon={icon} label={label} onPress={open} />
        ) : (
          <View testID={testID} accessible accessibilityRole="button" accessibilityLabel={label} style={styles.icon}>
            <Icon name={icon} size={24} />
          </View>
        )
      }
    </Menu>
  );
}

const styles = StyleSheet.create({
  icon: { minWidth: TOUCH, minHeight: TOUCH, alignItems: "center", justifyContent: "center" },
});
