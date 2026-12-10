import { useEffect, useState } from "react";
import { setMailUnreadCount } from "../../unreadStore";

// Every mounted mail surface reports its count; the badge shows the newest report of a surface
// that is still mounted, and clears once the last surface unmounts (it used to keep the last
// count forever after the pane closed).
const reports = new Map<symbol, number>();
let latest: symbol | null = null;

function publish(): void {
  const current = latest !== null ? reports.get(latest) : undefined;
  if (current !== undefined) {
    setMailUnreadCount(current);
    return;
  }
  const remaining = [...reports.values()];
  setMailUnreadCount(remaining.length > 0 ? remaining[remaining.length - 1] : 0);
}

/** Publishes the client's unread inbox count to the app shell (the activity bar's Mail badge). */
export function useTrayBadge(unreadCount: number) {
  const [id] = useState(() => Symbol("mail-tray-badge"));

  useEffect(() => {
    reports.set(id, unreadCount);
    latest = id;
    publish();
  }, [id, unreadCount]);

  useEffect(
    () => () => {
      reports.delete(id);
      if (latest === id) latest = null;
      publish();
    },
    [id],
  );
}
