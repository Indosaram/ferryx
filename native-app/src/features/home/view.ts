// How the person wants to see the worktrees. Kept on the phone, except for the search.
export const SHOWN = ["current", "waiting", "putAway"] as const;
export const ORDERS = ["saved", "waiting", "name"] as const;
export type Shown = (typeof SHOWN)[number];
export type Order = (typeof ORDERS)[number];

export type HomeView = {
  /** The key of the one computer to show; null shows all. */
  readonly computer: string | null;
  readonly show: Shown;
  readonly order: Order;
  /** Projects that are closed, as `<computer>/<project>`. */
  readonly collapsed: readonly string[];
};

export const EVERYTHING: HomeView = { computer: null, show: "current", order: "saved", collapsed: [] };
export const isFiltered = ({ computer, show }: HomeView): boolean => computer !== null || show !== "current";
export const collapsedKey = (machine: string, groupId: string): string => `${machine}/${groupId}`;
