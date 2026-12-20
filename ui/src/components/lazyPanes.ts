import { lazy } from "react";

// Panes that more than one shell surface renders share one lazy component, so every surface waits
// on the same module load instead of each suspending on its own copy.
export const SupervisorPanelHost = lazy(() =>
  import("./supervisorPanel/SupervisorPanelHost").then((m) => ({ default: m.SupervisorPanelHost })),
);
export const MailPane = lazy(() => import("./MailPane").then((m) => ({ default: m.MailPane })));
export const RemoteDesktopPane = lazy(() =>
  import("./RemoteDesktopPane").then((m) => ({ default: m.RemoteDesktopPane })),
);
export const DagGraphView = lazy(() => import("./dag/DagGraphView").then((m) => ({ default: m.DagGraphView })));
