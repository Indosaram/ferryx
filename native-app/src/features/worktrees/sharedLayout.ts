// The panes and tabs that every device of a computer shares. The phone reads them as the protocol of
// today offers it (readMarks.ts). Writing them is gate G1 of the plan: until the shared layout is
// settled nothing in this app gives a `LayoutWriter`, and the screens offer only what they are given.
import type { SessionTarget } from "./target";

export type LayoutWriter = {
  /** Lets the person name the tab of a session, for every device. */
  rename(target: SessionTarget): void;
};
