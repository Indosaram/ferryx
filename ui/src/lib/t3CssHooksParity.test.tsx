import { cleanup, render, screen, waitFor } from "@testing-library/react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { Sidebar } from "../components/Sidebar";
import { SettingsDialog } from "../components/SettingsDialog";
import { DesktopChatPane } from "../components/DesktopChatPane";
import { StructuredChatPane } from "../remote/chat/structured/StructuredChatPane";
import { FilePreviewText } from "../components/FilePreviewText";
import { FilePreviewPane } from "../components/FilePreviewPane";
import { TabBar } from "../components/TabBar";
import { RemoteDesktopStatsOverlay } from "../components/RemoteDesktopStatsOverlay";
import { DropdownMenu, DropdownMenuContent, DropdownMenuItem, DropdownMenuTrigger } from "../components/ui/dropdown-menu";
import { Select, SelectContent, SelectItem, SelectTrigger, SelectValue } from "../components/ui/select";
import { Dialog, DialogContent, DialogTitle } from "../components/ui/dialog";
import { Input } from "../components/ui/input";
import { Switch } from "../components/ui/switch";
import { Button } from "../components/ui/button";
import { THEME_CSS_HOOKS } from "./themeCss";
import { applyAppearanceSettings, DEFAULT_APPEARANCE_SETTINGS } from "./appearanceSettings";
import { CURATED_THEMES, themeDefinitionToDocument } from "./themePalettes";
import { desktopChatTransportFrom } from "./desktopChat";
import { structuredChatTransportFrom } from "./structuredChatTransport";
import { createFilePreviewController, type FilePreviewController } from "./filePreview";
import { FILE_PREVIEW_COMMANDS, type FilePreviewPayload } from "./filePreviewTypes";

// Panes look their controller up in the tab registry. The Chromium gate
// (theme-css-security-qa.mjs) swaps the same lookup for this global map.
vi.mock("./filePreviewTabRegistry", () => ({
  getFilePreview: (id: string) => (globalThis as { __themeQaFilePreviews?: Map<string, unknown> }).__themeQaFilePreviews?.get(id) ?? null,
  retainFilePreview: () => { throw new Error("theme QA previews are pre-opened"); },
  subscribeFilePreviews: () => () => undefined,
}));

const noop = () => {};
const ok = <T,>(data: T) => ({ ok: true as const, data });
const transport = desktopChatTransportFrom({
  history: async () => ok({ source: "claude-transcript", availability: "native", turns: [
    { id: "u", role: "user", parts: [{ kind: "text", text: "HOOK_USER" }] },
    { id: "a", role: "assistant", parts: [{ kind: "text", text: "HOOK_ASSISTANT\n```ts\nconst a = 1;\n```" }] },
  ], hasMore: false, generation: "g1" }),
  prompt: async () => ok({ prompt: null, screenRevision: null }),
  submit: async () => ok(null), stop: async () => ok(null), answer: async () => ok(null), resolvePrompt: async () => ok(null),
});
const structured = structuredChatTransportFrom(async (request) => {
  const reply = (body: unknown) => ({ status: 200, body });
  switch (request.op) {
    case "listSessions": return reply([{ sessionId: "sc1", provider: "codex", cwd: "/repo", state: "running", settings: {} }]);
    case "capabilities": return reply({ steer: false, rollback: false, permissionModes: [], models: [], slashCommands: [] });
    case "history": case "events": return reply({ parts: [
      { seq: 1, tsMs: 1, turnId: "t", type: "userMessage", text: "STRUCTURED_HOOK_USER" },
      { seq: 2, tsMs: 2, turnId: "t", type: "assistantMessage", text: "STRUCTURED_HOOK_ASSISTANT" },
    ], nextSeq: 2 });
    case "commands": return reply([]);
    case "tree": return reply({ nodes: [] });
    case "stats": return reply({ turns: 0, totalTokens: 0, inputTokens: 0, outputTokens: 0 });
    default: throw new Error(`Unexpected structured operation: ${request.op}`);
  }
});

const QA_NOTEBOOK = JSON.stringify({ nbformat: 4, metadata: {}, cells: [
  { cell_type: "markdown", source: "# Notebook heading\n\nSee [docs](https://example.com/docs) and `inline` code." },
  { cell_type: "code", execution_count: 1, source: "print('hello')", outputs: [{ output_type: "stream", name: "stdout", text: "hello\n" }] },
  { cell_type: "code", execution_count: 2, source: "1 / 0", outputs: [{ output_type: "error", ename: "ZeroDivisionError", evalue: "division by zero", traceback: ["ZeroDivisionError: division by zero"] }] },
  { cell_type: "raw", source: "raw cell" },
] });
const filePreviews = new Map<string, FilePreviewController>();
(globalThis as { __themeQaFilePreviews?: Map<string, FilePreviewController> }).__themeQaFilePreviews = filePreviews;
for (const [previewId, displayName, text] of [["qa-notebook", "analysis.ipynb", QA_NOTEBOOK], ["qa-text", "notes.txt", "plain text preview\nsecond line"]]) {
  const payload: FilePreviewPayload = { handle: `h-${previewId}`, displayName, kind: "text", byteLength: text.length, encoding: "utf-8",
    mediaType: null, mediaUrl: null, text, lineCount: text.split("\n").length, target: null, resolvedPath: `/repo/${displayName}` };
  const controller = createFilePreviewController({ ownerId: previewId,
    invoke: async <T,>(command: string) => (command === FILE_PREVIEW_COMMANDS.open ? payload : null) as T });
  void controller.open({ leafId: previewId, sessionId: previewId, backendSessionId: "be", workspaceId: null },
    { path: `/repo/${displayName}`, backendSessionId: "be", line: null, col: null });
  filePreviews.set(previewId, controller);
}

function Surfaces() {
  return <>
    <Sidebar worktrees={[{ path: "/repo/main", head: "abc", branch: "refs/heads/main", bare: false, detached: false, locked: null, prunable: null }]}
      projects={[{ workspaceId: "hooks", repoRoot: "/repo", gitRoot: "/repo" }]} activeProjectId="hooks" activePath="/repo/main" agents={[]}
      onSelectWorktree={noop} onCreateWorktree={noop} />
    <DesktopChatPane session={{ id: "hooks", cwd: "/repo", workspaceId: "hooks", worktree: null, backendSessionId: "be", lifecycle: "running", ownerId: "owner", daemonEpoch: "1", agentType: "claude" }}
      visible pollMs={0} transport={transport} identity={{ hostId: "local" }} onViewTerminal={noop} />
    <StructuredChatPane transport={structured} sessionId="sc1" pollMs={0} />
    <SettingsDialog open onClose={noop} initialSection="chat" />
    <FilePreviewText payload={{ handle: "h", displayName: "README.md", kind: "markdown", byteLength: 20, encoding: "utf-8", mediaType: null, mediaUrl: null,
      text: "# Preview\n\n```ts\nconst preview = 1;\n```", lineCount: 6, target: null, resolvedPath: null }} generation={1}
      onReload={noop} onExternalOpen={noop} onFailure={noop} target={null} sourceMode={false} onSourceModeChange={noop} markdown={null} />
    <div data-qa-surface="notebook-pane" style={{ height: 480 }}>
      <FilePreviewPane previewId="qa-notebook" path="/repo/analysis.ipynb" backendSessionId="be" line={null} col={null} workspaceId={null} />
    </div>
    <div data-qa-surface="text-pane" style={{ height: 160 }}>
      <FilePreviewPane previewId="qa-text" path="/repo/notes.txt" backendSessionId="be" line={null} col={null} workspaceId={null} />
    </div>
    <TabBar tabs={[{ id: "qa-tab", label: "QA tab", sessionId: "qa-session" }]} activeTabId="qa-tab" onActivate={noop} onClose={noop} onAdd={noop} />
    <div data-qa-surface="stats-overlay" style={{ position: "relative", height: 240 }}>
      <RemoteDesktopStatsOverlay rdSessionId="hooks" open visible />
    </div>
    <Dialog open modal={false}><DialogContent><DialogTitle>Hook primitives</DialogTitle><Button>Hook button</Button><Input aria-label="Hook input" /><Switch aria-label="Hook switch" /></DialogContent></Dialog>
    <DropdownMenu open modal={false}><DropdownMenuTrigger>Hook menu</DropdownMenuTrigger><DropdownMenuContent><DropdownMenuItem>Hook action</DropdownMenuItem></DropdownMenuContent></DropdownMenu>
    <Select open value="hooks"><SelectTrigger aria-label="Hook select"><SelectValue /></SelectTrigger><SelectContent><SelectItem value="hooks">Hooks</SelectItem></SelectContent></Select>
  </>;
}

afterEach(() => { cleanup(); localStorage.clear(); applyAppearanceSettings(DEFAULT_APPEARANCE_SETTINGS); vi.restoreAllMocks(); });

const HARDCODED_PALETTE = /(?:^|[\s:])(?:bg|text|border|from|to|via|ring|divide)-(?:zinc|neutral|gray|slate|stone|sky|red)-\d/;

function semanticClasses(element: Element) {
  return [element, ...element.querySelectorAll("*")].filter((node) => HARDCODED_PALETTE.test(node.getAttribute("class") ?? ""))
    .map((node) => node.getAttribute("class"));
}

describe("T3 stable CSS hooks on production surfaces", () => {
  it.each(["light", "dark", "custom"] as const)("keeps every advertised hook mounted and readable in %s", async (mode) => {
    const custom = themeDefinitionToDocument(CURATED_THEMES[0]);
    applyAppearanceSettings({ ...DEFAULT_APPEARANCE_SETTINGS, theme: mode === "light" ? "light" : "dark",
      customThemes: mode === "custom" ? [custom] : [], activeCustomThemeId: mode === "custom" ? custom.id : null });
    render(<Surfaces />);
    await screen.findByText("HOOK_USER");
    await screen.findByText("STRUCTURED_HOOK_ASSISTANT");
    await waitFor(() => {
      for (const { selector } of THEME_CSS_HOOKS) {
        const elements = [...document.querySelectorAll<HTMLElement>(selector)];
        expect(elements.length, selector).toBeGreaterThan(0);
        expect(elements.some((element) => {
          const style = getComputedStyle(element);
          return style.display !== "none" && style.visibility !== "hidden" && (style.opacity === "" || Number(style.opacity) > 0) && !element.hidden;
        }), `${selector} readable`).toBe(true);
      }
    });
    expect(screen.getByTestId("tab-strip")).toBeInTheDocument();
    expect(screen.getByTestId("remote-desktop-stats-overlay")).toBeInTheDocument();

    const notebook = await screen.findByTestId("file-preview-notebook");
    const textPreview = document.querySelector<HTMLElement>('[data-qa-surface="text-pane"] [data-testid="file-preview-text"]')!;
    expect(textPreview).toBeInTheDocument();
    expect(textPreview).toHaveTextContent("plain text preview");
    const panes = screen.getAllByTestId("file-preview-pane");
    expect(panes).toHaveLength(2);
    expect(notebook).toHaveClass("bg-background", "text-foreground");
    const [markdownCell, codeCell, , rawCell] = screen.getAllByTestId("notebook-cell");
    expect(markdownCell).toHaveClass("text-foreground");
    expect(codeCell).toHaveClass("bg-card", "border-border");
    expect(rawCell).toHaveClass("border-border");
    expect(screen.getByTestId("notebook-link")).toHaveClass("text-primary");
    expect(screen.getByTestId("notebook-output-error")).toHaveClass("bg-destructive/10", "border-destructive/40");
    expect(screen.getByText("Notebook heading")).toHaveClass("text-foreground");
    expect(textPreview).toHaveClass("bg-card", "text-foreground");
    expect(screen.getByTestId("tab-strip")).toHaveClass("bg-card", "border-border");
    expect(screen.getByTestId("remote-desktop-stats-overlay")).toHaveClass("bg-background/85", "text-foreground", "border-border");
    for (const surface of [...panes, screen.getByTestId("tab-strip"), screen.getByTestId("remote-desktop-stats-overlay")]) {
      expect(semanticClasses(surface), surface.getAttribute("data-testid") ?? "surface").toEqual([]);
      expect(getComputedStyle(surface).display).not.toBe("none");
    }
    expect(document.documentElement.dataset.theme).toBe(mode === "light" ? "light" : "dark");
    // jsdom has no layout: real non-zero bounding boxes and computed colors are
    // asserted by theme-css-security-qa.mjs in Chromium, not fabricated here.
  });
});
