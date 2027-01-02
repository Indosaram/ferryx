import { type ReactElement, useCallback, useMemo, useState, useSyncExternalStore } from "react";

import { strings } from "../../strings";
import { EmptyState, haptic, List, Loading } from "../../ui";
import type { FleetState } from "../worktrees/fleet";
import { useMinute } from "../worktrees/useMinute";
import { usePhoneOnline } from "../worktrees/usePhoneOnline";
import { useWorktreeActions } from "../worktrees/useWorktreeActions";
import { useWorktrees } from "../worktrees/WorktreesProvider";
import { HomeRowView } from "./HomeRowView";
import { type HomeRow, homeRows } from "./rows";
import { useHomeView } from "./useHomeView";
import { type HomeView, isFiltered } from "./view";

export type WorktreeListProps = {
  readonly fleet: FleetState;
  readonly view: HomeView;
  readonly query?: string;
  readonly header?: ReactElement;
  /** The list of one computer on its own screen: its choice of computer is no filter. */
  readonly alone?: boolean;
  readonly testID: string;
};

const keyOf = (row: HomeRow) => row.key;

/** The worktrees that `view` lets through, as one list that is pulled down to be read again. */
export function WorktreeList({ fleet, view, query = "", header, alone = false, testID }: WorktreeListProps) {
  const { fleet: store, opener } = useWorktrees();
  const actions = useWorktreeActions();
  const [, setView] = useHomeView();
  const [awayOpen, setAwayOpen] = useState<boolean | null>(null);
  const opening = useSyncExternalStore(opener.subscribe, opener.opening);
  const now = useMinute();
  const rows = useMemo(() => homeRows(fleet.sections, view, { query, awayOpen }), [fleet.sections, view, query, awayOpen]);

  const { collapsed } = view;
  const onCollapse = useCallback((key: string) => {
    haptic("select");
    setView({ collapsed: collapsed.includes(key) ? collapsed.filter((other) => other !== key) : [...collapsed, key] });
  }, [collapsed, setView]);
  const awayShown = rows.some((row) => row.kind === "away" && row.open);
  const onAway = useCallback(() => setAwayOpen(!awayShown), [awayShown]);
  const onRetry = useCallback(() => void store.refresh(), [store]);

  // For one computer only that one counts.
  const reading = view.computer === null ? fleet.reading === "some" : fleet.sections.find(({ key }) => key === view.computer)?.state === "loading";
  const empty = query.trim() !== "" ? { title: strings.home.noneFound, message: strings.home.noneFoundDetail(query.trim()) } : emptyOf(alone ? { ...view, computer: null } : view, () => setView({ computer: null, show: "current" }));
  // The line of the computers that are offline is no answer to where the worktrees are.
  const onlyAway = rows.length === 1 && rows[0]?.kind === "away";
  const phoneOnline = usePhoneOnline();
  const away = phoneOnline
    ? { title: strings.home.allOffline, message: strings.home.allOfflineDetail }
    : { title: strings.home.phoneOffline, message: strings.home.phoneOfflineDetail };
  // Without any computer the list could not be loaded, which its header says: nothing is known about projects.
  const content = reading ? undefined : fleet.sections.length > 0 ? empty : phoneOnline ? undefined : away;
  const allAway = query.trim() === "" && !isFiltered(view) && fleet.sections.every(({ state }) => state === "away");
  return (
    <List
      testID={testID}
      data={rows}
      keyOf={keyOf}
      typeOf={kindOf}
      estimatedItemSize={60}
      refreshing={fleet.refreshing}
      onRefresh={onRetry}
      renderItem={(row) => <HomeRowView row={row} actions={actions} now={now} opening={opening} onCollapse={onCollapse} onAway={onAway} onRetry={onRetry} />}
      header={header}
      empty={content && <EmptyState {...content} />}
      // One spinner for all computers that still answer, below what is there already.
      footer={reading ? <Loading label={strings.home.loading} inline /> : onlyAway ? <EmptyState {...(allAway ? away : empty)} /> : undefined}
    />
  );
}

const kindOf = (row: HomeRow) => row.kind;

function emptyOf(view: HomeView, clear: () => void) {
  const say = strings.home;
  if (!isFiltered(view)) return { title: say.none, message: say.noneDetail };
  return { title: view.show === "current" ? say.none : say.noneShown[view.show], message: say.noneShownDetail, action: { label: say.clear, onPress: clear } };
}
