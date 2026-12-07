import { useCallback, useState } from "react";
import ReactDOM from "react-dom/client";

import "../index.css";
import { TerminalSplitView } from "../components/TerminalSplitView";
import { createMailPaneContent, createRemoteDesktopPaneContent, createTerminalPaneContent, type LayoutState, type PaneContent, type TerminalSession } from "../lib/types";
import { layoutReducer, normalizeLayout } from "../state/layout";

/**
 * Browser-rendered QA harness for pane maximize/restore. It mounts the REAL
 * TerminalSplitView over the REAL layout reducer and clicks the REAL toolbar toggle, so the
 * screenshots show shipped rendering of the state this feature changes. Native panes (terminal,
 * remote desktop) render no live surface in a plain browser, which disqualifies this page as
 * native evidence; the split/hide/restore geometry it does prove.
 */

const qaSession: TerminalSession = {
  id: "sess-qa",
  cwd: "/repo/ferryx",
  worktreePath: "/repo/ferryx",
  workspaceId: "qa-ws",
  worktree: null,
  backendSessionId: "backend-qa",
  lifecycle: "working",
  providerSession: null,
};

const KINDS = ["mail", "browser", "remoteDesktop"] as const;
type Kind = (typeof KINDS)[number];

function paneContent(kind: Kind): PaneContent {
  if (kind === "mail") return createMailPaneContent();
  if (kind === "remoteDesktop") return createRemoteDesktopPaneContent("host-qa");
  return { kind: "browser", browserId: "browser-qa", url: "https://example.com", loading: false };
}

/** A terminal pane beside one non-terminal pane of the requested kind. */
function buildLayout(kind: Kind): LayoutState {
  return normalizeLayout({
    tabs: [{ id: "tab-qa", label: "qa", sessionId: qaSession.id }],
    activeTabId: "tab-qa",
    tabGroups: { g: { id: "g", tabIds: ["tab-qa"], activeTabId: "tab-qa" } },
    tabGroupLayout: { type: "group", groupId: "g" },
    focusedGroupId: "g",
    layoutsByTabId: {
      "tab-qa": {
        root: {
          type: "split",
          direction: "horizontal",
          first: { type: "leaf", leafId: "leaf-term" },
          second: { type: "leaf", leafId: "leaf-other" },
          ratio: 0.5,
        },
        activeLeafId: "leaf-term",
        expandedLeafId: null,
        sessionIdsByLeafId: { "leaf-term": qaSession.id, "leaf-other": "" },
        contentsByLeafId: {
          "leaf-term": createTerminalPaneContent(qaSession.id),
          "leaf-other": paneContent(kind),
        },
      },
    },
  });
}

function Harness() {
  const [kind, setKind] = useState<Kind>("mail");
  const [layout, setLayout] = useState<LayoutState>(() => buildLayout("mail"));

  const pick = useCallback((next: Kind) => {
    setKind(next);
    setLayout(buildLayout(next));
  }, []);

  const onTogglePaneExpanded = useCallback((tabId: string, leafId: string) => {
    setLayout((prev) => layoutReducer(prev, { type: "TOGGLE_PANE_EXPANDED", tabId, leafId }));
  }, []);

  const onSplitWithMail = useCallback((tabId: string, leafId: string, direction: "horizontal" | "vertical") => {
    setLayout((prev) => layoutReducer(prev, { type: "SPLIT_PANE", tabId, targetLeafId: leafId, direction, content: createMailPaneContent() }));
  }, []);

  const onSplitWithBrowser = useCallback((tabId: string, leafId: string, direction: "horizontal" | "vertical") => {
    setLayout((prev) =>
      layoutReducer(prev, {
        type: "SPLIT_PANE",
        tabId,
        targetLeafId: leafId,
        direction,
        content: { kind: "browser", browserId: `browser-split-${Date.now()}`, url: "https://example.com", loading: false },
      }),
    );
  }, []);

  const onSplitWithRemoteDesktop = useCallback((tabId: string, leafId: string, direction: "horizontal" | "vertical") => {
    setLayout((prev) =>
      layoutReducer(prev, {
        type: "SPLIT_PANE",
        tabId,
        targetLeafId: leafId,
        direction,
        content: createRemoteDesktopPaneContent("host-qa-split"),
      }),
    );
  }, []);

  const expandedLeafId = layout.layoutsByTabId["tab-qa"]?.expandedLeafId ?? null;

  return (
    <div className="flex h-screen flex-col bg-background text-foreground">
      <header className="flex shrink-0 items-center gap-2 border-b border-border px-3 py-2 text-xs">
        <span className="font-semibold">Pane maximize QA</span>
        {KINDS.map((k) => (
          <button
            key={k}
            type="button"
            data-testid={`qa-kind-${k}`}
            data-active={k === kind ? "true" : undefined}
            className={`rounded px-2 py-1 ${k === kind ? "bg-accent text-accent-foreground" : "hover:bg-accent/60"}`}
            onClick={() => pick(k)}
          >
            {k}
          </button>
        ))}
        <button
          type="button"
          data-testid="qa-reset"
          className="ml-auto rounded px-2 py-1 hover:bg-accent/60"
          onClick={() => pick(kind)}
        >
          reset
        </button>
        <span data-testid="qa-expanded-leaf" className="font-mono text-muted-foreground">
          expanded={expandedLeafId ?? "none"}
        </span>
      </header>
      <div className="min-h-0 flex-1">
        <TerminalSplitView
          layout={layout}
          sessions={{ [qaSession.id]: qaSession }}
          onTogglePaneExpanded={onTogglePaneExpanded}
          onSplitWithMail={onSplitWithMail}
          onSplitWithBrowser={onSplitWithBrowser}
          onSplitWithRemoteDesktop={onSplitWithRemoteDesktop}
        />
      </div>
    </div>
  );
}

ReactDOM.createRoot(document.getElementById("root")!).render(<Harness />);
