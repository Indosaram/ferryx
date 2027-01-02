import { createNativeStackNavigator } from "@react-navigation/native-stack";

import { strings } from "../strings";
import { useSheetOptions } from "../ui";

export type VaultParams = {
  /** The secrets on this phone. */
  Secrets: undefined;
  /** The secret that the request `approval` at `machine` needs. */
  VaultNeed: { machine: string; approval: string };
};

const Stack = createNativeStackNavigator<VaultParams>();

export function useVaultScreens() {
  const sheet = useSheetOptions();
  return (
    <>
      <Stack.Screen name="Secrets" getComponent={() => (require("./SecretsScreen") as typeof import("./SecretsScreen")).SecretsScreen} options={{ title: strings.vault.secrets.title }} />
      <Stack.Screen name="VaultNeed" getComponent={() => (require("./NeedSheet") as typeof import("./NeedSheet")).NeedSheet} options={sheet({ detents: [1] })} />
    </>
  );
}
