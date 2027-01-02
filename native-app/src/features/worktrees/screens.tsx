import { createNativeStackNavigator, type NativeStackNavigationProp } from "@react-navigation/native-stack";

import { strings } from "../../strings";
import { useSheetOptions } from "../../ui";
import type { MachineParams } from "../machines/screens";
import { DeleteWorktreeSheet } from "./DeleteWorktreeSheet";
import { NewWorktreeSheet } from "./NewWorktreeSheet";
import { SessionScreen } from "./SessionScreen";
import { SessionsSheet } from "./SessionsSheet";
import type { SessionContents } from "./sessionContent";
import type { LayoutWriter } from "./sharedLayout";
import type { SessionTarget } from "./target";

/** `machine` is `Machine.key` of the roster, `worktree` is `WorktreeNode.key` and `project` is `ProjectNode.groupId`. */
export type WorktreeParams = Pick<MachineParams, "Machine" | "Machines" | "AddComputer" | "ConnectionDetails"> & {
  /** In a wide window home shows `session` beside the list. */
  Home: { session?: SessionTarget } | undefined;
  NewWorktree: { machine?: string; project?: string } | undefined;
  DeleteWorktree: { machine: string; worktree: string };
  /** `current` is the id of the session it was opened from. */
  Sessions: { machine: string; worktree: string; current?: string };
  /** `navigate("Session", targetOf(place, session))` opens a session from anywhere. */
  Session: SessionTarget;
};
export type WorktreeNavigation = NativeStackNavigationProp<WorktreeParams>;

const Stack = createNativeStackNavigator<WorktreeParams>();

export type WorktreeScreensOptions = {
  /** What an open session shows: the terminal of plan todo 14 and the chat of todo 15. */
  readonly contents?: SessionContents;
  /** Only once gate G1 is open. */
  readonly layout?: LayoutWriter;
};

export function useWorktreeScreens({ contents, layout }: WorktreeScreensOptions = {}) {
  const sheet = useSheetOptions();
  return (
    <>
      <Stack.Screen name="Session" options={{ title: strings.sessions.title }}>
        {(props) => <SessionScreen {...props} contents={contents} layout={layout} />}
      </Stack.Screen>
      <Stack.Screen name="Sessions" component={SessionsSheet} options={sheet({ detents: [0.6, 1] })} />
      <Stack.Screen name="NewWorktree" component={NewWorktreeSheet} options={sheet({ detents: [0.6, 1] })} />
      <Stack.Screen name="DeleteWorktree" component={DeleteWorktreeSheet} options={sheet()} />
    </>
  );
}
