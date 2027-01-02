import { createNativeStackNavigator } from "@react-navigation/native-stack";
import { useMemo } from "react";

import { strings } from "../../strings";
import { largeTitle, useSheetOptions } from "../../ui";
import type { AccountParams } from "../account/screens";
import { type MachineContent, MachineSummary } from "../machines/MachineScreen";
import { useFleetState } from "../worktrees/WorktreesProvider";
import type { MailParams } from "../mail/lists/params";
import type { WorktreeParams, WorktreeScreensOptions } from "../worktrees/screens";
import { HomeFilterSheet } from "./HomeFilterSheet";
import { HomeScreen } from "./HomeScreen";
import { useHomeView } from "./useHomeView";
import { WorktreeList } from "./WorktreeList";

export type HomeParams = WorktreeParams & Pick<AccountParams, "Account"> & Pick<MailParams, "Mail"> & { HomeFilter: undefined };

const Stack = createNativeStackNavigator<HomeParams>();

export function useHomeScreens(notices: readonly string[], { contents, layout }: WorktreeScreensOptions = {}) {
  const sheet = useSheetOptions();
  return (
    <>
      <Stack.Screen name="Home" options={{ title: strings.home.title, ...largeTitle }}>
        {(props) => <HomeScreen {...props} notices={notices} contents={contents} layout={layout} />}
      </Stack.Screen>
      <Stack.Screen name="HomeFilter" component={HomeFilterSheet} options={sheet({ detents: [0.6, 1] })} />
    </>
  );
}

/** What is on one computer: its state, and the same list for it alone. */
export const MachineWorktrees: MachineContent = function MachineWorktrees({ machine, target }) {
  const { key } = machine;
  const [{ order, collapsed }] = useHomeView();
  const fleet = useFleetState();
  const view = useMemo(() => ({ computer: key, show: "current" as const, order, collapsed }), [key, order, collapsed]);
  return <WorktreeList testID="machine" alone fleet={fleet} view={view} header={<MachineSummary machine={machine} target={target} />} />;
};
