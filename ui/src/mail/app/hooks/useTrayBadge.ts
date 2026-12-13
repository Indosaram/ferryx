import { useEffect, useState } from "react";
import { isShellOwningMailAlerts } from "../../shellTransport";
import { setMailUnreadCount } from "../../unreadStore";

// Every mounted mail surface reports its count; the badge shows the newest report of a surface
// that is still mounted. When the always-on shell monitor owns mail alerts/unread sync, unmounting
// a mail pane must NOT wipe the shell badge back to 0.
const reports = new Map<symbol, number>();
let latest: symbol | null = null;

function publish(): void {
  const current = latest !== null ? reports.get(latest) : undefined;
  if (current !== undefined) {
    setMailUnreadCount(current);
    return;
  }
  const remaining = [...reports.values()];
  if (remaining.length > 0) {
    setMailUnreadCount(remaining[remaining.length - 1]);
  } else if (!isShellOwningMailAlerts()) {
    setMailUnreadCount(0);
  }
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
