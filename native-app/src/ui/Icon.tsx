import { SymbolView } from "expo-symbols";
import { useWindowDimensions, View } from "react-native";

import { type IconProps, iconScale, icons } from "./icons";
import { useTheme } from "./theme/ThemeProvider";

/** An SF Symbol. `Icon.android.tsx` draws the Material one. */
export function Icon({ name, size = 22, color = "text", label }: IconProps) {
  const { colors } = useTheme();
  const scaled = size * iconScale(useWindowDimensions().fontScale);
  return (
    <View accessible={label !== undefined} accessibilityRole="image" accessibilityLabel={label} accessibilityElementsHidden={label === undefined}>
      <SymbolView name={icons[name].ios} size={scaled} tintColor={colors[color]} weight="medium" />
    </View>
  );
}
