import { useEffect, useState } from "react";
import { toast } from "./ui/sonner";
import { desktopChatTargetFor, type DesktopChatIdentity } from "../lib/desktopChat";
import { desktopChatIdentity, desktopChatIpcTransport } from "../lib/desktopChatIpc";
import { tr } from "../mail/app/i18n/language";
import { useLegacyFollowUpMigration, type SendQueueCall } from "../remote/chat/scheduledSendQueue";
import type { TerminalSession } from "../lib/types";

/** Moves the on-device chat queue of every known pane into its host's, opened or not. */
export function useDesktopQueueMigration(sessions: Readonly<Record<string, TerminalSession>>): void {
  const [identity, setIdentity] = useState<DesktopChatIdentity | null>(null);
  // A daemon that starts or reconnects changes some pane's epoch, which asks again.
  const epochs = Object.values(sessions).map((session) => session.daemonEpoch ?? "").join("|");

  useEffect(() => {
    let current = true;
    void desktopChatIdentity().then(
      (value) => { if (current) setIdentity(value ?? null); },
      (error: unknown) => console.warn("queued messages were not moved yet", error),
    );
    return () => { current = false; };
  }, [epochs]);

  const panes = identity === null ? [] : Object.values(sessions).flatMap((session) => {
    const target = desktopChatTargetFor(session, identity);
    return target === null ? [] : [{ target, registryId: session.agentType ?? null }];
  });

  const call: SendQueueCall = (target, params, requestId) =>
    desktopChatIpcTransport(
      {
        kind: "queue",
        requestId,
        target,
        registryId: panes.find((pane) => pane.target.target.backendSessionId === target.target.backendSessionId)
          ?.registryId ?? null,
        params,
      },
      new AbortController().signal,
    );

  useLegacyFollowUpMigration({
    targets: panes.map((pane) => pane.target),
    call,
    enabled: identity !== null,
    onRefused: () => toast.warning(tr("Couldn't move queued messages to that computer.", "대기 중인 메시지를 그 컴퓨터로 옮기지 못했습니다.")),
  });
}
