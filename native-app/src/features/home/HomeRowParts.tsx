import { StyleSheet, View } from "react-native";

import { strings } from "../../strings";
import { Icon, MenuButton, space, Text, TOUCH, Touch } from "../../ui";
import { projectMenu } from "../worktrees/menus";
import type { Section } from "../worktrees/fleet";
import { placesOf } from "../worktrees/places";
import type { Place } from "../worktrees/target";
import { usePhoneOnline } from "../worktrees/usePhoneOnline";
import type { WorktreeActions } from "../worktrees/useWorktreeActions";
import type { HomeRow } from "./rows";

/** Opens and closes the rows below it. The sign turns; the line itself stays where it is. */
function Disclosure({ open }: { open: boolean }) {
  return <Icon name={open ? "expand" : "chevron"} size={14} color="textTertiary" />;
}

export function ProjectHeader({ row, actions, onPress }: { row: Extract<HomeRow, { kind: "project" }>; actions: WorktreeActions; onPress: () => void }) {
  const { section, project, name, host, collapsed, count } = row;
  const main = [...placesOf(section).values()].find((place) => place.project === project && (place.node.root || place.node.worktreeSlug === null)) ?? null;
  const say = strings.worktrees;
  return (
    <View style={styles.project}>
      <Touch testID={`project:${name}`} accessibilityState={{ expanded: !collapsed }} accessibilityHint={collapsed ? say.expand : say.collapse} onPress={onPress} style={styles.projectName}>
        <Disclosure open={!collapsed} />
        <View style={styles.fill}>
          <Text variant="secondary" color="textSecondary" style={styles.strong}>{name}</Text>
          {host ? <Text variant="caption" color="textTertiary">{host}</Text> : null}
        </View>
        {collapsed ? <Text variant="caption" color="textTertiary">{String(count)}</Text> : null}
      </Touch>
      <MenuButton testID={`project-menu:${name}`} label={say.project.actions(name)} actions={projectMenu(section, project, main, actions)} />
    </View>
  );
}

export function AwayHeader({ count, open, onPress }: { count: number; open: boolean; onPress: () => void }) {
  const online = usePhoneOnline();
  return (
    <Touch testID="away" accessibilityState={{ expanded: open }} onPress={onPress} style={[styles.projectName, styles.away]}>
      <Disclosure open={open} />
      <Icon name="offline" size={18} color="textTertiary" />
      <Text variant="secondary" color="textSecondary" style={styles.strong}>{online ? strings.home.offline(count) : strings.home.unreached(count)}</Text>
    </Touch>
  );
}

/** The list of this computer is not fresh. */
export function StaleNote({ section, onRetry }: { section: Section; onRetry: () => void }) {
  const say = strings.home;
  const online = usePhoneOnline();
  const text = () => {
    if (!online) return say.unreachedList(section.name);
    if (!section.model) return say.gone(section.name);
    return section.state === "away" ? say.awayList(section.name) : say.lastList(section.name);
  };
  return (
    <View style={styles.note}>
      <Text testID={`stale:${section.name}`} variant="caption" color="textSecondary" style={styles.fill}>{text()}</Text>
      <Touch feedback="dim" onPress={onRetry} accessibilityLabel={`${say.retry}: ${section.name}`} style={styles.inline}>
        <Text variant="caption" color="link" style={styles.strong}>{say.retry}</Text>
      </Touch>
    </View>
  );
}

export const Caption = ({ text }: { text: string }) => <Text variant="caption" color="textTertiary" style={styles.caption}>{text}</Text>;

/** The terminals of a worktree beside its agents, and its pull request. */
export function PlaceFooter({ place, terminals, actions }: { place: Place; terminals: number; actions: WorktreeActions }) {
  const { pullRequest } = place.node;
  const say = strings.worktrees;
  return (
    <View style={styles.footer}>
      {terminals > 0 ? (
        <Touch testID={`terminals:${place.label}`} feedback="dim" disabled={place.locked} onPress={() => actions.sessions(place)} style={styles.inline}>
          <Icon name="terminal" size={14} color="textTertiary" />
          <Text variant="caption" color="textSecondary">{say.terminals(terminals)}</Text>
        </Touch>
      ) : null}
      {pullRequest ? (
        <Touch testID={`pull-request:${pullRequest.prNumber}`} feedback="dim" accessibilityRole="link" accessibilityLabel={say.openPullRequest(pullRequest.prNumber)} onPress={() => actions.openPullRequest(pullRequest.url)} style={styles.inline}>
          <Icon name="link" size={14} color="textTertiary" />
          <Text variant="caption" color="link">{say.pullRequest(pullRequest.prNumber, pullRequest.state)}</Text>
        </Touch>
      ) : null}
    </View>
  );
}

const LEADING = space.l + 24 + space.m;
const styles = StyleSheet.create({
  fill: { flex: 1 },
  strong: { fontWeight: "600" },
  project: { flexDirection: "row", alignItems: "center", paddingTop: space.m, paddingRight: space.s },
  projectName: { flex: 1, minHeight: TOUCH, flexDirection: "row", alignItems: "center", gap: space.s, paddingHorizontal: space.l },
  away: { marginTop: space.l },
  note: { flexDirection: "row", alignItems: "center", gap: space.m, paddingHorizontal: space.l },
  caption: { paddingLeft: LEADING, paddingRight: space.l, paddingVertical: space.s },
  footer: { flexDirection: "row", flexWrap: "wrap", gap: space.l, paddingLeft: LEADING, paddingRight: space.l },
  inline: { minHeight: TOUCH, flexDirection: "row", alignItems: "center", gap: space.xs },
});
