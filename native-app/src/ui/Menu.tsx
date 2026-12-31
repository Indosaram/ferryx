import { MenuView } from "@expo/ui/community/menu";

import { icons } from "./icons";
import type { MenuProps } from "./menuTypes";

/** The system menu. `Menu.android.tsx` shows the Material one. */
export function Menu({ actions, onLongPress = false, children }: MenuProps) {
  return (
    <MenuView
      shouldOpenOnLongPress={onLongPress}
      actions={actions.map(action => ({
        title: action.label,
        image: action.icon && icons[action.icon].ios,
        attributes: { destructive: action.destructive, disabled: action.disabled },
        state: action.selected === undefined ? undefined : action.selected ? "on" : "off",
      }))}
      onPressAction={({ nativeEvent }) => actions.find(action => action.label === nativeEvent.event)?.onSelect()}
    >
      {children(null)}
    </MenuView>
  );
}
