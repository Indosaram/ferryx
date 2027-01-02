import type { NativeStackScreenProps } from "@react-navigation/native-stack";

import { strings } from "../../strings";
import { AgentLogo, EmptyState, Row, RowGroup, Screen, Sheet, SwipeRow } from "../../ui";
import { useAccount } from "../account/AccountProvider";
import { closeSwipe } from "./menus";
import { placeOf, titlesOf } from "./places";
import type { WorktreeParams } from "./screens";
import { ageOf, statusOfSession } from "./sessionStatus";
import { agentDisplayNameForType, LAUNCHABLE_CHAT_AGENTS } from "./shared";
import { useMinute } from "./useMinute";
import { useWorktreeActions } from "./useWorktreeActions";
import { useFleetState } from "./WorktreesProvider";

const nameOf = (agent: string) => agentDisplayNameForType(agent) ?? agent;

/** The sessions of one worktree, and what can be started in it. */
export function SessionsSheet({ navigation, route: { params } }: NativeStackScreenProps<WorktreeParams, "Sessions">) {
  const { sections } = useFleetState();
  const { data } = useAccount();
  const actions = useWorktreeActions();
  const now = useMinute();
  const say = strings.sessions;
  const place = placeOf(sections.find(({ key }) => key === params.machine), params.worktree);
  const titles = place && titlesOf(place);
  const agent = actions.agent();
  /** The sheet goes first, so that the session does not open below it. */
  const leave = (open: () => void) => () => {
    navigation.goBack();
    open();
  };
  const startWith = (chosen: string) => {
    if (!place) return;
    data.setPreference("preferredHarness", chosen).catch(() => console.warn("The chosen agent could not be kept"));
    leave(() => void actions.start(place, chosen))();
  };
  return (
    <Sheet title={place?.label ?? say.title} onClose={navigation.goBack} scrolls>
      <Screen testID="sessions">
        {place && titles ? (
          <>
            <RowGroup footer={place.sessions.length === 0 ? say.none : undefined}>
              {place.sessions.map((session) => {
                const title = titles.get(session.sessionId) ?? place.label;
                return (
                  <SwipeRow key={session.sessionId} id={session.sessionId} trailing={closeSwipe(place, session, title, actions)}>
                    <Row
                      testID={`open:${session.sessionId}`}
                      leading={<AgentLogo agent={session.agentType} />}
                      title={title}
                      detail={session.agentType ? nameOf(session.agentType) : say.terminal}
                      value={ageOf(session, now)}
                      selected={params.current === undefined ? undefined : session.sessionId === params.current}
                      status={statusOfSession(session) ?? undefined}
                      menu={[{ label: say.close, icon: "close", destructive: true, onSelect: () => actions.close(place, session, title) }]}
                      onPress={leave(() => actions.openSession(place, session, title))}
                    />
                  </SwipeRow>
                );
              })}
            </RowGroup>
            <RowGroup>
              <Row testID="new-chat" icon="chat" title={say.newChat} value={nameOf(agent)} disabled={place.locked} onPress={leave(() => void actions.start(place, agent))} />
              <Row testID="choose-agent" icon="expand" title={say.chooseAgent} disabled={place.locked} choices={[...LAUNCHABLE_CHAT_AGENTS].map((chosen) => ({ label: nameOf(chosen), selected: chosen === agent, disabled: place.locked, onSelect: () => startWith(chosen) }))} />
              <Row testID="new-terminal" icon="terminal" title={say.newTerminal} disabled={place.locked} onPress={leave(() => void actions.start(place, null))} />
            </RowGroup>
          </>
        ) : (
          <EmptyState title={strings.worktrees.remove.refused.WORKTREE_NOT_FOUND} />
        )}
      </Screen>
    </Sheet>
  );
}
