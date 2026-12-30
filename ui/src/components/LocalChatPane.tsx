import { useCallback, useEffect, useMemo, useState, type ReactNode } from "react";
import { DesktopChatPane } from "./DesktopChatPane";
import type { RenderChatPaneArgs } from "./TerminalSplitView";
import type { DesktopChatIdentity } from "../lib/desktopChat";
import { desktopChatIdentity, desktopChatFileStagingTransport, desktopChatIpcTransport } from "../lib/desktopChatIpc";
import { DESKTOP_CHAT_FILE_CAPABILITY, type DesktopChatFileStaging } from "../lib/desktopChatLane";
import { openExternal } from "../lib/externalLinks";
import { usePaneChatPreferences } from "../lib/usePaneChatPreferences";
import { toIpcError } from "../lib/tauri";
import { ChatDensityProvider } from "../remote/chat/ChatDensityContext";

export function LocalChatPane({
  leafId,
  session,
  agentType,
  activityState,
  active,
  visible,
  onShowTerminal,
  onRestartPane,
  title,
  workspaceLabel,
  branchName,
  prBadge,
  onOpenFile,
  onOpenExternal,
  continuationOffers,
  onContinueInNewPane,
  continuationHeld,
  harnessChoices,
  headerActions,
}: RenderChatPaneArgs & { headerActions?: ReactNode }) {
  const chatSession = useMemo(() => (session.agentType || !agentType ? session : { ...session, agentType }), [session, agentType]);
  const { toolCallVisibility, announceLevel } = usePaneChatPreferences();
  const [identity, setIdentity] = useState<DesktopChatIdentity | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [attempt, setAttempt] = useState(0);
  const backendSessionId = chatSession.backendSessionId;

  useEffect(() => {
    let current = true;
    setIdentity(null);
    setError(null);
    void desktopChatIdentity().then(
      (value) => { if (current) setIdentity(value); },
      (reason: unknown) => { if (current) setError(toIpcError(reason).message); },
    );
    return () => { current = false; };
  }, [session.daemonEpoch, attempt]);

  const fileStaging = useMemo<DesktopChatFileStaging | undefined>(
    () => backendSessionId === null
      ? undefined
      : {
          capabilities: [DESKTOP_CHAT_FILE_CAPABILITY],
          transport: desktopChatFileStagingTransport(backendSessionId),
        },
    [backendSessionId],
  );

  const handleOpenFile = useCallback(
    (path: string, line?: number) => {
      if (onOpenFile) {
        onOpenFile(path, line);
        return;
      }
      if (typeof window === "undefined") return;
      const backend = chatSession.backendSessionId ?? "";
      window.dispatchEvent(
        new CustomEvent("ferryx:open-file-preview", {
          detail: {
            source: {
              leafId,
              sessionId: chatSession.id,
              backendSessionId: backend,
              workspaceId: chatSession.workspaceId || null,
            },
            request: {
              path,
              backendSessionId: backend,
              line: line ?? null,
              col: null,
            },
          },
        }),
      );
    },
    [chatSession.backendSessionId, chatSession.id, chatSession.workspaceId, leafId, onOpenFile],
  );

  const handleOpenExternal = useCallback(
    (url: string) => {
      if (onOpenExternal) {
        onOpenExternal(url);
        return;
      }
      void openExternal(url);
    },
    [onOpenExternal],
  );

  if (!identity) return (
    <section className="flex h-full flex-col items-center justify-center gap-3 p-6" aria-live="polite">
      <p>{error ?? "Connecting to this session…"}</p>
      {error ? <button type="button" onClick={() => setAttempt((value) => value + 1)}>Retry</button> : null}
      <button type="button" onClick={onShowTerminal}>View terminal</button>
    </section>
  );
  return (
    <ChatDensityProvider value="desktop">
      <DesktopChatPane
        session={chatSession}
        activityState={activityState}
        visible={visible}
        active={active}
        onViewTerminal={onShowTerminal}
        onRestartPane={onRestartPane}
        identity={identity}
        transport={desktopChatIpcTransport}
        fileStaging={fileStaging}
        title={title}
        workspaceLabel={workspaceLabel}
        branchName={branchName}
        prBadge={prBadge}
        continuationOffers={continuationOffers}
        onContinueInNewPane={onContinueInNewPane}
        continuationHeld={continuationHeld}
        harnessChoices={harnessChoices}
        onOpenFile={handleOpenFile}
        onOpenExternal={handleOpenExternal}
        toolCallVisibility={toolCallVisibility}
        announceLevel={announceLevel}
        headerActions={headerActions}
      />
    </ChatDensityProvider>
  );
}
