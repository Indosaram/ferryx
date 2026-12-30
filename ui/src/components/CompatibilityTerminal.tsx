import { useCallback, useState } from "react";

import { RemoteTerminal } from "../remote/RemoteTerminal";
import { createLocalGridSocket } from "../lib/localGridSocket";
import { LOST_INPUT_NOTICE } from "../lib/nativeTerminalInputQueue";

export const GPU_FALLBACK_BANNER = "GPU unavailable - using compatibility renderer";

/**
 * DOM grid renderer for a local session, used when no GPU adapter exists. Reuses the remote
 * client's renderer, fed by the local session's grid stream.
 */
export function CompatibilityTerminal({ backendSessionId }: { readonly backendSessionId: string }) {
  const [lostInputSessionId, setLostInputSessionId] = useState<string | null>(null);
  const createLocalSocket = useCallback((sessionId: string) =>
    createLocalGridSocket(sessionId, (isLost) => setLostInputSessionId(isLost ? sessionId : null)), []);
  return (
    <div data-testid="terminal-compatibility-renderer" className="flex h-full min-h-0 w-full flex-col">
      <div
        role="status"
        data-testid="terminal-gpu-fallback-banner"
        className="shrink-0 truncate border-b border-border bg-muted/60 px-2 py-0.5 text-xs text-muted-foreground"
      >
        {GPU_FALLBACK_BANNER}
      </div>
      {lostInputSessionId === backendSessionId ? (
        <div role="alert" className="shrink-0 border-b border-border bg-muted/60 px-2 py-0.5 text-xs text-foreground">
          {LOST_INPUT_NOTICE}
        </div>
      ) : null}
      <RemoteTerminal
        sessionId={backendSessionId}
        token="local"
        embedded
        showTitleBar={false}
        showKeyDock={false}
        createLocalSocket={createLocalSocket}
      />
    </div>
  );
}
