import { useIsFocused, useNavigation } from "@react-navigation/native";
import type { NativeStackScreenProps } from "@react-navigation/native-stack";
import { useEffect, useLayoutEffect, useState } from "react";
import { StyleSheet, View } from "react-native";

import { useConnection } from "../../connection/ConnectionProvider";
import { ConnectionStrip } from "../../connection/ConnectionStrip";
import type { Target } from "../../connection/types";
import { strings } from "../../strings";
import { Button, EmptyState, ErrorNote, headerActions, Loading, space, Text } from "../../ui";
import { useAccount } from "../account/AccountProvider";
import { useMachine, useRoster } from "../machines/MachinesProvider";
import type { Found } from "./places";
import { titlesOf } from "./places";
import type { WorktreeNavigation, WorktreeParams } from "./screens";
import { SessionBar } from "./SessionBar";
import { contentOf, type SessionContents } from "./sessionContent";
import { SessionOverview } from "./SessionOverview";
import { restoreSession } from "./sessionActions";
import type { SessionEntry } from "./shared";
import type { LayoutWriter } from "./sharedLayout";
import { targetOf } from "./target";
import { useRemembered, useSession, useViewed } from "./useSession";
import { useSessionMenu } from "./useSessionMenu";
import { useWorktrees } from "./WorktreesProvider";

type Props = NativeStackScreenProps<WorktreeParams, "Session"> & { contents?: SessionContents; layout?: LayoutWriter };

/** One session: its place among the others, its state, and the terminal or chat that shows it. */
export function SessionScreen({ navigation, route: { params }, contents = {}, layout }: Props) {
  const open = useSession(params);
  const machine = useMachine(params.machine);
  const focused = useIsFocused();
  useViewed(open, focused);
  useRemembered(open);
  const { fleet } = useWorktrees();
  const say = strings.sessions;
  if (open.kind === "gone") {
    return (
      <View style={styles.fill}>
        <EmptyState title={say.ended} message={say.gone} action={{ label: say.openWorktrees, onPress: navigation.goBack }} />
      </View>
    );
  }
  if (!machine?.target) return <EmptyState title={strings.machines.gone} action={{ label: say.openWorktrees, onPress: navigation.goBack }} />;
  return (
    <View style={styles.fill}>
      <Strip target={machine.target} machine={params.machine} />
      {open.kind === "open" ? (
        <Shown found={open} navigation={navigation} target={machine.target} contents={contents} layout={layout} />
      ) : (
        <>
          <Loading label={say.opening} inline={open.slow} />
          {open.slow ? (
            <View style={styles.slow}>
              <ErrorNote message={say.slow} action={{ label: say.retry, onPress: () => void fleet.refresh() }} />
              <Button label={say.back} wide onPress={navigation.goBack} />
            </View>
          ) : null}
        </>
      )}
    </View>
  );
}

function Strip({ target, machine }: { target: Target; machine: string }) {
  const navigation = useNavigation<WorktreeNavigation & { popToTop(): void }>();
  const roster = useRoster();
  const known = useMachine(machine);
  const { signInAgain } = useAccount();
  /** As on the screen of the computer: the pairing that it refuses goes first. */
  const onSignIn = async () => {
    navigation.popToTop();
    if (known) await roster.forget(known);
    signInAgain();
  };
  return <ConnectionStrip link={useConnection(target)} target={target} onSignIn={() => void onSignIn()} />;
}

type ShownProps = Pick<Props, "navigation" | "layout"> & { found: Found; target: Target; contents: SessionContents };

function Shown({ found: { place, session }, navigation, target: machineTarget, contents, layout }: ShownProps) {
  const { fleet } = useWorktrees();
  const link = useConnection(machineTarget);
  const title = titlesOf(place).get(session.sessionId) ?? place.label;
  const target = targetOf(place, session, title);
  const menu = useSessionMenu({ place, session, title, layout });
  const onAll = () => navigation.navigate("Sessions", { machine: place.section.key, worktree: place.node.key });
  useLayoutEffect(() => {
    navigation.setOptions({ title, ...headerActions([{ icon: "sessions", label: strings.worktrees.allSessions, onPress: onAll }, { icon: "more", label: strings.worktrees.actions, menu }]) });
  }, [navigation, title, menu]);
  // The next start opens the session that took the place of this one.
  useEffect(() => {
    navigation.setParams(target);
  }, [navigation, session.sessionId]);
  const select = (next: SessionEntry) => navigation.setParams(targetOf(place, next, titlesOf(place).get(next.sessionId)));
  const computer = fleet.computer(place.section.key);
  const Content = contentOf(contents, session);
  return (
    <>
      <SessionBar place={place} session={session} title={title} onSelect={select} onAll={onAll} />
      <Continuity found={{ place, session }} onRestored={(next) => navigation.setParams(next)} />
      {Content && link && computer ? <Content key={session.sessionId} target={target} session={session} place={place} link={link} computer={computer} /> : <SessionOverview place={place} session={session} title={title} />}
    </>
  );
}

/** What an interruption of the computer did to the session, and the way to start it again. */
function Continuity({ found: { place, session }, onRestored }: { found: Found; onRestored: (target: WorktreeParams["Session"]) => void }) {
  const { fleet } = useWorktrees();
  const [failure, setFailure] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const say = strings.sessions;
  const state = session.continuity?.state ?? "none";
  useEffect(() => setFailure(null), [session.sessionId, state]);
  if (state === "none") return null;
  if (state === "restoring" || busy) return <View style={styles.notice}><Loading label={say.restoring} inline /></View>;
  if (state === "restored") return <Text testID="restored" variant="caption" color="textSecondary" style={styles.quiet}>{say.restored}</Text>;
  const restore = async () => {
    const computer = fleet.computer(place.section.key);
    if (!computer) return setFailure(say.restoreFailed.unreachable(place.section.name));
    setBusy(true);
    const result = await restoreSession(computer, place.section.name, session);
    setBusy(false);
    if (result.ok) onRestored(targetOf(place, result.value));
    else setFailure(result.message);
  };
  return <View style={styles.notice}><ErrorNote message={failure ?? say.interrupted} action={{ label: say.restore, onPress: () => void restore() }} /></View>;
}

const styles = StyleSheet.create({
  fill: { flex: 1 },
  slow: { padding: space.l, gap: space.m },
  notice: { padding: space.l },
  quiet: { paddingHorizontal: space.l, paddingVertical: space.s },
});
