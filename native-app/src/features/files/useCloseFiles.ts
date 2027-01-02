import { CommonActions, useNavigation, useRoute } from "@react-navigation/native";
import { useEffect, useRef } from "react";

import type { FileTarget } from "./useFile";

const SCREENS: readonly string[] = ["FileViewer", "FileOutline", "FilePage", "FileCell"];

/**
 * For the screen that files are opened from: when its computer, session or worktree changes, the
 * files of the one before close with their sheets, because their links and pictures belong to it.
 */
export function useCloseFiles({ computer, place }: Pick<FileTarget, "computer" | "place">): void {
  const navigation = useNavigation();
  const { key: mine } = useRoute();
  const identity = computer.kind === "account" ? ["account", computer.machineId] : ["paired", computer.computer.hostId, computer.computer.machineId];
  const target = JSON.stringify([identity, place]);
  const before = useRef(target);
  useEffect(() => {
    if (before.current === target) return;
    before.current = target;
    navigation.dispatch((state) => {
      const at = state.routes.findIndex(({ key }) => key === mine);
      const routes = state.routes.filter(({ name }, index) => index <= at || !SCREENS.includes(name));
      return CommonActions.reset({ ...state, routes, index: routes.length - 1 });
    });
  }, [navigation, mine, target]);
}
