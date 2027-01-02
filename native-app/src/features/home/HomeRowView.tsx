import { useNavigation } from "@react-navigation/native";
import { memo } from "react";

import { strings } from "../../strings";
import { AgentLogo, Icon, Row, SwipeRow } from "../../ui";
import { statusOf } from "../machines/describe";
import { archiveSwipe, closeSwipe, laneSwipes, placeMenu, sessionMenu } from "../worktrees/menus";
import type { WorktreeNavigation } from "../worktrees/screens";
import { ageOf, statusOfSession } from "../worktrees/sessionStatus";
import { agentDisplayNameForType } from "../worktrees/shared";
import { type Place, placeKey } from "../worktrees/target";
import type { WorktreeActions } from "../worktrees/useWorktreeActions";
import { AwayHeader, Caption, PlaceFooter, ProjectHeader, StaleNote } from "./HomeRowParts";
import type { HomeRow } from "./rows";

export type HomeRowProps = {
  readonly row: HomeRow;
  readonly actions: WorktreeActions;
  readonly now: number;
  /** The worktrees whose terminal is being started. */
  readonly opening: ReadonlySet<string>;
  readonly onCollapse: (key: string) => void;
  readonly onAway: () => void;
  readonly onRetry: () => void;
};

/** One line of the worktree list. */
export const HomeRowView = memo(function HomeRowView({ row, actions, now, opening, onCollapse, onAway, onRetry }: HomeRowProps) {
  const navigation = useNavigation<WorktreeNavigation>();
  switch (row.kind) {
    case "computer": {
      const { name, machine, key } = row.section;
      return <Row testID={row.key} icon="computer" title={name} status={statusOf(machine)} opens onPress={() => navigation.navigate("Machine", { machine: key })} />;
    }
    case "stale":
      return <StaleNote section={row.section} onRetry={onRetry} />;
    case "project":
      return <ProjectHeader row={row} actions={actions} onPress={() => onCollapse(row.key)} />;
    case "empty":
      return <Caption text={row.hint ?? strings.home.emptyProject} />;
    case "unsynced":
      return <Caption text={strings.home.notSynced} />;
    case "away":
      return <AwayHeader count={row.count} open={row.open} onPress={onAway} />;
    case "more":
      return <PlaceFooter place={row.place} terminals={row.terminals} actions={actions} />;
    case "worktree":
      return <WorktreeRow place={row.place} actions={actions} opening={opening.has(placeKey(row.place))} />;
    case "session":
      return <SessionRow row={row} actions={actions} now={now} />;
  }
});

/** What is special about a worktree, in one quiet line. */
function noteOf({ node, live }: Place): string | undefined {
  const say = strings.worktrees;
  const notes = [
    ...(node.stale ? [say.outOfDate] : []),
    ...(live.supervisorTyping ? [say.supervisorTyping] : []),
    ...(live.slot === "unread" ? [say.unread] : []),
    ...(node.lifecycle === "pinned" ? [say.pinned] : []),
  ];
  return notes.length > 0 ? notes.join(" · ") : undefined;
}

function WorktreeRow({ place, actions, opening }: { place: Place; actions: WorktreeActions; opening: boolean }) {
  const { node, label, sessions, locked } = place;
  const say = strings.worktrees;
  const key = placeKey(place);
  const notes = [noteOf(place), sessions.length > 0 ? say.terminals(sessions.length) : undefined].filter((note) => note !== undefined);
  return (
    <SwipeRow id={key} leading={laneSwipes(place, actions)} trailing={archiveSwipe(place, actions)}>
      <Row
        testID={`worktree:${label}`}
        leading={<Icon name={node.root || node.worktreeSlug === null ? "folder" : "branch"} color={locked ? "textTertiary" : "textSecondary"} />}
        title={label}
        detail={opening ? say.opening : notes.length > 0 ? notes.join(" · ") : undefined}
        dimmed={locked}
        menu={placeMenu(place, actions)}
        onPress={() => void actions.open(place)}
      />
    </SwipeRow>
  );
}

function SessionRow({ row, actions, now }: { row: Extract<HomeRow, { kind: "session" }>; actions: WorktreeActions; now: number }) {
  const { place, session, title, first, key } = row;
  const agent = agentDisplayNameForType(session.agentType ?? undefined);
  return (
    <SwipeRow id={key} leading={laneSwipes(place, actions)} trailing={closeSwipe(place, session, title, actions)}>
      <Row
        testID={`session:${session.sessionId}`}
        leading={<AgentLogo agent={session.agentType} />}
        overline={first && title !== place.label ? place.label : undefined}
        title={title}
        detail={(first ? noteOf(place) : undefined) ?? (agent === title ? undefined : agent)}
        value={ageOf(session, now)}
        status={statusOfSession(session) ?? undefined}
        dimmed={place.locked}
        menu={sessionMenu(place, session, title, actions)}
        onPress={() => (place.locked ? void actions.open(place) : actions.openSession(place, session, title))}
      />
    </SwipeRow>
  );
}
