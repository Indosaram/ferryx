import { useIsFocused } from "@react-navigation/native";
import type { NativeStackScreenProps } from "@react-navigation/native-stack";
import { useDeferredValue, useEffect, useLayoutEffect, useState, useSyncExternalStore } from "react";
import { StyleSheet, View } from "react-native";

import { strings } from "../../strings";
import { EmptyState, ErrorNote, headerActions, headerStart, Loading, Row, Screen, SIDEBAR_WIDTH, space, Text, useSearchField, useTheme, useWide } from "../../ui";
import { useAccount, usePhoneData, useSignedIn } from "../account/AccountProvider";
import { askSignOut } from "../account/askSignOut";
import { MailEntry } from "../mail/MailEntry";
import { PlanLimitNotice } from "../account/PlanLimitNotice";
import { useRoster, useRosterState } from "../machines/MachinesProvider";
import { resumeOf } from "../worktrees/lastSession";
import { usePhoneOnline } from "../worktrees/usePhoneOnline";
import { useFleetState, useWorktrees } from "../worktrees/WorktreesProvider";
import type { SessionContents } from "../worktrees/sessionContent";
import { SessionPane } from "../worktrees/SessionPane";
import type { LayoutWriter } from "../worktrees/sharedLayout";
import { useWorktreeActions } from "../worktrees/useWorktreeActions";
import type { HomeParams } from "./screens";
import { useWaiting } from "./useWaiting";
import { useHomeView } from "./useHomeView";
import { isFiltered } from "./view";
import { WorktreeList } from "./WorktreeList";

type Props = NativeStackScreenProps<HomeParams, "Home"> & {
  /** What the person should know about this phone's stored state. */
  readonly notices: readonly string[];
  readonly contents?: SessionContents;
  readonly layout?: LayoutWriter;
};

/** The first screen: the worktrees of every computer, and the agents that work in them. */
export function HomeScreen({ navigation, route, notices, contents, layout }: Props) {
  const wide = useWide();
  const focused = useIsFocused();
  const session = route.params?.session ?? null;
  const waiting = useWaiting();
  const roster = useRoster();
  const { machines, plan, failed, refreshing } = useRosterState();
  const { signOut } = useAccount();
  const signedIn = useSignedIn();
  const fleet = useFleetState();
  const { fleet: store } = useWorktrees();
  useEffect(() => (focused ? store.watch() : undefined), [focused, store]);
  const [view, setView] = useHomeView();
  const [query, setQuery] = useState("");
  const searchField = useSearchField();
  const { colors } = useTheme();
  const say = strings.home;
  const online = usePhoneOnline();
  const filtered = isFiltered(view);

  // On its own: options that change while the person types would disturb the keyboard.
  useLayoutEffect(() => navigation.setOptions(searchField(say.search, setQuery)), [navigation, searchField, say]);
  useLayoutEffect(() => {
    navigation.setOptions({
      // Signed out, the sign-in is the first screen and the way back leads there.
      ...(signedIn ? headerStart({ icon: "person", label: strings.account.open, onPress: () => navigation.navigate("Account") }) : {}),
      ...headerActions([
        ...(wide && waiting.length > 0 ? [{ icon: "question", label: say.needYou(waiting.length), menu: waiting } as const] : []),
        { icon: "computer", label: say.computers, onPress: () => navigation.navigate("Machines") },
        { icon: filtered ? "filterOn" : "filter", label: filtered ? say.filtered : say.filter, onPress: () => navigation.navigate("HomeFilter") },
        { icon: "add", label: say.newWorktree, onPress: () => navigation.navigate("NewWorktree") },
      ]),
    });
  }, [navigation, signedIn, filtered, say, wide, waiting]);
  // The window became narrow: the session goes on, on a screen of its own.
  useLayoutEffect(() => {
    // What is open above home is finished first.
    if (wide || !session || !focused) return;
    navigation.setParams({ session: undefined });
    navigation.navigate("Session", session);
  }, [navigation, wide, focused, session]);

  // A filter on a computer that was removed would hide everything for good.
  const { computer } = view;
  const known = machines.some(({ key }) => key === computer);
  const settled = fleet.reading === "done";
  useEffect(() => {
    if (settled && !failed && computer !== null && !known) setView({ computer: null });
  }, [settled, failed, computer, known, setView]);
  const shown = useDeferredValue(query);

  if (plan) return <PlanLimitNotice limit={plan} busy={refreshing} onRetry={() => void roster.refresh()} onSignOut={() => askSignOut(signOut)} />;
  if (fleet.reading === "first") return <Loading label={say.loading} />;
  if (fleet.reading === "slow") {
    return (
      <Screen>
        <View style={styles.slow}>
          <Loading label={say.loading} inline />
          <ErrorNote message={say.slow} action={{ label: say.retry, onPress: () => void store.refresh() }} />
          <Row icon="link" title={say.details} opens onPress={() => navigation.navigate("ConnectionDetails", {})} />
        </View>
      </Screen>
    );
  }
  if (machines.length === 0 && !failed) {
    const { none, noneDetail, nonePaired, nonePairedDetail, add } = strings.machines;
    return signedIn ? <EmptyState title={none} message={noneDetail} action={{ label: add, onPress: () => navigation.navigate("AddComputer") }} /> : <EmptyState title={nonePaired} message={nonePairedDetail} />;
  }
  const list = (
    <WorktreeList
      testID="home"
      fleet={fleet}
      view={view}
      query={shown}
      header={
        <View style={styles.notes}>
          {notices.map((notice) => <ErrorNote key={notice} message={notice} />)}
          <KeyNotice />
          {failed && online ? <ErrorNote message={strings.machines.failed} action={{ label: say.retry, onPress: () => void store.refresh() }} /> : null}
          {query === "" && !filtered ? <MailEntry onPress={() => navigation.navigate("Mail")} /> : null}
          {query === "" && !filtered ? <ResumeRow /> : null}
        </View>
      }
    />
  );
  if (!wide) return list;
  return (
    <View style={styles.beside}>
      <View style={[styles.sidebar, { borderColor: colors.border }]}>{list}</View>
      <View style={styles.fill}>
        {session ? (
          <SessionPane target={session} contents={contents} layout={layout} header="inline" onTarget={(next) => navigation.setParams({ session: next })} onLeave={() => navigation.setParams({ session: undefined })} />
        ) : (
          <EmptyState title={strings.sessions.choose} message={strings.sessions.chooseDetail} />
        )}
      </View>
    </View>
  );
}

function KeyNotice() {
  const missing = usePhoneData((data) => data.attachIdentity() === "importing");
  return missing ? <ErrorNote message={strings.migration.keyMissing} /> : null;
}

/** Goes on with the session that was open last, here or on another device. */
function ResumeRow() {
  const { show } = useWorktreeActions();
  const { last } = useWorktrees();
  const fleet = useFleetState();
  const resume = resumeOf(useSyncExternalStore(last.subscribe, last.target), fleet);
  const online = usePhoneOnline();
  if (!resume) return null;
  const { target, obstacle, title } = resume;
  if (!target) {
    // Without a network of its own the phone says only that, not what the computer could be.
    if (!online) return null;
    return (
      <View testID="resume" style={styles.obstacle}>
        <Text variant="secondary">{title}</Text>
        <Text variant="caption" color="textSecondary">{obstacle}</Text>
      </View>
    );
  }
  return <Row testID="resume" icon="undo" overline={strings.home.resume} title={title} opens onPress={() => show({ ...target, title })} />;
}

const styles = StyleSheet.create({
  slow: { padding: space.l, gap: space.l },
  fill: { flex: 1 },
  beside: { flex: 1, flexDirection: "row" },
  sidebar: { width: SIDEBAR_WIDTH, borderRightWidth: StyleSheet.hairlineWidth },
  notes: { gap: space.s },
  obstacle: { paddingHorizontal: space.l, paddingVertical: space.m, gap: 2 },
});
