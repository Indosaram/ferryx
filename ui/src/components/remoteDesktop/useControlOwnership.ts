import { useCallback, useState } from "react";

import { rdReleaseControl, rdTakeControl, type RdSessionMeta } from "../../lib/remoteDesktop";

/** Why this viewer's keyboard and mouse stay local. */
export type RdViewOnlyReason = "unavailable" | "not-allowed" | "not-owner";

export type ControlOwnership = {
  isOwner: boolean;
  /** Control can be asked for: nobody owns it, or another viewer does. */
  canTake: boolean;
  viewOnlyReason: RdViewOnlyReason | null;
  /** A take or release is waiting for the host's answer. */
  pending: boolean;
  takeControl: () => void;
  releaseControl: () => void;
};

function readViewOnlyReason(meta: RdSessionMeta | null): RdViewOnlyReason | null {
  if (!meta) return null;
  if (meta.inputUnavailable) return "unavailable";
  if (meta.inputAllowed === false) return "not-allowed";
  // While nobody owns control, or the host has no ownership, every viewer may type.
  if (meta.controlOwner?.ownerId && !meta.controlOwner.isYou) return "not-owner";
  return null;
}

/**
 * Human control ownership of one viewer session. The host's `ControlOwnerChanged` arrives in the
 * session meta and is the only thing that moves ownership here: an answered request just ends
 * `pending`.
 */
export function useControlOwnership(
  rdSessionId: string | null,
  meta: RdSessionMeta | null,
  onError: (error: unknown) => void,
  onTakeRefused: () => void,
): ControlOwnership {
  const [pendingSessionId, setPendingSessionId] = useState<string | null>(null);

  const request = useCallback(
    async (send: (rdSessionId: string) => Promise<void>) => {
      if (!rdSessionId) return;
      setPendingSessionId(rdSessionId);
      try {
        await send(rdSessionId);
      } catch (error) {
        onError(error);
      } finally {
        setPendingSessionId((current) => (current === rdSessionId ? null : current));
      }
    },
    [rdSessionId, onError],
  );

  const takeControl = useCallback(() => {
    void request(async (sid) => {
      const { granted } = await rdTakeControl(sid);
      if (!granted) onTakeRefused();
    });
  }, [request, onTakeRefused]);

  const releaseControl = useCallback(() => {
    void request(async (sid) => {
      await rdReleaseControl(sid);
    });
  }, [request]);

  const viewOnlyReason = readViewOnlyReason(meta);
  return {
    isOwner: meta?.controlOwner?.isYou === true,
    canTake: meta?.controlOwner?.isYou === false && (viewOnlyReason === null || viewOnlyReason === "not-owner"),
    viewOnlyReason,
    pending: pendingSessionId !== null && pendingSessionId === rdSessionId,
    takeControl,
    releaseControl,
  };
}
