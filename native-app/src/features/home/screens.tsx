import { createNativeStackNavigator } from "@react-navigation/native-stack";
import { useMemo } from "react";

import { strings } from "../../strings";
import { largeTitle, Loading, useSheetOptions } from "../../ui";
import type { AccountParams } from "../account/screens";
import type { MachineContent } from "../machines/MachineScreen";
import { useFleetState } from "../worktrees/WorktreesProvider";
import type { WorktreeParams, WorktreeScreensOptions } from "../worktrees/screens";
import { HomeFilterSheet } from "./HomeFilterSheet";
import { HomeScreen } from "./HomeScreen";
import { useHomeView } from "./useHomeView";
import { WorktreeList } from "./WorktreeList";

export type HomeParams = WorktreeParams & Pick<AccountParams, "Account"> & { HomeFilter: undefined };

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

/** What is on one computer: the same list, for it alone. */
export const MachineWorktrees: MachineContent = function MachineWorktrees({ machine: { key } }) {
  const [{ order, collapsed }] = useHomeView();
  const fleet = useFleetState();
  const view = useMemo(() => ({ computer: key, show: "current" as const, order, collapsed }), [key, order, collapsed]);
  if (fleet.sections.find((section) => section.key === key)?.state === "loading") return <Loading label={strings.home.loading} />;
  return <WorktreeList testID="machine-worktrees" fleet={fleet} view={view} />;
};
