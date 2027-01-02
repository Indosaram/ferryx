import { useEffect, useState } from "react";

import type { RdRouteKind } from "../lib/remoteDesktop";
import { remoteDesktopStore, useRemoteDesktopSession } from "./remoteDesktopStore";

export type StreamState = {
  path: RdRouteKind;
  /** Why this path is in use; empty when the backend names no fallback or upgrade. */
  reason: string;
  /** False while the session is re-dialing; `path` and `reason` are then the last known ones. */
  connected: boolean;
};

/**
 * The transport path of one host's session and why it is in use, or `null` before it is known.
 * Meta frames carry both and arrive again whenever the route changes.
 */
export function useStreamState(hostId: string): StreamState | null {
  const session = useRemoteDesktopSession(hostId);
  const rdSessionId = session?.rdSessionId ?? null;
  const wireState = session?.wireState ?? null;
  const [last, setLast] = useState<{ hostId: string; path: RdRouteKind; reason: string } | null>(null);

  // A session id survives a reconnect, so losing it means the next path belongs to a new session.
  useEffect(() => {
    if (!rdSessionId) setLast(null);
  }, [rdSessionId]);

  useEffect(
    () =>
      remoteDesktopStore.subscribeFrames(hostId, (message) => {
        if (message.kind !== "meta") return;
        const path: RdRouteKind = message.meta.route === "direct" ? "direct" : "relay";
        const reason = message.meta.routeReason ?? "";
        setLast((prev) =>
          prev && prev.hostId === hostId && prev.path === path && prev.reason === reason
            ? prev
            : { hostId, path, reason },
        );
      }),
    [hostId],
  );

  // The first dial has no earlier path to keep, so it must not read as a reconnect.
  if (!last || last.hostId !== hostId || wireState === "connecting") return null;
  return { path: last.path, reason: last.reason, connected: wireState === "connected" };
}
