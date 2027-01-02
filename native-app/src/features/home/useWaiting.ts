import { useMemo } from "react";

import type { MenuAction } from "../../ui";
import { placesOf, titlesOf } from "../worktrees/places";
import { useWorktreeActions } from "../worktrees/useWorktreeActions";
import { useFleetState } from "../worktrees/WorktreesProvider";

/** The sessions of all computers that wait for the person, as a menu that opens them. */
export function useWaiting(): readonly MenuAction[] {
  const { sections } = useFleetState();
  const actions = useWorktreeActions();
  return useMemo(
    () =>
      sections.flatMap((section) => (section.state === "away" ? [] : [...placesOf(section).values()])).flatMap((place) =>
        place.sessions.filter(({ activityState }) => activityState === "waiting").map((session): MenuAction => {
          const title = titlesOf(place).get(session.sessionId) ?? place.label;
          return { label: title === place.label ? title : `${place.label}: ${title}`, onSelect: () => actions.openSession(place, session, title) };
        }),
      ),
    [sections, actions],
  );
}
