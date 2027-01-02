import { isLoaded, loadAsync } from "expo-font";
import { useSyncExternalStore } from "react";
import { Text, useWindowDimensions } from "react-native";

import { type IconProps, iconScale, icons } from "./icons";
import { useTheme } from "./theme/ThemeProvider";

const FONT = "FerryxSymbols";
// SymbolView starts every icon empty and fills it a frame later; loading the font once avoids that flicker.
const loading = loadAsync({ [FONT]: require("./generated/symbols.ttf") });
const subscribe = (onLoad: () => void) => {
  void loading.then(onLoad);
  return () => {};
};
const fontReady = () => isLoaded(FONT);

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
      style={{ width: scaled, height: scaled, lineHeight: scaled, fontSize: scaled, fontFamily: FONT, color: colors[color] }}
    >
      {ready ? icons[name].android : ""}
    </Text>
  );
}
