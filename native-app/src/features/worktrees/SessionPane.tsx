import { useIsFocused, useNavigation } from "@react-navigation/native";
import { useCallback, useEffect, useMemo, useState } from "react";
import { StyleSheet, View } from "react-native";

import { useConnection } from "../../connection/ConnectionProvider";
import { ConnectionStrip } from "../../connection/ConnectionStrip";
import type { Target } from "../../connection/types";
import { strings } from "../../strings";
import { Button, EmptyState, ErrorNote, Loading, space } from "../../ui";
import { useAccount } from "../account/AccountProvider";
import { useMachine, useRoster } from "../machines/MachinesProvider";
import type { Machine } from "../machines/machine";
import { Continuity } from "./Continuity";
import { type Found, titlesOf } from "./places";
import type { WorktreeNavigation } from "./screens";
import { SessionBar } from "./SessionBar";
import { canSwitch, contentOf, type SessionContents } from "./sessionContent";
import { InlineHeader, NativeHeader } from "./SessionHeader";
import { SessionOverview } from "./SessionOverview";
import type { LayoutWriter } from "./sharedLayout";
import { type SessionTarget, targetOf } from "./target";
import { useRemembered, useSession, useViewed } from "./useSession";
import { useSessionMenu } from "./useSessionMenu";
import { useWorktrees } from "./WorktreesProvider";

export type SessionPaneProps = {
  readonly target: SessionTarget;
  readonly contents?: SessionContents;
  readonly layout?: LayoutWriter;
  /** Where its name and menu go: the header of its screen, or a line above it. */
  readonly header: "native" | "inline";
  /** Another session takes its place. */
  readonly onTarget: (target: SessionTarget) => void;
  readonly onLeave: () => void;
};

/** One session: its place among the others, its state, and the terminal or chat that shows it. */
export function SessionPane(props: SessionPaneProps) {
  const { target, onLeave } = props;
  const open = useSession(target);
  const machine = useMachine(target.machine);
  const { fleet } = useWorktrees();
  useViewed(open, useIsFocused());
  useRemembered(open);
  // Stays while the person goes from one session to the next.
  const [asTerminal, setAsTerminal] = useState(false);
  const onSwitch = useCallback(() => setAsTerminal((now) => !now), []);
  const say = strings.sessions;
  const leave = { label: say.openWorktrees, onPress: onLeave };
  if (open.kind === "gone") return <EmptyState title={say.ended} message={say.gone} action={leave} />;
  if (!machine?.target) return <EmptyState title={strings.machines.gone} action={leave} />;
  return (
    <View style={styles.fill}>
      <Strip machine={machine} target={machine.target} />
      {open.kind === "open" ? (
        <Shown {...props} found={open} machineTarget={machine.target} asTerminal={asTerminal} onSwitch={onSwitch} />
      ) : (
        <>
          <Loading label={say.opening} inline={open.slow} />
          {open.slow ? (
            <View style={styles.slow}>
              <ErrorNote message={say.slow} action={{ label: say.retry, onPress: () => void fleet.refresh() }} />
              <Button label={say.back} wide onPress={onLeave} />
            </View>
          ) : null}
        </>
      )}
    </View>
  );
}

function Strip({ machine, target }: { machine: Machine; target: Target }) {
  const navigation = useNavigation<WorktreeNavigation & { popToTop(): void }>();
  const roster = useRoster();
  const { signInAgain } = useAccount();
  /** As on the screen of the computer: the pairing that it refuses goes first. */
  const onSignIn = async () => {
    navigation.popToTop();
    await roster.forget(machine);
    signInAgain();
  };
  return <ConnectionStrip link={useConnection(target)} target={target} onSignIn={() => void onSignIn()} />;
}

function Shown({ found: { place, session }, machineTarget, target: shown, contents = {}, layout, header, onTarget, onLeave, asTerminal, onSwitch }: SessionPaneProps & { found: Found; machineTarget: Target; asTerminal: boolean; onSwitch: () => void }) {
  const navigation = useNavigation<WorktreeNavigation>();
  const { fleet } = useWorktrees();
  const link = useConnection(machineTarget);
  const title = titlesOf(place).get(session.sessionId) ?? place.label;
  const target = targetOf(place, session, title);
  const menu = useSessionMenu({ place, session, title, layout, onClosed: onLeave });
  const [machine, worktree] = [place.section.key, place.node.key];
  const { sessionId } = session;
  const onAll = useMemo(() => () => navigation.navigate("Sessions", { machine, worktree, current: sessionId }), [navigation, machine, worktree, sessionId]);
  // The computer runs the session under a new name: follow it there.
  const replaced = shown.sessionId !== session.sessionId;
  useEffect(() => {
    if (replaced) onTarget(target);
  }, [replaced, session.sessionId]);
  const computer = fleet.computer(machine);
  const Content = contentOf(contents, session, asTerminal);
  const switches = canSwitch(contents, session);
  const Header = header === "native" ? NativeHeader : InlineHeader;
  return (
    <>
      <Header title={title} menu={menu} onAll={onAll} shown={switches ? (asTerminal ? "terminal" : "chat") : undefined} onSwitch={onSwitch} />
      <SessionBar place={place} session={session} title={title} onSelect={(next) => onTarget(targetOf(place, next, titlesOf(place).get(next.sessionId)))} onAll={onAll} />
      <Continuity key={`${machine}:${session.sessionId}`} place={place} session={session} onRestored={onTarget} />
      {Content && link && computer ? <Content key={session.sessionId} target={target} session={session} place={place} link={link} computer={computer} onSwitch={switches ? onSwitch : undefined} /> : <SessionOverview place={place} session={session} title={title} />}
    </>
  );
}

const styles = StyleSheet.create({ fill: { flex: 1 }, slow: { padding: space.l, gap: space.m } });
