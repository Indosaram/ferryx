import { Switch as NativeSwitch } from "react-native";

import { useTheme } from "./theme/ThemeProvider";

export type SwitchProps = { on: boolean; onChange: (on: boolean) => void; disabled?: boolean };

/** The control inside a SwitchRow, which names it for screen readers. */
export function Switch({ on, onChange, disabled }: SwitchProps) {
  const { colors } = useTheme();
  return (
    <NativeSwitch
      accessible={false}
      value={on}
      onValueChange={onChange}
      disabled={disabled}
      trackColor={{ true: colors.primary, false: colors.control }}
    />
  );
}
