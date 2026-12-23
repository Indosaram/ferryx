import { useCallback, useSyncExternalStore } from "react";

import { openPairedBrowserSocket } from "../lib/pairedBrowserSocket";
import { publishPairedBrowserTitle } from "../lib/pairedBrowserTabs";
import { RemoteBrowserWorkspace } from "../remote/RemoteBrowserWorkspace";
import { remoteHostStore } from "../state/remoteHostStore";

const STREAM_OPTIONS = { format: "jpeg", quality: 80, maxEdge: 2048 } as const;

/** A browser tab running on a paired machine. A hidden pane holds no stream. */
export function RemoteBrowserPane({ hostId, browserId, visible }: { hostId: string; browserId: string; visible: boolean }) {
  const { nativeStatus, hosts } = useSyncExternalStore(remoteHostStore.subscribe, remoteHostStore.getState);
  // A restored tab mounts before the paired machines are read; pairing again replaces the generation.
  const generation = hosts[hostId]?.generation;
  const openSocket = useCallback(() => openPairedBrowserSocket(hostId, browserId), [hostId, browserId]);
  const onTitle = useCallback(
    (title: string) => publishPairedBrowserTitle({ hostId, browserId, title }),
    [hostId, browserId],
  );
  return (
    <div data-testid="remote-browser-pane" className="h-full w-full">
      {visible && nativeStatus ? (
        <RemoteBrowserWorkspace
          key={generation}
          baseUrl=""
          deviceToken=""
          browserId={browserId}
          options={STREAM_OPTIONS}
          openSocket={openSocket}
          directInput
          onTitle={onTitle}
        />
      ) : null}
    </div>
  );
}
