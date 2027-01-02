import { useCallback, useEffect, useMemo, useState, type ReactNode } from "react";
import { DesktopChatPane } from "./DesktopChatPane";
import { MidThreadSwitchConfirmation, PaneExecutionModeControls } from "./PaneExecutionModeControls";
import type { RenderChatPaneArgs } from "./TerminalSplitView";
import type { DesktopChatIdentity } from "../lib/desktopChat";
import { desktopChatIdentity, desktopChatFileStagingTransport, desktopChatIpcTransport } from "../lib/desktopChatIpc";
import { DESKTOP_CHAT_FILE_CAPABILITY, type DesktopChatFileStaging } from "../lib/desktopChatLane";
import { openMachineSettings } from "../lib/browserExtensions";
import { resolveWorkspaceLinkOrigin } from "../lib/linkOrigin";
import { routeContextualLink, type LinkClickMeta } from "../lib/linkRouting";
import {
  buildDropToPtyDescriptor,
  buildMidThreadHandoffSummary,
  isStructuredExecutionMode,
  resolvePaneExecutionMode,
  type MidThreadSwitchRequest,
  type PaneExecutionMode,
} from "../lib/paneExecutionMode";
import { usePaneChatPreferences } from "../lib/usePaneChatPreferences";
import { toIpcError } from "../lib/tauri";
import { plainError, type PlainError } from "../lib/userFacingError";
import { ChatDensityProvider } from "../remote/chat/ChatDensityContext";
import type { ComposerHarnessChoices } from "../remote/chat/composer/composerTypes";
import { ErrorNote } from "./ui/ErrorNote";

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
  executionMode,
  onExecutionModeChange,
  onMidThreadSwitch,
  onDropToRawTerminal,
  structuredUsage = null,
  structuredRecentTurns,
  headerActions,
}: RenderChatPaneArgs & { headerActions?: ReactNode }) {
  const chatSession = useMemo(() => (session.agentType || !agentType ? session : { ...session, agentType }), [session, agentType]);
  const { toolCallVisibility, announceLevel } = usePaneChatPreferences();
  const [identity, setIdentity] = useState<DesktopChatIdentity | null>(null);
  const [error, setError] = useState<PlainError | null>(null);
  const [attempt, setAttempt] = useState(0);
  const backendSessionId = chatSession.backendSessionId;

  const propExecutionMode = useMemo(
    () => resolvePaneExecutionMode(executionMode ?? chatSession.executionMode),
    [chatSession.executionMode, executionMode],
  );
  const [localExecutionMode, setLocalExecutionMode] = useState<PaneExecutionMode>(propExecutionMode);
  useEffect(() => {
    setLocalExecutionMode(propExecutionMode);
  }, [propExecutionMode]);
  const activeExecutionMode = onExecutionModeChange ? propExecutionMode : localExecutionMode;
  const isStructured = isStructuredExecutionMode(activeExecutionMode);
  const currentHarness = isStructured
    ? activeExecutionMode.harnessId
    : (chatSession.agentType?.trim().toLowerCase() || "claude");

  const [pendingSwitch, setPendingSwitch] = useState<MidThreadSwitchRequest | null>(null);
  const [switchingHarness, setSwitchingHarness] = useState(false);

  const handleExecutionModeChange = useCallback(
    (nextMode: PaneExecutionMode) => {
      const enriched: PaneExecutionMode =
        nextMode.mode === "structured"
          ? {
              ...nextMode,
              threadId: nextMode.threadId ?? chatSession.providerSession?.id ?? null,
            }
          : { mode: "pty" };
      if (!onExecutionModeChange) {
        setLocalExecutionMode(enriched);
      }
      onExecutionModeChange?.(enriched);
      if (enriched.mode === "pty") {
        setPendingSwitch(null);
      }
    },
    [chatSession.providerSession?.id, onExecutionModeChange],
  );

  const handleRequestHarnessSwitch = useCallback(
    (toHarness: string) => {
      const target = toHarness.trim().toLowerCase();
      if (!target) return;
      const crossHarness = target !== currentHarness;
      const handoffSummary = crossHarness
        ? buildMidThreadHandoffSummary(structuredRecentTurns ?? [], {
            fromHarness: currentHarness,
            toHarness: target,
            worktreePath: chatSession.cwd,
          })
        : "";
      setPendingSwitch({
        fromHarness: currentHarness,
        toHarness: target,
        toModel: null,
        handoffSummary,
      });
    },
    [chatSession.cwd, currentHarness, structuredRecentTurns],
  );

  const handleConfirmHarnessSwitch = useCallback(
    async (confirmed: MidThreadSwitchRequest) => {
      setSwitchingHarness(true);
      try {
        await onMidThreadSwitch?.(confirmed);
        const crossHarness =
          confirmed.fromHarness.trim().toLowerCase() !== confirmed.toHarness.trim().toLowerCase();
        const nextMode: PaneExecutionMode = {
          mode: "structured",
          harnessId: confirmed.toHarness.trim().toLowerCase(),
          modelId: confirmed.toModel ?? null,
          effort: isStructured ? (activeExecutionMode.effort ?? null) : null,
          threadId: crossHarness ? null : (isStructured ? (activeExecutionMode.threadId ?? null) : null),
        };
        if (!onExecutionModeChange) {
          setLocalExecutionMode(nextMode);
        }
        onExecutionModeChange?.(nextMode);
        setPendingSwitch(null);
      } finally {
        setSwitchingHarness(false);
      }
    },
    [activeExecutionMode, isStructured, onExecutionModeChange, onMidThreadSwitch],
  );

  const handleDropToRawTerminal = useCallback(() => {
    const descriptor = buildDropToPtyDescriptor(
      { ...chatSession, executionMode: activeExecutionMode },
      { recentTurns: structuredRecentTurns },
    );
    handleExecutionModeChange({ mode: "pty" });
    onDropToRawTerminal?.(descriptor);
    onShowTerminal();
  }, [activeExecutionMode, chatSession, handleExecutionModeChange, onDropToRawTerminal, onShowTerminal, structuredRecentTurns]);

  const effectiveHarnessChoices = useMemo<ComposerHarnessChoices | undefined>(() => {
    if (!harnessChoices) return undefined;
    if (!isStructured) return harnessChoices;
    return {
      others: harnessChoices.others,
      onOpen: (id) => handleRequestHarnessSwitch(id),
    };
  }, [handleRequestHarnessSwitch, harnessChoices, isStructured]);

  const dualModeHeaderActions = useMemo(
    () => (
      <>
        <PaneExecutionModeControls
          mode={activeExecutionMode}
          currentHarness={currentHarness}
          availableHarnesses={harnessChoices?.others}
          usage={structuredUsage}
          disabled={switchingHarness}
          onModeChange={handleExecutionModeChange}
          onRequestHarnessSwitch={handleRequestHarnessSwitch}
          onDropToRawTerminal={handleDropToRawTerminal}
        />
        {headerActions}
      </>
    ),
    [
      activeExecutionMode,
      currentHarness,
      handleDropToRawTerminal,
      handleExecutionModeChange,
      handleRequestHarnessSwitch,
      harnessChoices?.others,
      headerActions,
      structuredUsage,
      switchingHarness,
    ],
  );

  const switchBanner = pendingSwitch ? (
    <MidThreadSwitchConfirmation
      request={pendingSwitch}
      worktreePath={chatSession.cwd}
      busy={switchingHarness}
      onCancel={() => setPendingSwitch(null)}
      onConfirm={(confirmed) => void handleConfirmHarnessSwitch(confirmed)}
    />
  ) : undefined;

  useEffect(() => {
    let current = true;
    setIdentity(null);
    setError(null);
    void desktopChatIdentity().then(
      (value) => { if (current) setIdentity(value); },
      (reason: unknown) => {
        if (current) {
          setError(plainError(toIpcError(reason), "Couldn't connect to this session."));
        }
      },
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
    (url: string, meta?: LinkClickMeta) => {
      if (onOpenExternal) {
        onOpenExternal(url, meta);
        return;
      }
      const origin = resolveWorkspaceLinkOrigin(chatSession.workspaceId || null, chatSession.backendSessionId);
      void routeContextualLink(url, {
        source: "chat",
        origin,
        shiftKey: meta?.shiftKey,
        modifierKey: meta?.modifierKey,
      }).catch(() => undefined);
    },
    [chatSession.backendSessionId, chatSession.workspaceId, onOpenExternal],
  );

  if (!identity) return (
    <section className="flex h-full flex-col items-center justify-center gap-3 p-6" aria-live="polite">
      {error ? <ErrorNote error={error} /> : <p>Connecting to this session…</p>}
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
        onOpenMachineSettings={openMachineSettings}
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
        harnessChoices={effectiveHarnessChoices}
        onOpenFile={handleOpenFile}
        onOpenExternal={handleOpenExternal}
        toolCallVisibility={toolCallVisibility}
        announceLevel={announceLevel}
        headerActions={dualModeHeaderActions}
        banner={switchBanner}
      />
    </ChatDensityProvider>
  );
}
