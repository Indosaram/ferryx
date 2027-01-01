import { useNavigation } from "@react-navigation/native";
import { useMemo } from "react";

import { strings } from "../../strings";
import type { MenuAction } from "../../ui";
import { placeMenu } from "./menus";
import type { WorktreeNavigation } from "./screens";
import type { SessionEntry } from "./shared";
import type { LayoutWriter } from "./sharedLayout";
import { type Place, targetOf } from "./target";
import { useWorktreeActions } from "./useWorktreeActions";

export type SessionMenuOptions = { readonly place: Place; readonly session: SessionEntry; readonly title: string; readonly layout?: LayoutWriter };

/** The menu of an open session: what its row offers in the list, and the way back once it is closed. */
export function useSessionMenu({ place, session, title, layout }: SessionMenuOptions): readonly MenuAction[] {
  const navigation = useNavigation<WorktreeNavigation>();
  const actions = useWorktreeActions();
  return useMemo(() => {
    const say = strings.sessions;
    return [
      ...(layout ? [{ label: say.rename, icon: "edit", onSelect: () => layout.rename(targetOf(place, session, title)) } as const] : []),
      ...placeMenu(place, actions),
      ...(place.locked ? [] : [{ label: say.close, icon: "close", destructive: true, onSelect: () => actions.close(place, session, title, navigation.goBack) } as const]),
    ];
  }, [place, session, title, layout, actions, navigation]);
}
