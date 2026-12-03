import { useEffect } from "react";
import { setMailUnreadCount } from "../../unreadStore";

/** Publishes the client's unread inbox count to the app shell (the activity bar's Mail badge). */
export function useTrayBadge(unreadCount: number) {
  useEffect(() => {
    setMailUnreadCount(unreadCount);
  }, [unreadCount]);
}
