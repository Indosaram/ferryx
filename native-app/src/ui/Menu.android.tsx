import {
  Box,
  DropdownMenuGroup,
  DropdownMenuItem,
  DropdownMenuPopup,
  Host,
  SelectableDropdownMenuItem,
  Text as ComposeText,
} from "@expo/ui/jetpack-compose";
import { fillMaxSize, verticalScroll } from "@expo/ui/jetpack-compose/modifiers";
import { useState } from "react";
import { StyleSheet, View } from "react-native";

import { haptic } from "./haptics";
import type { MenuAction, MenuProps } from "./menuTypes";
import { useTheme } from "./theme/ThemeProvider";

/** A Material menu that opens beside its children. Compose draws only the menu, never the children. */
export function Menu({ actions, onLongPress = false, children }: MenuProps) {
  const { colors, scheme } = useTheme();
  const [state, setState] = useState<"unused" | "open" | "closed">("unused");
  const [opened, setOpened] = useState(0);
  const open = () => {
    if (onLongPress) haptic("commit");
    setState("open");
    setOpened((times) => times + 1);
  };
  const close = () => setState("closed");
  return (
    <View>
      {children(open)}
      {state === "unused" ? null : (
        // A popup that was closed does not open a second time, so every opening gets a new one.
        <Host key={opened} colorScheme={scheme} pointerEvents="none" style={StyleSheet.absoluteFill}>
          <Box modifiers={[fillMaxSize()]}>
            <DropdownMenuPopup
              expanded={state === "open"}
              onDismissRequest={close}
              // Clipping moves a menu near the bottom of an edge-to-edge window away from its anchor.
              properties={{ clippingEnabled: false }}
              modifiers={[verticalScroll()]}
            >
              <DropdownMenuGroup containerColor={colors.raised}>
                {actions.map((action, index) => (
                  <Item
                    key={action.label}
                    action={action}
                    shape={{ index, count: actions.length }}
                    onSelect={() => {
                      close();
                      action.onSelect();
                    }}
                  />
                ))}
              </DropdownMenuGroup>
            </DropdownMenuPopup>
          </Box>
        </Host>
      )}
    </View>
  );
}

function Item({ action, shape, onSelect }: { action: MenuAction; shape: { index: number; count: number }; onSelect: () => void }) {
  const { colors } = useTheme();
  const enabled = !action.disabled;
  const textColor = action.destructive ? colors.danger : colors.text;
  const label = <ComposeText>{action.label}</ComposeText>;
  if (action.selected === undefined) {
    return (
      <DropdownMenuItem enabled={enabled} shape={shape} elementColors={{ textColor, disabledTextColor: colors.textTertiary }} onClick={onSelect}>
        <DropdownMenuItem.Text>{label}</DropdownMenuItem.Text>
      </DropdownMenuItem>
    );
  }
  return (
    <SelectableDropdownMenuItem
      selected={action.selected}
      enabled={enabled}
      shapes={shape}
      colors={{
        textColor,
        selectedTextColor: textColor,
        containerColor: colors.raised,
        selectedContainerColor: colors.control,
        disabledTextColor: colors.textTertiary,
      }}
      onClick={onSelect}
    >
      <SelectableDropdownMenuItem.Text>{label}</SelectableDropdownMenuItem.Text>
    </SelectableDropdownMenuItem>
  );
}
