import { isLoaded, loadAsync } from "expo-font";
import symbols from "expo-symbols/androidWeights/regular";
import { useSyncExternalStore } from "react";
import { Text, useWindowDimensions } from "react-native";

import { type IconProps, iconScale, icons } from "./icons";
import { useTheme } from "./theme/ThemeProvider";

// SymbolView starts every icon empty and fills it a frame later; loading the font once avoids that flicker.
const loading = loadAsync({ [symbols.name]: symbols.font });
const subscribe = (onLoad: () => void) => {
  void loading.then(onLoad);
  return () => {};
};
const fontReady = () => isLoaded(symbols.name);

export function Icon({ name, size = 22, fixed = false, color = "text", label }: IconProps) {
  const { colors } = useTheme();
  const fontScale = useWindowDimensions().fontScale;
  const scaled = fixed ? size : size * iconScale(fontScale);
  const ready = useSyncExternalStore(subscribe, fontReady);
  return (
    <Text
      allowFontScaling={false}
      accessible={label !== undefined}
      accessibilityRole="image"
      accessibilityLabel={label}
      importantForAccessibility={label === undefined ? "no" : "yes"}
      style={{ width: scaled, height: scaled, lineHeight: scaled, fontSize: scaled, fontFamily: symbols.name, color: colors[color] }}
    >
      {ready ? icons[name].android : ""}
    </Text>
  );
}
