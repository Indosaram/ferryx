import { Host, Switch as MaterialSwitch } from "@expo/ui/jetpack-compose";
import { View } from "react-native";

import type { SwitchProps } from "./Switch";
import { useTheme } from "./theme/ThemeProvider";

/** Only shows the state: the row around it takes the press and speaks for it. */
export function Switch({ on }: SwitchProps) {
  const { colors, scheme } = useTheme();
  return (
    <View pointerEvents="none" importantForAccessibility="no-hide-descendants">
      <Host matchContents colorScheme={scheme}>
        <MaterialSwitch
          value={on}
          colors={{
            checkedThumbColor: colors.onPrimary,
            checkedTrackColor: colors.primary,
            uncheckedThumbColor: colors.textSecondary,
            uncheckedTrackColor: colors.control,
            uncheckedBorderColor: colors.inputBorder,
          }}
        />
      </Host>
    </View>
  );
}
