// Seeded mobile chat states for real-browser QA: open /mobile-chat-qa.html?state=<state> (dev server only).
// Chat states: empty|stream|running|long plus CHAT_QA_STATES (chatQaStates.tsx).

import React, { useCallback, useEffect, useMemo, useState } from "react";

import { MobileTopBar, type MobileTopBarAttention } from "../remote/chat/MobileTopBar";
import { MobileSessionSwitcherSheet } from "../remote/chat/MobileSessionSwitcherSheet";
import { MobileOverflowSheet } from "../remote/chat/MobileOverflowSheet";
import { RemoteWorkspaceMirror, type RemoteWorkspaceModel, type RemoteTerminalTabInfo } from "../remote/RemoteSessionList";
import { MobileChatWorkspace } from "../remote/chat/MobileChatWorkspace";
import type { MobileChatMessageProps } from "../remote/chat/MobileChatMessage";
import type { ChatAttachment, ChatWorkItem } from "../remote/chat/MobileChatComponents";
import { MobileKeyDock } from "../components/MobileKeyDock";
import { QA_KEYBOARD_HEIGHT, QaTerminalSurface, chatQaComposerProps, chatQaMessages, seedChatQaAnswerAttachments } from "./chatQaStates";
import { PHONE_HOME_QA_STATES, PhoneHomeQaState, QaSessionStrip, SESSION_STRIP_QA_STATES } from "./phoneHomeQaStates";
import { SIDEBAR_PARITY_QA_STATES, SidebarParityQaState } from "./sidebarParityQa";
import { PHONE_NAV_QA_STATE, PhoneNavQaState } from "./phoneNavQa";
import { BotRosterRail, type SupervisorBotSummary } from "../components/supervisorChat/BotRosterRail";
import {
  createApprovalShelfItem,
  type ApprovalAction,
  type DecisionShelfItem,
} from "../remote/chat/DockedDecisionShelf";
import type { ReferenceFileReceipt } from "../remote/chat/referenceTypes";
import {
  CHAT_ATTACHMENTS_NOT_QUEUEABLE,
  CHAT_OUTBOX_FULL,
} from "../lib/supervisorChatTypes";

const STATE = (() => {
  if (typeof window === "undefined") return "stream";
  return new URLSearchParams(window.location.search).get("state") ?? "stream";
})();

const WORK_ITEMS: ChatWorkItem[] = [
  {
    kind: "thinking",
    text: "I should check how the remote chat frames are decoded before touching the composer, because the envelope parser is the only thing standing between raw escape bytes and a bubble.",
    workKey: "t1",
    source: "prose",
  },
  {
    toolName: "grep",
    summary: "Searched the remote chat modules for the composer props",
    command: "rg -n 'quickActions|onSelectQuickAction' src/remote",
    output: "src/remote/chat/MobileChatComposer.tsx:67:  readonly quickActions?: readonly unknown[];\n0 consumers found",
    status: "success",
    workKey: "t2",
  },
  {
    toolName: "read",
    summary: "Read ui/src/lib/clipboard.ts",
    command: "sed -n '1,40p' ui/src/lib/clipboard.ts",
    output: "export async function writeText(text: string): Promise<boolean> {\n  try {\n    await navigator.clipboard.writeText(text);\n    return true;\n  } catch {\n    return legacyCopy(text);\n  }\n}",
    status: "success",
    workKey: "t3",
  },
  {
    toolName: "bash",
    summary: "Ran bun run test src/remote/chat",
    command: "bun run test src/remote/chat",
    output: "Test Files  4 passed (4)\n     Tests  44 passed (44)",
    status: "success",
    workKey: "t4",
  },
  {
    toolName: "edit",
    summary: "Edited MobileChatWorkspace.tsx",
    output: "write failed: EACCES: permission denied, open 'MobileChatWorkspace.tsx'",
    status: "error",
    workKey: "t5",
  },
  {
    toolName: "write",
    summary: "Wrote the token layer into index.css",
    output: "ok",
    status: "running",
    workKey: "t6",
  },
];

const ATTACHMENTS: ChatAttachment[] = [
  { id: "a1", name: "screenshot-390x844.png", type: "image", url: "/ferryx-icon.png", size: "184 KB" },
  { id: "a2", name: "transcript-frames.log", type: "file", size: "12.4 KB" },
];

const LONG_PROSE = [
  "The transcript poll re-renders the whole turn list every three seconds, which is why the work-row fade mask has to stay composited.",
  "",
  "```ts",
  "const frames = stripControlSequences(raw);",
  "if (!frames) return;",
  "appendBounded(bubble, frames, 12_000);",
  "```",
  "",
  "- The envelope parser drops `replayGap` frames.",
  "- The optimistic user turn is deduplicated by content.",
  "",
  "> Long tool output stays inside a 15rem scroll window instead of pushing the composer off screen.",
].join("\n");

const LONG_TITLE = "feature/mobile-chat-t3-paseo-redesign-long-title-test-string-for-ellipsis-truncat";
const LONG_WORKTREE = "worktree/an-unusually-long-feature-branch-name-for-truncation";
const LONG_DRAFT = [
  "Line 1: Refactoring the mobile chat composer",
  "Line 2: Supporting multi-row layout and auto-expansion",
  "Line 3: Ensuring textarea scrollHeight exceeds clientHeight",
  "Line 4: Verifying toolbar remains docked and visible",
  "Line 5: Checking send and stop buttons within viewport",
  "Line 6: Safe-area padding and bottom keyboard clearance",
].join("\n");

const SEEDED_TABS: RemoteTerminalTabInfo[] = [
  {
    id: "tab-working",
    label: "feat/mobile-chat · work",
    activityState: "working",
    worktreeLabel: "feature/mobile-chat",
    worktreeSlug: "feature/mobile-chat",
  },
  {
    id: "tab-waiting",
    label: "omo · review",
    activityState: "waiting",
    agentType: "omo",
    worktreeLabel: "feature/mobile-chat",
    worktreeSlug: "feature/mobile-chat",
  },
  {
    id: "tab-done",
    label: "cargo test",
    activityState: "done",
    worktreeLabel: "feature/mobile-chat",
    worktreeSlug: "feature/mobile-chat",
  },
  {
    id: "tab-foreign",
    label: "editor",
    worktreeLabel: "hotfix/urgent",
    worktreeSlug: "hotfix/urgent",
  },
  {
    id: "tab-plain",
    label: "zsh",
    worktreeLabel: "feature/mobile-chat",
    worktreeSlug: "feature/mobile-chat",
  },
];

const SEEDED_MODEL: RemoteWorkspaceModel = {
  context: {
    activeTerminal: {
      sessionId: "session-working",
      title: "feat/mobile-chat · work",
    },
    activeTabId: "tab-working",
    workspaceId: "maho-workspace",
    worktreeSlug: "feature/mobile-chat",
    worktreeLabel: "feature/mobile-chat",
    terminalTabs: SEEDED_TABS,
  },
  options: [
    {
      workspaceId: "maho-workspace",
      worktreeSlug: "feature/mobile-chat",
      worktreeLabel: "feature/mobile-chat",
      sessionId: "session-working",
      tabId: "tab-working",
      sessionLabel: "feat/mobile-chat · work",
    },
    {
      workspaceId: "maho-workspace",
      worktreeSlug: "feature/mobile-chat",
      worktreeLabel: "feature/mobile-chat",
      sessionId: "session-waiting",
      tabId: "tab-waiting",
      sessionLabel: "omo · review",
      agentType: "omo",
    },
    {
      workspaceId: "maho-workspace",
      worktreeSlug: "root",
      worktreeLabel: "root",
    },
  ],
};

function buildMessages(state: string): MobileChatMessageProps[] {
  const base: MobileChatMessageProps[] = [
    {
      id: "user-1",
      role: "user",
      content: "Polish the mobile chat view: tokens, a11y, motion. Review it until you find nothing left.",
      timestamp: Date.now() - 240_000,
    },
    {
      id: "assistant-2",
      role: "assistant",
      content: [
        "I audited the phone surface and found the defects in three groups.",
        "",
        "1. **Token layer** — every chat file hardcodes the T3 palette while the neighbouring host drawer already uses semantic tokens.",
        "2. **Accessibility** — the `+`, send and stop controls carry no accessible name.",
        "3. **Motion** — the drawer animates its height and the scroll pill bounces forever.",
        "",
        "```md",
        "DESIGN.md §1: no color, size, spacing, or motion value may appear",
        "in a component unless it traces back to a token named here.",
        "```",
      ].join("\n"),
      timestamp: Date.now() - 200_000,
      durationLabel: "1m 30s",
      toolCalls: WORK_ITEMS.slice(0, 4),
      attachments: [ATTACHMENTS[1]],
    },
    {
      id: "assistant-3",
      role: "assistant",
      content: "I need your approval before I rewrite the shared token layer, since the desktop shell reads the same `:root` block.",
      timestamp: Date.now() - 120_000,
    },
  ];

  if (state === "empty") return [];
  if (state === "running") {
    return [
      ...base.slice(0, 2),
      {
        id: "assistant-4",
        role: "assistant",
        content: "",
        timestamp: Date.now() - 8_000,
        durationLabel: "12s",
        toolCalls: WORK_ITEMS.slice(4),
        activityState: "running_tool",
      },
    ];
  }
  if (state === "long") {
    return [
      base[0],
      {
        id: "assistant-5",
        role: "assistant",
        content: `${LONG_PROSE}\n\n${LONG_PROSE}`,
        timestamp: Date.now() - 60_000,
        durationLabel: "4m 12s",
        toolCalls: [...WORK_ITEMS, ...WORK_ITEMS, ...WORK_ITEMS.slice(0, 2)].map((item, index) => ({
          ...item,
          workKey: `${(item as { workKey?: string }).workKey ?? "w"}-${index}`,
        })),
        attachments: ATTACHMENTS,
      },
    ];
  }
  return base;
}

const PSL_QA_BOTS: readonly SupervisorBotSummary[] = [
  {
    supervisorId: "bot-alpha",
    name: "Alpha Bot",
    hostLabel: "maho-mac",
    runningCount: 2,
    waitingCount: 1,
    reachable: true,
  },
  {
    supervisorId: "bot-beta",
    name: "Beta Bot",
    hostLabel: "linux-dev",
    runningCount: 0,
    waitingCount: 3,
    reachable: false,
  },
];

const PSL_QA_STAGED_FILES: readonly ReferenceFileReceipt[] = [
  {
    receipt: {
      hostId: "maho-mac",
      attachmentId: "psl-att-1",
      sha256: "a".repeat(64),
      sizeBytes: 188_416,
      mediaType: "image/png",
    },
    displayName: "screenshot-390x844.png",
    mentionText: "@screenshot-390x844.png",
  },
];

const PslUnificationQaState: React.FC = () => {
  const [activeBotId, setActiveBotId] = useState<string>("bot-alpha");
  const [isRunning, setIsRunning] = useState<boolean>(true);
  const [draft, setDraft] = useState<string>("Keep this draft intact offline");
  const [stagedFiles, setStagedFiles] = useState<readonly ReferenceFileReceipt[]>(PSL_QA_STAGED_FILES);
  const [attachError, setAttachError] = useState<string | null>(null);
  const [shelfActionResult, setShelfActionResult] = useState<string | null>(null);
  const [outboxFull, setOutboxFull] = useState<boolean>(true);
  const [messages, setMessages] = useState<MobileChatMessageProps[]>(() => [
    {
      id: "psl-user-1",
      role: "user",
      content: "Check the remote build host gates and summarize any waiting decisions.",
      timestamp: Date.now() - 60_000,
    },
    {
      id: "psl-assistant-1",
      role: "assistant",
      content: "Running the Linux gate checks now. I will pause once the approval below is accepted.",
      timestamp: Date.now() - 12_000,
      durationLabel: "18s",
      activityState: isRunning ? "thinking" : undefined,
    },
  ]);

  const activeBot = PSL_QA_BOTS.find((b) => b.supervisorId === activeBotId) ?? PSL_QA_BOTS[0]!;
  const renderedMessages = useMemo(
    () =>
      messages.map((message) =>
        message.id === "psl-assistant-1"
          ? { ...message, activityState: isRunning ? ("thinking" as const) : undefined }
          : message,
      ),
    [isRunning, messages],
  );

  const decisionCards: readonly DecisionShelfItem[] = useMemo(() => {
    if (shelfActionResult !== null) return [];
    return [
      createApprovalShelfItem("psl-decision-1", "Allow remote gate run?", {
        description: "Run cargo clippy and unit tests on linux-dev.",
        onAction: (action: ApprovalAction) => {
          setShelfActionResult(action);
        },
      }),
    ];
  }, [shelfActionResult]);

  const handleSend = useCallback(
    (text: string): boolean => {
      if (stagedFiles.length > 0) {
        setAttachError(
          `${CHAT_ATTACHMENTS_NOT_QUEUEABLE}: Attachments can't be queued while offline. Your draft and attachments are kept.`,
        );
        return false;
      }
      setMessages((prev) => [
        ...prev,
        { id: `psl-user-${Date.now()}`, role: "user", content: text, timestamp: Date.now() },
      ]);
      return true;
    },
    [stagedFiles.length],
  );

  return (
    <div
      className="remote-app-root h-[100dvh] w-full bg-chat-screen flex flex-col overflow-hidden"
      data-testid="psl-unification-qa"
    >
      <div className="shrink-0 border-b border-chat-border bg-chat-surface px-2 pt-2">
        <div className="flex items-center justify-between gap-2 pb-1">
          <span className="truncate text-sm font-medium text-chat-foreground" data-testid="psl-active-bot-name">
            {activeBot.name}
          </span>
          <span className="shrink-0 text-xs text-chat-foreground-tertiary" data-testid="psl-active-bot-host">
            {activeBot.hostLabel}
          </span>
        </div>
        <BotRosterRail
          bots={PSL_QA_BOTS}
          activeBotId={activeBotId}
          onSelectBot={(id) => {
            setActiveBotId(id);
          }}
          variant="mobile"
        />
      </div>

      {outboxFull ? (
        <div
          role="alert"
          data-testid="outbox-full-banner"
          className="shrink-0 flex flex-wrap items-center justify-between gap-2 border-b border-chat-border bg-chat-surface-raised px-3 py-2 text-xs text-chat-foreground"
        >
          <span className="min-w-0 flex-1">
            {CHAT_OUTBOX_FULL}: Too many messages are waiting to be delivered. Discard one or wait for the supervisor to come back.
          </span>
          <button
            type="button"
            data-testid="outbox-full-dismiss"
            onClick={() => setOutboxFull(false)}
            className="shrink-0 rounded-md border border-chat-border px-2.5 py-1 text-xs font-medium text-chat-foreground hover:bg-chat-surface-hover"
          >
            Dismiss
          </button>
        </div>
      ) : null}

      {shelfActionResult ? (
        <div
          role="status"
          data-testid="psl-shelf-result"
          className="shrink-0 border-b border-chat-border bg-chat-surface px-3 py-1.5 text-xs text-chat-foreground-secondary"
        >
          Decision handled: {shelfActionResult}
        </div>
      ) : null}

      <div className="flex-1 min-h-0 w-full">
        <MobileChatWorkspace
          showHeader={false}
          headerTitle={activeBot.name}
          headerSubtitle={activeBot.hostLabel ?? undefined}
          workspaceLabel="ferryx"
          worktreeLabel="feat/psl-chat-ui-unification"
          messages={renderedMessages}
          isRunning={isRunning}
          activityState={isRunning ? "thinking" : undefined}
          onStopExecution={() => setIsRunning(false)}
          onSendMessage={handleSend}
          draft={draft}
          onDraftChange={setDraft}
          stagedFiles={stagedFiles}
          onRemoveStagedFile={(attachmentId) =>
            setStagedFiles((prev) => prev.filter((item) => item.receipt.attachmentId !== attachmentId))
          }
          attachError={attachError}
          decisionCards={decisionCards}
        />
      </div>
    </div>
  );
};

export const MobileChatQaHarness: React.FC = () => {
  // The visual QA script waits on this flag instead of a fixed delay.
  useEffect(() => {
    document.documentElement.dataset.qaReady = "true";
  }, []);
  // The prompt card's answer attachments live in a module store keyed by the card's own key, so
  // the seed runs once after mount and the card's own subscription redraws the attach row.
  useEffect(() => {
    seedChatQaAnswerAttachments(STATE);
  }, []);
  if (STATE === "psl-unification") {
    return <PslUnificationQaState />;
  }
  if ((PHONE_HOME_QA_STATES as readonly string[]).includes(STATE)) {
    return <PhoneHomeQaState state={STATE} model={SEEDED_MODEL} />;
  }
  if ((SIDEBAR_PARITY_QA_STATES as readonly string[]).includes(STATE)) {
    return <SidebarParityQaState state={STATE} model={SEEDED_MODEL} />;
  }
  if (STATE === PHONE_NAV_QA_STATE) return <PhoneNavQaState />;
  return <ChatQaHarness />;
};

const sessionStrip = (SESSION_STRIP_QA_STATES as readonly string[]).includes(STATE);

const ChatQaHarness: React.FC = () => {
  const seeded = useMemo(
    () => [...(chatQaMessages(STATE) ?? buildMessages(STATE))],
    [],
  );
  const [messages, setMessages] = useState<MobileChatMessageProps[]>(seeded);
  const [isRunning, setIsRunning] = useState(STATE === "running");
  const [pickerOpen, setPickerOpen] = useState(STATE === "drawer-open");
  const [switcherOpen, setSwitcherOpen] = useState(STATE === "switcher-open");
  const [menuOpen, setMenuOpen] = useState(STATE === "menu-open");
  const [viewMode, setViewMode] = useState<"chat" | "terminal">(
    STATE === "terminal-mode" || STATE === "terminal-dock" ? "terminal" : "chat"
  );
  const composerState = useMemo(() => chatQaComposerProps(STATE), []);
  // A state that seeds a draft (chips, citation, unsaved) must own it here: the workspace treats
  // a `draft` prop as controlled, so without an owner the composer would ignore every keystroke
  // the capture script types into it.
  const [draft, setDraft] = useState<string | undefined>(() => composerState.draft);

  const attention: MobileTopBarAttention | null =
    STATE === "topbar-attention"
      ? {
          label: "omo · review",
          count: 3,
          ariaLabel: "First waiting: omo · review, 3 waiting",
          disabled: false,
          onPress: () => undefined,
        }
      : null;

  const title = STATE === "topbar-long-title" ? LONG_TITLE : "ferryx";
  const contextLabel =
    STATE === "topbar-long-title"
      ? LONG_WORKTREE
      : "maho-workspace · feature/mobile-chat";

  const handleSend = useCallback((text: string) => {
    setMessages((prev) => [
      ...prev,
      { id: `user-${Date.now()}`, role: "user" as const, content: text, timestamp: Date.now() },
    ]);
  }, []);

  return (
    <div
      className="remote-app-root h-[100dvh] w-full bg-chat-screen flex flex-col"
      data-qa-keyboard={STATE === "keyboard-open" ? "open" : undefined}
      style={STATE === "keyboard-open" ? { height: `calc(100dvh - ${QA_KEYBOARD_HEIGHT})` } : undefined}
    >
      <div className="w-full">
        <MobileTopBar
          title={title}
          activityState={
            STATE === "running"
              ? "working"
              : STATE === "topbar-attention"
              ? "waiting"
              : null
          }
          contextLabel={contextLabel}
          hostBadge={{
            label: "maho-mac",
            transport: "ssh",
            ariaLabel: "Connection: SSH",
          }}
          pickerOpen={pickerOpen}
          onTogglePicker={() => setPickerOpen((open) => !open)}
          attention={attention}
          viewMode={viewMode}
          onViewModeChange={setViewMode}
          sessionCount={5}
          switcherOpen={switcherOpen}
          onOpenSwitcher={() => setSwitcherOpen(true)}
          menuOpen={menuOpen}
          onOpenMenu={() => setMenuOpen(true)}
          onBack={sessionStrip ? () => undefined : undefined}
        />
      </div>
      {sessionStrip ? <QaSessionStrip state={STATE} /> : null}

      <RemoteWorkspaceMirror
        model={SEEDED_MODEL}
        pending={null}
        selectorOpen={pickerOpen}
        onSelectorOpenChange={setPickerOpen}
        onSelect={() => setPickerOpen(false)}
        onCreateTerminal={() => setPickerOpen(false)}
        onCreateWorktree={() => setPickerOpen(false)}
      >
      {viewMode === "terminal" ? (
        <div className="flex min-h-0 w-full flex-1 flex-col">
          <QaTerminalSurface />
          {STATE === "terminal-dock" ? <MobileKeyDock onSendKey={() => undefined} /> : null}
        </div>
      ) : (
        <div className="flex-1 min-h-0 w-full">
          <MobileChatWorkspace
            showHeader={false}
            headerTitle={title}
            headerSubtitle={contextLabel}
            workspaceLabel="maho-workspace"
            worktreeLabel={STATE === "topbar-long-title" ? LONG_WORKTREE : "feature/mobile-chat"}
            onBack={() => undefined}
            messages={messages}
            warnings={
              STATE === "stream"
                ? ["older history is not available for paired-host sessions; showing the most recent messages"]
                : undefined
            }
            isRunning={isRunning}
            onSendMessage={handleSend}
            onStopExecution={() => setIsRunning(false)}
            {...composerState}
            /* After the spread: a seeded draft (chips, citation) stays controlled here so the
               capture script's typing lands in the box instead of being ignored. */
            draft={STATE === "long" ? LONG_DRAFT : draft}
            onDraftChange={setDraft}
          />
        </div>
      )}
      </RemoteWorkspaceMirror>

      <MobileSessionSwitcherSheet
        open={switcherOpen}
        onOpenChange={setSwitcherOpen}
        tabs={SEEDED_TABS}
        activeTabId="tab-working"
        worktreeLabel="feature/mobile-chat"
        onSelectTab={() => setSwitcherOpen(false)}
        onNewTerminal={() => setSwitcherOpen(false)}
      />

      <MobileOverflowSheet
        open={menuOpen}
        onOpenChange={setMenuOpen}
        onNewTerminal={() => setMenuOpen(false)}
        onNewWorktree={() => setMenuOpen(false)}
        onOpenMachines={() => setMenuOpen(false)}
        onSignOut={() => setMenuOpen(false)}
        connectionLabel="SSH · maho-mac"
        buildStamp="v2026.1012.0"
      />
    </div>
  );
};
