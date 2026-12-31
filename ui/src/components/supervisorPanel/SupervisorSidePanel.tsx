// Unified responsive inspector panel for Supervisor surfaces:
// - `>=1024px`: persistent push drawer (`localStorage` key `ferryx.supervisor.sidePanelOpen`,
//   hydration-safe initial render)
// - `<1024px` (or `forceSheet`): `MobileSheet` overlay with `inert`, `Escape`, and focus restore
// Hosts three tabs: `Activity`, `Memory`, and `Harnesses`.
import { Activity, Brain, Cpu, Trash2, X } from "lucide-react";
import { useCallback, useEffect, useRef, useState, type ReactNode } from "react";

import { cn } from "../../lib/cn";
import type { SupervisorChatClient } from "../../lib/supervisorChat";
import { isSupervisorConnectionFailure, useReconnectRetry } from "../../lib/supervisorConnection";
import type { HarnessView, McpAuthScheme, McpServerView } from "../../lib/supervisorChatTypes";
import { MobileSheet } from "../../remote/chat/MobileSheet";
import { errorDetail, plainError, type PlainError } from "../../lib/userFacingError";
import { ErrorNote } from "../ui/ErrorNote";
import { SyncedMemoryDrawer } from "../supervisorChat/SyncedMemoryDrawer";
import { SupervisorReconnecting } from "./SupervisorReconnecting";

import { tr } from "../../mail/app/i18n/language";
export const SUPERVISOR_SIDE_PANEL_STORAGE_KEY = "ferryx.supervisor.sidePanelOpen";
export const SUPERVISOR_SIDE_PANEL_BREAKPOINT_PX = 1024;

export type SupervisorSidePanelTab = "activity" | "memory" | "harnesses";

function isDesktopMediaWide(): boolean {
  return (
    typeof window !== "undefined" &&
    typeof window.matchMedia === "function" &&
    window.matchMedia(`(min-width: ${SUPERVISOR_SIDE_PANEL_BREAKPOINT_PX}px)`).matches
  );
}

function readStoredSidePanelOpen(): boolean {
  if (typeof window === "undefined") return false;
  try {
    return window.localStorage.getItem(SUPERVISOR_SIDE_PANEL_STORAGE_KEY) === "true";
  } catch {
    return false;
  }
}

function writeStoredSidePanelOpen(open: boolean): void {
  if (typeof window === "undefined") return;
  try {
    window.localStorage.setItem(SUPERVISOR_SIDE_PANEL_STORAGE_KEY, open ? "true" : "false");
  } catch {
    // Ignore storage quota or private-mode failures.
  }
}

/**
 * Hydration-safe open state for the responsive desktop push drawer.
 * Initial render is always `false` to prevent SSR/hydration mismatches, then restores the
 * `ferryx.supervisor.sidePanelOpen` preference on mount when the viewport is `>=1024px`.
 */
export function useSupervisorSidePanelOpen(options: { readonly persist?: boolean } = {}) {
  const persist = options.persist ?? true;
  const [open, setOpenState] = useState(false);

  useEffect(() => {
    if (!persist) return;
    if (isDesktopMediaWide() && readStoredSidePanelOpen()) {
      setOpenState(true);
    }
  }, [persist]);

  const setOpen = useCallback(
    (next: boolean | ((prev: boolean) => boolean)) => {
      setOpenState((prev) => {
        const resolved = typeof next === "function" ? next(prev) : next;
        if (persist) writeStoredSidePanelOpen(resolved);
        return resolved;
      });
    },
    [persist],
  );

  return [open, setOpen] as const;
}

export interface SupervisorSidePanelProps {
  readonly open: boolean;
  readonly onOpenChange: (open: boolean) => void;
  readonly activeTab?: SupervisorSidePanelTab;
  readonly onTabChange?: (tab: SupervisorSidePanelTab) => void;
  readonly defaultTab?: SupervisorSidePanelTab;
  readonly client?: SupervisorChatClient | null;
  readonly activityContent?: ReactNode;
  readonly projectBinding?: string | null;
  readonly threadId?: string | null;
  readonly computerLabel?: string;
  readonly readOnly?: boolean;
  readonly containerWidth?: number | null;
  readonly forceSheet?: boolean;
  readonly title?: string;
  readonly id?: string;
  readonly testId?: string;
  readonly variant?: "desktop" | "mobile";
}

const TABS: readonly { readonly id: SupervisorSidePanelTab; readonly label: string }[] = [
  { id: "activity", get label() { return tr("Activity", "활동"); } },
  { id: "memory", get label() { return tr("Memory", "메모리"); } },
  { id: "harnesses", get label() { return tr("Harnesses", "하네스"); } },
];

const AUTH_SCHEME_LABEL: Record<McpAuthScheme, string> = {
  get no_auth() { return tr("No auth", "인증 없음"); },
  api_key: "API key",
  dcr_oauth: "OAuth (DCR)",
};

function isMcpUnsupported(code: string, status: number | null): boolean {
  return (
    status === 400 ||
    status === 404 ||
    code === "INVALID_REQUEST" ||
    code === "NOT_FOUND" ||
    code === "CAPABILITY_UNAVAILABLE" ||
    code === "OP_UNAVAILABLE" ||
    code === "DAEMON_UPGRADE_REQUIRED"
  );
}

function HarnessesAndMcpTab({
  client,
  holderLabel,
  readOnly,
  mobile,
}: {
  readonly client: SupervisorChatClient | null | undefined;
  readonly holderLabel: string;
  readonly readOnly: boolean;
  readonly mobile: boolean;
}) {
  const canEditMcp = Boolean(client && client.transport.kind === "desktop" && !readOnly);
  const [harnesses, setHarnesses] = useState<{
    readonly list: readonly HarnessView[];
    readonly error: PlainError | string | null;
  } | null>(null);
  const [mcpServers, setMcpServers] = useState<{
    readonly list: readonly McpServerView[];
    readonly error: PlainError | string | null;
  } | null>(null);
  // One of the reads could not reach the supervisor; all are made again on a timer.
  const [lost, setLost] = useState(false);
  const [lostError, setLostError] = useState<unknown>(null);
  const [mcpActionError, setMcpActionError] = useState<PlainError | string | null>(null);
  const [deletingId, setDeletingId] = useState<string | null>(null);
  const mcpTicketRef = useRef(0);
  const clientRef = useRef(client);
  clientRef.current = client;
  const mountedRef = useRef(true);
  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
      mcpTicketRef.current += 1;
    };
  }, []);

  const loadMcp = useCallback(async () => {
    const targetClient = client;
    const ticket = ++mcpTicketRef.current;
    if (!targetClient || typeof targetClient.listMcpServers !== "function") {
      setMcpServers({ list: [], error: null });
      return;
    }
    const result = await targetClient.listMcpServers();
    if (!mountedRef.current || ticket !== mcpTicketRef.current || clientRef.current !== targetClient) {
      return;
    }
    if (result.ok) {
      setMcpServers({ list: result.value.servers, error: null });
    } else if (isMcpUnsupported(result.error.code, result.error.status)) {
      setMcpServers({ list: [], error: null });
    } else if (isSupervisorConnectionFailure(result.error)) {
      setLostError(result.error);
      setLost(true);
    } else {
      setMcpServers({
        list: [],
        error: result.error.userMessage
          ? { text: result.error.userMessage, detail: errorDetail(result.error) }
          : plainError(result.error, tr("Couldn't load MCP servers.", "MCP 서버를 불러오지 못했습니다.")),
      });
    }
  }, [client]);

  const loadHarnesses = useCallback(async () => {
    if (!client) return;
    const result = await client.listHarnesses();
    if (!mountedRef.current || clientRef.current !== client) return;
    if (!result.ok && isSupervisorConnectionFailure(result.error)) {
      setLostError(result.error);
      setLost(true);
      return;
    }
    setLostError(null);
    setLost(false);
    setHarnesses(
      result.ok
        ? { list: result.value.harnesses, error: null }
        : {
            list: [],
            error: result.error.userMessage
              ? { text: result.error.userMessage, detail: errorDetail(result.error) }
              : plainError(result.error, tr("Couldn't load the harnesses.", "하네스를 불러오지 못했습니다.")),
          },
    );
  }, [client]);
  // In this order: a server list that is lost again keeps the spinner the harness read cleared.
  useReconnectRetry(lost, async () => {
    await loadHarnesses();
    await loadMcp();
  });

  useEffect(() => {
    setDeletingId(null);
    setMcpActionError(null);
    setLostError(null);
    setLost(false);
    if (!client) {
      mcpTicketRef.current += 1;
      setHarnesses({ list: [], error: null });
      setMcpServers({ list: [], error: null });
      return;
    }
    setHarnesses(null);
    setMcpServers(null);
    void loadHarnesses().then(loadMcp);
    return () => {
      mcpTicketRef.current += 1;
    };
  }, [client, loadHarnesses, loadMcp]);

  const handleDeleteMcp = async (serverId: string) => {
    const targetClient = client;
    if (!targetClient || !canEditMcp || deletingId) return;
    setDeletingId(serverId);
    setMcpActionError(null);
    const result = await targetClient.deleteMcpServer(serverId);
    if (!mountedRef.current || clientRef.current !== targetClient) return;
    setDeletingId(null);
    if (!result.ok && isSupervisorConnectionFailure(result.error)) {
      setLostError(result.error);
      setLost(true);
      return;
    }
    if (!result.ok) {
      setMcpActionError(
        result.error.userMessage
          ? { text: result.error.userMessage, detail: errorDetail(result.error) }
          : plainError(result.error, tr("Couldn't remove that MCP server.", "MCP 서버를 제거하지 못했습니다.")),
      );
      return;
    }
    await loadMcp();
  };

  return (
    <div data-testid="supervisor-side-panel-harnesses" className="flex flex-col gap-4">
      <section aria-label={tr("Harnesses", "하네스")} className="flex flex-col gap-1.5">
        <div className="flex items-center justify-between px-0.5 text-xs font-medium uppercase tracking-wide text-muted-foreground">
          <span>{tr("Harnesses", "하네스")}</span>
          {harnesses ? <span className="tabular-nums">{harnesses.list.length}</span> : null}
        </div>
        {!canEditMcp ? (
          <p className="px-0.5 text-xs text-chat-foreground-secondary">
            Set up on {holderLabel}. Change them on that computer.
          </p>
        ) : null}
        {lost ? <SupervisorReconnecting className="px-0.5" error={lostError} /> : null}
        {harnesses === null ? lost ? null : (
          <p role="status" className="px-0.5 text-xs text-chat-foreground-secondary">
            {tr("Loading…", "불러오는 중…")}
          </p>
        ) : harnesses.error ? (
          <ErrorNote error={harnesses.error} className="px-0.5 text-xs text-chat-danger" />
        ) : harnesses.list.length === 0 ? (
          <p className="px-0.5 text-xs text-chat-foreground-secondary">{tr("No harnesses yet.", "아직 하네스가 없습니다.")}</p>
        ) : (
          <ul className="flex flex-col gap-1">
            {harnesses.list.map((harness) => (
              <li
                key={harness.id}
                data-testid="phone-chat-harness"
                className={cn(
                  "flex items-center gap-3 rounded-lg border border-chat-border bg-chat-surface-raised px-2.5 py-2",
                  mobile && "min-h-11",
                )}
              >
                <span className="min-w-0 flex-1">
                  <span className={cn("block truncate font-medium text-chat-foreground", mobile ? "text-phone-input" : "text-[13px]")}>
                    {harness.name}
                  </span>
                  <span className={cn("block truncate text-chat-foreground-secondary", mobile ? "text-phone-label" : "text-xs")}>
                    {[
                      harness.kind,
                      harness.defaultModel,
                      harness.byok.envVar ? `${harness.byok.envVar} ${harness.byok.configured ? "set" : "not set"}` : null,
                    ]
                      .filter(Boolean)
                      .join(" · ")}
                  </span>
                </span>
                <span className={cn("shrink-0 text-chat-foreground-secondary", mobile ? "text-phone-label" : "text-xs")}>
                  {!harness.enabled ? tr("Off", "꺼짐") : harness.available ? tr("Ready", "준비됨") : tr("Not installed", "설치 안 됨")}
                </span>
              </li>
            ))}
          </ul>
        )}
      </section>

      {/* No supervisor turn uses these servers yet, so saved ones can only be listed and removed. */}
      {mcpServers && (mcpServers.error || mcpServers.list.length > 0) ? (
        <section aria-label={tr("External MCP servers", "외부 MCP 서버")} className="flex flex-col gap-2 border-t border-chat-border pt-3">
          <span className="px-0.5 text-xs font-medium uppercase tracking-wide text-muted-foreground">
            {tr("MCP servers", "MCP 서버")}
          </span>

          {mcpActionError ? (
            <ErrorNote error={mcpActionError} data-testid="supervisor-mcp-error" className="px-0.5 text-xs text-chat-danger" />
          ) : null}

          {mcpServers.error ? (
            <ErrorNote error={mcpServers.error} className="px-0.5 text-xs text-chat-danger" />
          ) : (
            <>
              <p className="px-0.5 text-xs text-chat-foreground-secondary">
                {tr("Supervisors do not use these servers yet.", "수퍼바이저는 아직 이 서버를 사용하지 않습니다.")}
              </p>
              <ul className="flex flex-col gap-1">
                {mcpServers.list.map((server) => (
                  <li
                    key={server.id}
                    data-testid="supervisor-mcp-server"
                    className={cn(
                      "flex items-center gap-2 rounded-lg border border-chat-border bg-chat-surface-raised px-2.5 py-2",
                      mobile && "min-h-11",
                    )}
                  >
                    <span className="min-w-0 flex-1">
                      <span className="block truncate text-[13px] font-medium text-chat-foreground">
                        {server.name}
                      </span>
                      <span className="block truncate text-xs text-chat-foreground-secondary">
                        {[
                          AUTH_SCHEME_LABEL[server.authScheme],
                          server.byokEnvVar,
                          server.url,
                        ]
                          .filter(Boolean)
                          .join(" · ")}
                      </span>
                    </span>
                    {canEditMcp ? (
                      <button
                        type="button"
                        aria-label={tr(`Remove ${server.name}`, `${server.name} 제거`)}
                        data-testid="supervisor-mcp-delete"
                        disabled={deletingId === server.id}
                        onClick={() => void handleDeleteMcp(server.id)}
                        className="grid size-7 shrink-0 place-items-center rounded-md text-chat-foreground-secondary hover:bg-chat-row-hover hover:text-chat-danger focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:opacity-50"
                      >
                        <Trash2 aria-hidden className="size-3.5" />
                      </button>
                    ) : null}
                  </li>
                ))}
              </ul>
            </>
          )}
        </section>
      ) : null}
    </div>
  );
}

export function SupervisorSidePanel({
  open,
  onOpenChange,
  activeTab: controlledTab,
  onTabChange,
  defaultTab = "activity",
  client,
  activityContent,
  projectBinding,
  threadId,
  computerLabel = "your supervisor's computer",
  readOnly = false,
  containerWidth,
  forceSheet = false,
  title = "Details",
  id = "supervisor-details",
  testId = "supervisor-details",
  variant = "desktop",
}: SupervisorSidePanelProps) {
  const [uncontrolledTab, setUncontrolledTab] = useState<SupervisorSidePanelTab>(defaultTab);
  const currentTab = controlledTab ?? uncontrolledTab;
  const selectTab = (next: SupervisorSidePanelTab) => {
    if (controlledTab === undefined) setUncontrolledTab(next);
    onTabChange?.(next);
  };

  const [viewportWidth, setViewportWidth] = useState<number>(() =>
    typeof window !== "undefined" ? window.innerWidth : SUPERVISOR_SIDE_PANEL_BREAKPOINT_PX,
  );
  useEffect(() => {
    if (typeof window === "undefined") return;
    const onResize = () => setViewportWidth(window.innerWidth);
    window.addEventListener("resize", onResize);
    return () => window.removeEventListener("resize", onResize);
  }, []);

  const effectiveWidth = containerWidth ?? viewportWidth;
  const useSheet = forceSheet || effectiveWidth < SUPERVISOR_SIDE_PANEL_BREAKPOINT_PX;
  const mobile = variant === "mobile" || useSheet;

  const tabIcon = (tabId: SupervisorSidePanelTab) => {
    if (tabId === "activity") return <Activity aria-hidden className="size-3.5 shrink-0" />;
    if (tabId === "memory") return <Brain aria-hidden className="size-3.5 shrink-0" />;
    return <Cpu aria-hidden className="size-3.5 shrink-0" />;
  };

  const tabBar = (
    <div
      role="tablist"
      aria-label={tr("Inspector sections", "세부 정보 섹션")}
      data-testid="supervisor-side-panel-tabs"
      className={cn(
        "flex shrink-0 items-center gap-1 border-b border-border px-3 py-1.5",
        useSheet && "border-chat-border px-3",
      )}
    >
      {TABS.map((tab) => {
        const selected = currentTab === tab.id;
        return (
          <button
            key={tab.id}
            type="button"
            role="tab"
            aria-selected={selected}
            data-testid={`supervisor-side-panel-tab-${tab.id}`}
            onClick={() => selectTab(tab.id)}
            className={cn(
              "inline-flex items-center gap-1.5 rounded-md px-2 text-xs font-medium transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
              mobile ? "min-h-9" : "h-7",
              selected
                ? "bg-accent text-foreground"
                : "text-muted-foreground hover:bg-accent/60 hover:text-foreground",
            )}
          >
            {tabIcon(tab.id)}
            <span className="truncate">{tab.label}</span>
          </button>
        );
      })}
    </div>
  );

  const tabContent = (
    <div role="tabpanel" aria-label={TABS.find((t) => t.id === currentTab)?.label ?? "Details"} className="flex min-h-0 flex-1 flex-col">
      {currentTab === "activity" ? (
        <fieldset disabled={readOnly} className="m-0 flex min-w-0 flex-col gap-4 border-0 p-0">
          {activityContent ?? (
            <p data-testid="supervisor-side-panel-activity-empty" className="text-xs text-muted-foreground">
              {tr("No supervisor activity right now.", "지금은 수퍼바이저 활동이 없습니다.")}
            </p>
          )}
        </fieldset>
      ) : currentTab === "memory" ? (
        client ? (
          <SyncedMemoryDrawer
            client={client}
            open={open}
            onOpenChange={onOpenChange}
            projectBinding={projectBinding}
            threadId={threadId}
            variant={mobile ? "mobile" : "desktop"}
            computer={computerLabel}
            embedded
          />
        ) : (
          <p className="text-xs text-muted-foreground">{tr("Memory is unavailable right now.", "지금은 메모리를 사용할 수 없습니다.")}</p>
        )
      ) : (
        <HarnessesAndMcpTab
          client={client}
          holderLabel={computerLabel}
          readOnly={readOnly}
          mobile={mobile}
        />
      )}
    </div>
  );

  if (useSheet) {
    return (
      <MobileSheet
        open={open}
        onOpenChange={onOpenChange}
        title={title}
        ariaLabel={title}
        closeAriaLabel={`Close ${title.toLowerCase()}`}
        testId={testId}
        fullHeight
        bodyPadding={false}
      >
        <div data-layout="sheet" className="flex min-h-0 flex-1 flex-col">
          {tabBar}
          <div className="flex min-h-0 flex-1 flex-col overflow-y-auto px-3 py-3 scrollbar-sleek">
            {tabContent}
          </div>
        </div>
      </MobileSheet>
    );
  }

  if (!open) return null;

  return (
    <aside
      id={id}
      data-testid={testId}
      data-layout="push"
      aria-label={tr("Supervisor details", "수퍼바이저 세부 정보")}
      className="flex w-[360px] shrink-0 flex-col border-l border-border bg-worktree-sidebar"
    >
      <div className="flex h-10 shrink-0 items-center justify-between border-b border-border px-4">
        <h2 className="text-sm font-semibold text-foreground">{title}</h2>
        <button
          type="button"
          aria-label={tr("Close details", "세부 정보 닫기")}
          onClick={() => onOpenChange(false)}
          className="grid size-7 place-items-center rounded-md text-muted-foreground hover:bg-accent hover:text-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
        >
          <X aria-hidden className="size-4" />
        </button>
      </div>
      {tabBar}
      <div className="flex min-h-0 flex-1 flex-col overflow-y-auto px-4 py-4 scrollbar-sleek">
        {tabContent}
      </div>
    </aside>
  );
}
