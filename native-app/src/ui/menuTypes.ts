import type { ReactElement } from "react";

import type { IconName } from "./icons";

export type MenuAction = {
  label: string;
  onSelect: () => void;
  /** Shown on iOS; Material menus here are text only. */
  icon?: IconName;
  destructive?: boolean;
  disabled?: boolean;
  /** Set on every action of a choice: the chosen one gets a check mark. */
  selected?: boolean;
};

export type MenuProps = {
  actions: readonly MenuAction[];
  /** Opens on a long press of the children instead of a tap. */
  onLongPress?: boolean;
  /** `open` is null on iOS, where the system itself opens the menu and the children must not handle that press. */
  children: (open: (() => void) | null) => ReactElement;
};
