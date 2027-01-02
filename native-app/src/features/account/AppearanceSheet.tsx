import type { NativeStackScreenProps } from "@react-navigation/native-stack";

import { strings } from "../../strings";
import { Row, RowGroup, Sheet, useTheme } from "../../ui";
import type { AccountParams } from "./screens";

/** Light, dark or as the phone. */
export function AppearanceSheet({ navigation }: NativeStackScreenProps<AccountParams, "Appearance">) {
  const { mode, setMode } = useTheme();
  return (
    <Sheet title={strings.account.theme} onClose={navigation.goBack}>
      <RowGroup>
        {(["system", "light", "dark"] as const).map((value) => (
          <Row key={value} testID={`theme-${value}`} title={strings.account.themeMode[value]} selected={mode === value} onPress={() => setMode(value)} />
        ))}
      </RowGroup>
    </Sheet>
  );
}
