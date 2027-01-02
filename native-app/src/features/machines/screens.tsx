import type { NavigationProp } from "@react-navigation/native";
import { createNativeStackNavigator } from "@react-navigation/native-stack";

import { strings } from "../../strings";
import { largeTitle, useSheetOptions } from "../../ui";
import { useSignedIn } from "../account/AccountProvider";
import type { AccountParams } from "../account/screens";
import type { JoinRequest } from "../account/service";
import { AlertsScreen } from "../alerts/AlertsScreen";
import type { AlertLink } from "../alerts/link";
import { AddComputerScreen } from "./AddComputerScreen";
import { ApproveComputerSheet } from "./ApproveComputerSheet";
import { ConnectionDetailsScreen } from "./ConnectionDetailsScreen";
import { type MachineContent, MachineScreen } from "./MachineScreen";
import { MachinesScreen } from "./MachinesScreen";
import { MachineToolsScreen } from "./MachineToolsScreen";

/** A computer is named by `Machine.key` of the roster: `navigation.navigate("Machine", { machine: key })` opens it. */
export type MachineParams = Pick<AccountParams, "Account"> & {
  Machines: undefined;
  /** `alert` is what a tapped alert is about, for the content of the computer to open. */
  Machine: { machine: string; alert?: AlertLink };
  /** Without a computer: the choice of one. */
  Alerts: { machine: string } | undefined;
  MachineTools: { machine: string };
  /** Without a computer: how the phone reaches the account service. */
  ConnectionDetails: { machine?: string };
  AddComputer: { scanned?: string } | undefined;
  ScanCode: undefined;
  ApproveComputer: { code: string; request: JoinRequest };
};
export type Navigate = Pick<NavigationProp<MachineParams>, "navigate">;

const Stack = createNativeStackNavigator<MachineParams>();

export type MachineScreensOptions = {
  notices: readonly string[];
  /** What an open computer shows (plan todo 13). Without it: its state, its agents and its tools. */
  Content?: MachineContent;
};

/** The list comes first: it is the first screen of a signed-in phone. */
export function useMachineScreens({ notices, Content }: MachineScreensOptions) {
  const signedIn = useSignedIn();
  const sheet = useSheetOptions();
  const say = strings.machines;
  return (
    <>
      <Stack.Screen name="Machines" options={{ title: signedIn ? say.title : say.paired, ...(signedIn ? largeTitle : {}) }}>
        {(props) => <MachinesScreen {...props} notices={signedIn ? notices : []} />}
      </Stack.Screen>
      <Stack.Screen name="Machine" options={{ title: "" }}>
        {(props) => <MachineScreen {...props} Content={Content} />}
      </Stack.Screen>
      <Stack.Screen name="MachineTools" component={MachineToolsScreen} options={{ title: say.tools }} />
      <Stack.Screen name="Alerts" component={AlertsScreen} options={{ title: strings.alerts.title }} />
      <Stack.Screen name="ConnectionDetails" component={ConnectionDetailsScreen} options={{ title: say.connection.title }} />
      {signedIn ? (
        <>
          <Stack.Screen name="AddComputer" component={AddComputerScreen} options={{ title: say.addComputer.title }} />
          {/* Android has a scanner of its own and no expo-camera, which fails where it is not linked. */}
          <Stack.Screen name="ScanCode" getComponent={() => (require("./ScanCodeScreen") as typeof import("./ScanCodeScreen")).ScanCodeScreen} options={{ title: say.scanner.title }} />
          <Stack.Screen name="ApproveComputer" component={ApproveComputerSheet} options={sheet()} />
        </>
      ) : null}
    </>
  );
}
