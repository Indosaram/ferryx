// The remote's sidebar: each machine's section drawn by the desktop's own SidebarView from the
// model that machine's desktop published. The remote adds only what the desktop cannot know:
// which groups this browser folded and which row is being attached right now.
import { isTauri } from "@tauri-apps/api/core";
import { ChevronDown, ChevronRight, Eye, GitBranch, LoaderCircle, Trash2 } from "lucide-react";
import { useEffect, useId, useState, type ComponentProps, type ReactNode } from "react";
import { SidebarHoverCardProvider, sidebarActivityLabel, useSidebarHoverCardTrigger } from "../components/sidebar/SidebarHoverCard";

import { SIDEBAR_EMPTY_TEXT } from "../components/sidebar/sidebarLabels";
import { filterSidebarModel, sidebarLiveState } from "../components/sidebar/sidebarModel";
import type { SidebarModel, SidebarProjectNode, SidebarRowLive, SidebarWorktreeNode } from "../components/sidebar/sidebarModel";
import { SidebarFilter } from "../components/sidebar/SidebarFilter";
import { SidebarView } from "../components/sidebar/SidebarView";
import type { SidebarViewId } from "../components/sidebar/SidebarViewTabs";
import { SidebarWorktreeRow, type SidebarDensity } from "../components/sidebar/SidebarWorktreeRow";
import { MachinePlatformMark } from "../components/sidebar/MachinePlatformMark";
import { cn } from "../lib/cn";
import { openExternalUrl } from "../lib/browserTauri";
import { normalizeRemotePath } from "./remoteSessionInventory";
import { userFacingError } from "./userFacingError";
import { useBoundedRead } from "./useBoundedRead";
import type { RemoteSidebarSection } from "./useRemoteSidebarModel";

export const REMOTE_COLLAPSED_KEY_PREFIX = "ferryx.remote.sidebarCollapsed.";
export const NOT_SYNCED_CAPTION = "Not synced with desktop";

/**
 * The section does not show what the desktop shows right now: the model was rebuilt from the
 * inventory, or the desktop that published it is gone and the daemon dropped its live signals.
 * Either way rows and activity come from this machine's own session inventory.
 */
export function sidebarNotSynced(model: SidebarModel | null): boolean {
  return model !== null && (model.source === "inventory" || model.signals === undefined);
}

/** This browser's folded groups for one machine; never sent back to the desktop. */
function readCollapsed(machineId: string): string[] | null {
  let raw: string | null;
  try {
    raw = sessionStorage.getItem(REMOTE_COLLAPSED_KEY_PREFIX + machineId);
  } catch (err) {
    // Storage blocked by the browser (private mode): fall back to the desktop's set.
    if (err instanceof DOMException) return null;
    throw err;
  }
  if (raw === null) return null;
  try {
    const parsed: unknown = JSON.parse(raw);
    return Array.isArray(parsed) && parsed.every((id) => typeof id === "string") ? parsed : null;
  } catch (err) {
    if (err instanceof SyntaxError) return null;
    throw err;
  }
}

function writeCollapsed(machineId: string, ids: readonly string[]): void {
  try {
    sessionStorage.setItem(REMOTE_COLLAPSED_KEY_PREFIX + machineId, JSON.stringify(ids));
  } catch (err) {
    // A full or blocked store keeps the fold for this page view only.
    if (!(err instanceof DOMException)) throw err;
  }
}

export type RemoteSidebarTarget = {
  readonly machineId: string;
  readonly project: SidebarProjectNode;
  readonly node: SidebarWorktreeNode;
};

/** The worktree being attached; `machineId` null matches the only machine of a direct link. */
export type RemoteSidebarPending = {
  readonly machineId?: string | null;
  readonly workspaceId: string;
  readonly worktreeSlug: string | null;
  readonly worktreePath?: string | null;
};

export type RemoteSidebarProps = {
  readonly sections: readonly RemoteSidebarSection[];
  readonly density: SidebarDensity;
  readonly groupedTouch?: boolean;
  readonly pending: RemoteSidebarPending | null;
  readonly onSelect: (target: RemoteSidebarTarget) => void;
  /** Phone home rows: offers Delete on managed worktrees (never the main checkout); absent hides it. */
  readonly onDeleteWorktree?: (target: RemoteSidebarTarget) => void;
  readonly onRetrySection?: (machineId: string) => void;
  /** Opens the connection details for a machine whose read stalled. */
  readonly onViewConnectionDetails?: (machineId: string) => void;
  readonly onSelectedMachineChange?: (machineId: string | "all") => void;
  readonly view: SidebarViewId;
  readonly onViewChange?: (view: SidebarViewId) => void;
  readonly supervisor?: { readonly content: ReactNode };
  /** Account inventory loading/offline rows, shown above the tree. */
  readonly status?: ReactNode;
};

function isPendingRow(pending: RemoteSidebarPending | null, machineId: string, node: SidebarWorktreeNode): boolean {
  if (!pending) return false;
  if (pending.machineId !== undefined && pending.machineId !== null && pending.machineId !== machineId) return false;
  if (pending.workspaceId !== node.workspaceId || pending.worktreeSlug !== node.worktreeSlug) return false;
  if (node.worktreeSlug === null && pending.worktreePath) {
    return normalizeRemotePath(pending.worktreePath) === normalizeRemotePath(node.path);
  }
  return true;
}

/** `machineLabel` names the computer when nothing else on screen does (the grouped phone list
 * carries the machine only in its project headings, which a failed machine never draws). */
function SectionState({ section, sidebar, machineLabel }: {
  readonly section: RemoteSidebarSection;
  readonly sidebar: RemoteSidebarProps;
  readonly machineLabel?: string;
}) {
  const touch = sidebar.density === "touch";
  const classes = cn("px-3 py-2 text-muted-foreground", touch ? "text-sm" : "text-[11px]");
  const loading = section.state === "loading";
  const read = useBoundedRead(loading ? `sidebar.section:${section.machineId}` : null, !loading);
  const actionClasses = cn("rounded px-2 underline focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring", touch ? "min-h-11" : "min-h-6");
  if (read === "stalled") {
    return (
      <div data-testid="remote-sidebar-section-stalled" className={classes}>
        <p role="status">Loading worktrees is taking longer than expected.</p>
        {sidebar.onRetrySection ? (
          <button type="button" onClick={() => sidebar.onRetrySection?.(section.machineId)} className={actionClasses}>
            Retry
          </button>
        ) : null}
        {sidebar.onViewConnectionDetails ? (
          <button type="button" onClick={() => sidebar.onViewConnectionDetails?.(section.machineId)} className={actionClasses}>
            View connection details
          </button>
        ) : null}
      </div>
    );
  }
  if (loading) {
    return <p role="status" className={classes}>Loading worktrees…</p>;
  }
  if (!section.error && section.state !== "offline" && section.state !== "error") return null;
  /* An offline machine is a presence fact, not a failed request: the copy says it is unreachable
     instead of naming an action the user just watched fail. A real error is worded by its code. */
  const text = section.state === "offline"
    ? "Can't reach this computer right now."
    : userFacingError(section.error, { action: "load the worktrees" });
  return (
    <div className={classes}>
      {machineLabel ? <p data-testid="remote-sidebar-section-machine" className="font-medium text-chat-foreground">{machineLabel}</p> : null}
      <p role="status">{section.model ? `${text} Showing the last list.` : text}</p>
      {sidebar.onRetrySection && (section.state === "error" || section.state === "offline") ? (
        <button type="button" onClick={() => sidebar.onRetrySection?.(section.machineId)} className={actionClasses}>
          Retry
        </button>
      ) : null}
    </div>
  );
}

/**
 * A reachable machine with a list takes the remaining height. An offline machine (even one still
 * showing its last list) or one with nothing to list yet sizes to its content, capped, so it never
 * squeezes the list the user can actually open.
 */
export function sectionFillsHeight(section: Pick<RemoteSidebarSection, "state" | "model">): boolean {
  switch (section.state) {
    case "offline":
    case "loading":
      return false;
    case "ok":
    case "disconnected":
    case "error":
      return section.model !== null;
    default: {
      const unreachable: never = section.state;
      return unreachable;
    }
  }
}

type SectionProps = {
  readonly section: RemoteSidebarSection;
  readonly sidebar: RemoteSidebarProps;
  readonly first: boolean;
  readonly heading: boolean;
  /** Touch: the page-wide filter the parent owns, so every machine shares one box. */
  readonly sharedQuery?: string;
};

const IDLE_TOUCH_ROW: SidebarRowLive = { active: false, slot: null, supervisorTyping: false };

function touchSlotLabel(slot: SidebarRowLive["slot"]): { text: string; tone: string } | null {
  switch (slot) {
    case "waiting":
      return { text: "Waiting", tone: "text-status-warning" };
    case "working":
      return { text: "Running", tone: "text-status-working" };
    case "done":
      return { text: "Done", tone: "text-status-success" };
    case "failed":
      return { text: "Failed", tone: "text-destructive" };
    default:
      return null;
  }
}

function GroupedTouchWorktreeButton({ node, live, unavailable, children, ...props }: ComponentProps<"button"> & {
  node: SidebarWorktreeNode;
  live: SidebarRowLive;
  unavailable: boolean;
}) {
  const id = useId();
  const hoverProps = useSidebarHoverCardTrigger({ id, payload: {
    title: node.label, hostLabel: node.hostLabel, hostPlatform: node.hostPlatform,
    hostConnectivity: node.hostConnectivity, stale: node.stale,
    activityLabel: sidebarActivityLabel(live),
    detail: node.stale ? "Out of date: this is the last list the machine sent. Reconnect to open this worktree." : unavailable ? "This worktree is unavailable right now." : node.path,
  } });
  return <button {...props} {...hoverProps}>{children}</button>;
}

function TouchWorktreeSection({
  section,
  sidebar,
  first,
  showMachineName,
  query,
}: {
  readonly section: RemoteSidebarSection;
  readonly sidebar: RemoteSidebarProps;
  readonly first: boolean;
  readonly showMachineName: boolean;
  readonly query: string;
}) {
  const model = section.model;
  const locked = sidebar.pending !== null;
  const notSynced = sidebarNotSynced(model);
  const [collapsed, setCollapsed] = useState<string[] | null>(() => readCollapsed(section.machineId));
  const effectiveModel: SidebarModel | null = model
    ? { ...model, collapsedGroupIds: collapsed ?? model.collapsedGroupIds }
    : null;
  const collapsedSet = new Set(effectiveModel?.collapsedGroupIds ?? []);
  const toggleGroup = (groupId: string) => {
    const current = effectiveModel?.collapsedGroupIds ?? [];
    const next = current.includes(groupId) ? current.filter((id) => id !== groupId) : [...current, groupId];
    setCollapsed(next);
    writeCollapsed(section.machineId, next);
  };
  const live = effectiveModel && section.signals ? sidebarLiveState(effectiveModel, section.signals, query) : null;
  const entries = effectiveModel ? filterSidebarModel(effectiveModel, query) : [];

  const rowIdBase = useId();
  const select = (project: SidebarProjectNode, node: SidebarWorktreeNode) => {
    if (!locked) sidebar.onSelect({ machineId: section.machineId, project, node });
  };

  return (
    <section
      data-sidebar-boundary="true"
      data-testid="remote-sidebar-section"
      data-machine-id={section.machineId}
      aria-label={section.label}
      className="flex flex-none flex-col"
    >
      {first ? sidebar.status : null}
      <SectionState section={section} sidebar={sidebar} {...(showMachineName ? { machineLabel: section.label } : {})} />
      {model && live ? (
        model.emptyState === "noProjects" ? (
          <div className="px-4 py-2">
            <p className="rounded-xl bg-chat-surface-raised px-4 py-3 text-sm leading-relaxed text-chat-foreground-secondary">
              {SIDEBAR_EMPTY_TEXT.noProjects}
            </p>
          </div>
        ) : (
          <div className="flex flex-col gap-4 px-4 pb-3 pt-1">
            {entries.map(({ group: project, rows }, groupIdx) => {
              const headerText = showMachineName ? `${project.label} · ${section.label}` : project.label;
              const owner = project.owner ?? null;
              const isCollapsed = query.trim().length === 0 && collapsedSet.has(project.groupId);
              return (
                <div key={project.groupId} className="flex flex-col gap-1.5">
                  <div className="flex items-center justify-between gap-2 px-3.5">
                    <button
                      type="button"
                      aria-expanded={!isCollapsed}
                      data-testid="remote-sidebar-group-toggle"
                      onClick={() => toggleGroup(project.groupId)}
                      className="flex min-h-11 min-w-0 items-center gap-1 rounded py-0.5 text-left text-phone-label font-medium uppercase tracking-[0.02em] text-chat-foreground-secondary transition-colors hover:text-chat-foreground focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
                    >
                      {isCollapsed ? (
                        <ChevronRight aria-hidden="true" className="size-3.5 shrink-0 opacity-70" />
                      ) : (
                        <ChevronDown aria-hidden="true" className="size-3.5 shrink-0 opacity-70" />
                      )}
                      <span className="flex min-w-0 flex-col">
                        <span className="truncate">{headerText}</span>
                        {owner ? <span className="truncate text-[10px] font-normal normal-case tracking-normal text-chat-foreground-tertiary">{owner}</span> : null}
                      </span>
                    </button>
                    {groupIdx === 0 && notSynced ? (
                      <span data-testid="remote-sidebar-not-synced" className="shrink-0 text-xs text-chat-foreground-tertiary">
                        {NOT_SYNCED_CAPTION}
                      </span>
                    ) : null}
                  </div>
                  {isCollapsed ? null : (
                  <div
                    role="list"
                    aria-label={`${project.groupId} worktrees`}
                    className="overflow-hidden rounded-xl bg-chat-surface-raised"
                  >
                    {rows.length === 0 ? (
                      <div role="status" className="px-4 py-3 text-sm text-chat-foreground-secondary">
                        {project.worktreesEmptyHint ?? SIDEBAR_EMPTY_TEXT.noWorktrees}
                      </div>
                    ) : (
                      rows.map((node, rowIdx) => {
                        const rowLive = live.rows[node.key] ?? IDLE_TOUCH_ROW;
                        const busy = isPendingRow(sidebar.pending, section.machineId, node);
                        const statusText = node.stale ? "Out of date" : undefined;
                        const disabled = locked || node.stale;
                        const slot = touchSlotLabel(rowLive.slot);
                        const outcomeInSlot = rowLive.outcome !== undefined && (rowLive.slot === "done" || rowLive.slot === "failed");
                        const subtitleParts: string[] = [];
                        if (node.pullRequest && !node.pullRequest.url) {
                          subtitleParts.push(`#${node.pullRequest.prNumber} ${node.pullRequest.state}`);
                        }
                        if (rowLive.active && !node.hostLabel && subtitleParts.length === 0) subtitleParts.push("Current");
                        const subtitle = subtitleParts.join(" · ");

                        return (
                          <div
                            key={node.key}
                            role="listitem"
                            data-testid="remote-sidebar-row"
                            data-workspace-id={node.workspaceId}
                            data-worktree-slug={node.worktreeSlug ?? ""}
                            data-stale={node.stale ? "true" : undefined}
                            data-disabled={disabled ? "true" : undefined}
                            aria-busy={busy || undefined}
                            className={cn(
                              "relative flex items-center transition-colors",
                              rowIdx > 0 &&
                                "before:pointer-events-none before:absolute before:left-[52px] before:right-0 before:top-0 before:h-px before:bg-chat-border/50",
                              disabled && !(busy || statusText) && "opacity-60",
                            )}
                          >
                            <GroupedTouchWorktreeButton
                              node={node}
                              live={rowLive}
                              unavailable={disabled}
                              type="button"
                              onClick={() => { if (disabled) return; select(project, node); }}
                              data-shortcut-worktree-path={node.path}
                              aria-current={rowLive.active ? "true" : undefined}
                              aria-disabled={disabled ? "true" : undefined}
                              className="flex min-h-[54px] min-w-0 flex-1 items-center gap-3 px-4 py-2.5 text-left transition-colors hover:bg-chat-row-hover active:bg-chat-row-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring aria-disabled:cursor-not-allowed"
                            >
                              <span className="grid size-6 shrink-0 place-items-center text-chat-foreground-secondary">
                                <GitBranch aria-hidden="true" className="size-4" />
                              </span>
                              <span className="min-w-0 flex-1">
                                <span
                                  id={`${rowIdBase}-${groupIdx}-${rowIdx}`}
                                  className={cn(
                                    "block truncate text-phone-input text-chat-foreground",
                                    rowLive.active && "font-semibold",
                                  )}
                                >
                                  {node.label}
                                </span>
                                {node.hostLabel || subtitle ? (
                                  <span className="flex min-w-0 items-center gap-1 truncate text-phone-label text-chat-foreground-secondary">
                                    {node.hostLabel ? (
                                      <>
                                        <MachinePlatformMark platform={node.hostPlatform ?? "unknown"} className="size-3 shrink-0" />
                                        <span className="truncate">{node.hostLabel}</span>
                                        {subtitle ? <span aria-hidden="true">·</span> : null}
                                      </>
                                    ) : null}
                                    {subtitle}
                                  </span>
                                ) : null}
                              </span>
                              {rowLive.outcome && !outcomeInSlot && !rowLive.supervisorTyping && !(busy || statusText) ? (
                                <span
                                  data-testid="worktree-outcome-mark"
                                  data-outcome={rowLive.outcome}
                                  className={cn(
                                    "shrink-0 text-phone-label font-medium",
                                    rowLive.outcome === "error" ? "text-destructive" : "text-status-success",
                                  )}
                                >
                                  {rowLive.outcome}
                                </span>
                              ) : null}
                              {busy || statusText ? (
                                <span
                                  data-testid="worktree-row-reason"
                                  className="inline-flex shrink-0 items-center gap-1 text-phone-label text-chat-foreground-secondary"
                                >
                                  {busy ? <LoaderCircle aria-hidden="true" className="size-3.5 animate-spin motion-reduce:animate-none" /> : null}
                                  <span>{busy ? "Opening…" : statusText}</span>
                                </span>
                              ) : rowLive.supervisorTyping ? (
                                <span
                                  data-testid="worktree-supervisor-slot"
                                  className="inline-flex shrink-0 items-center gap-1 text-phone-label text-chat-foreground"
                                >
                                  <Eye aria-hidden="true" className="size-3.5" />
                                  <span>Supervisor typing</span>
                                </span>
                              ) : slot ? (
                                <span
                                  data-testid="worktree-status-dot"
                                  data-slot-state={rowLive.slot ?? undefined}
                                  {...(outcomeInSlot ? { "data-outcome": rowLive.outcome } : {})}
                                  className={cn("shrink-0 text-phone-label font-medium", slot.tone)}
                                >
                                  {slot.text}
                                </span>
                              ) : null}
                              <ChevronRight aria-hidden="true" className="size-4 shrink-0 text-chat-foreground-tertiary" />
                            </GroupedTouchWorktreeButton>
                            {sidebar.onDeleteWorktree && node.worktreeSlug && !node.stale ? (
                              <button
                                type="button"
                                data-testid="remote-sidebar-row-delete"
                                aria-label="Delete worktree"
                                aria-describedby={`${rowIdBase}-${groupIdx}-${rowIdx}`}
                                disabled={locked}
                                onClick={() => sidebar.onDeleteWorktree?.({ machineId: section.machineId, project, node })}
                                className="mr-1 grid size-11 shrink-0 place-items-center rounded-lg text-chat-foreground-tertiary transition-colors hover:bg-chat-row-hover hover:text-chat-danger focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring disabled:opacity-50"
                              >
                                <Trash2 aria-hidden="true" className="size-4" />
                              </button>
                            ) : null}
                            {node.pullRequest?.url ? (
                              <a
                                href={node.pullRequest.url}
                                target="_blank"
                                rel="noopener noreferrer"
                                onClick={(event) => {
                                  event.stopPropagation();
                                  if (isTauri()) {
                                    event.preventDefault();
                                    void openExternalUrl(node.pullRequest!.url);
                                  }
                                }}
                                className="mr-3 inline-flex min-h-11 shrink-0 items-center rounded-md px-2 py-1 text-phone-label font-medium text-chat-link hover:bg-chat-row-hover focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring"
                              >
                                #{node.pullRequest.prNumber}
                              </a>
                            ) : null}
                          </div>
                        );
                      })
                    )}
                  </div>
                  )}
                </div>
              );
            })}
          </div>
        )
      ) : null}
    </section>
  );
}

function MachineSection({ section, sidebar, first, heading, sharedQuery }: SectionProps) {
  const [collapsed, setCollapsed] = useState<string[] | null>(() => readCollapsed(section.machineId));
  const [ownQuery, setQuery] = useState("");
  const query = sharedQuery ?? ownQuery;
  const touch = sidebar.density === "touch";
  const model: SidebarModel | null = section.model
    ? { ...section.model, collapsedGroupIds: collapsed ?? section.model.collapsedGroupIds }
    : null;
  const toggleGroup = (groupId: string) => {
    const current = model?.collapsedGroupIds ?? [];
    const next = current.includes(groupId) ? current.filter((id) => id !== groupId) : [...current, groupId];
    setCollapsed(next);
    writeCollapsed(section.machineId, next);
  };
  const locked = sidebar.pending !== null;
  const select = (project: SidebarProjectNode, node: SidebarWorktreeNode) => {
    if (!locked) sidebar.onSelect({ machineId: section.machineId, project, node });
  };
  const notSynced = sidebarNotSynced(section.model);
  // The same derivation and filter the desktop Sidebar applies.
  const live = model && section.signals ? sidebarLiveState(model, section.signals, query) : null;
  // The project whose row the live state marks active is the active project, as on the desktop.
  const activeWorkspaceId = model?.projects
    .flatMap((project) => project.worktrees)
    .find((node) => live?.rows[node.key]?.active)?.workspaceId;
  return (
    <section
      data-sidebar-boundary="true"
      data-testid="remote-sidebar-section"
      data-machine-id={section.machineId}
      aria-label={section.label}
      className={cn(
        "flex flex-col",
        touch ? "flex-none" : cn("min-h-0", sectionFillsHeight(section) ? "flex-1" : "max-h-[40%] flex-none"),
      )}
    >
      {heading || notSynced ? (
        <div
          className={cn(
            "flex shrink-0 items-center gap-2 px-3",
            touch ? "sticky top-0 z-10 min-h-11 bg-chat-screen text-sm" : "min-h-6 pt-1.5 text-[11px]",
          )}
        >
          {heading ? (
            <h2 className={cn("min-w-0 flex-1 truncate", touch ? "font-semibold text-chat-foreground" : "font-medium text-worktree-sidebar-foreground/80")}>
              {section.label}
            </h2>
          ) : <span className="flex-1" />}
          {notSynced ? (
            <span data-testid="remote-sidebar-not-synced" className={cn("shrink-0 text-muted-foreground", touch && "text-xs")}>{NOT_SYNCED_CAPTION}</span>
          ) : null}
        </div>
      ) : null}
      {first ? sidebar.status : null}
      <SectionState section={section} sidebar={sidebar} />
      {model && live ? (
        <div className={cn(touch && "mx-3 mb-2 overflow-hidden rounded-xl bg-chat-surface-raised py-1")}>
        <SidebarView
          model={model}
          live={live}
          {...(activeWorkspaceId === undefined ? {} : { activeWorkspaceId })}
          density={sidebar.density}
          actions={{
            selectWorktree: select,
            toggleGroup,
            ...(first && sidebar.onViewChange ? { onViewChange: sidebar.onViewChange } : {}),
          }}
          filter={{ query, onChange: setQuery }}
          view={first ? sidebar.view : "worktrees"}
          {...(first && sidebar.supervisor ? { supervisor: sidebar.supervisor } : {})}
          renderRow={(project, node, live) => (
            <div
              role="listitem"
              data-testid="remote-sidebar-row"
              data-workspace-id={node.workspaceId}
              data-worktree-slug={node.worktreeSlug ?? ""}
              aria-busy={isPendingRow(sidebar.pending, section.machineId, node) || undefined}
            >
              <SidebarWorktreeRow
                node={node}
                live={live}
                density={sidebar.density}
                disabled={locked || node.stale}
                {...(touch
                  ? {
                      busy: isPendingRow(sidebar.pending, section.machineId, node),
                      ...(node.stale ? { statusText: "Out of date" } : {}),
                    }
                  : {})}
                hoverDetail={node.stale ? "Out of date: reconnect to open this worktree." : node.path}
                onSelect={() => { if (locked || node.stale) return; select(project, node); }}
              />
            </div>
          )}
        />
        </div>
      ) : null}
    </section>
  );
}

/**
 * One SidebarView per machine; the view tabs and the Supervisor panel ride on the first section.
 * Touch (the phone): one filter for the page and one scroller with sticky machine headings,
 * instead of a filter and a scroller per machine.
 */
export function RemoteSidebar(sidebar: RemoteSidebarProps) {
  const [query, setQuery] = useState("");
  const [selectedMachineId, setSelectedMachineId] = useState<string>("all");
  const allSections = sidebar.view === "worktrees" ? sidebar.sections : sidebar.sections.slice(0, 1);
  const touch = sidebar.density === "touch";
  const groupedTouch = touch && sidebar.groupedTouch === true;
  const onlineSectionCount = allSections.filter((section) => section.state !== "offline").length;
  const showHostChips = touch && sidebar.view === "worktrees" && onlineSectionCount > 1;
  const totalTouchWorktrees = allSections.reduce(
    (sum, section) => sum + (section.model?.projects.reduce((pSum, proj) => pSum + proj.worktrees.length, 0) ?? 0),
    0,
  );
  const showTouchSearch = sidebar.view === "worktrees" && (totalTouchWorktrees > 5 || query.trim().length > 0);
  const activeMachineFilter =
    showHostChips && selectedMachineId !== "all" && allSections.some((s) => s.machineId === selectedMachineId)
      ? selectedMachineId
      : "all";
  useEffect(() => {
    sidebar.onSelectedMachineChange?.(activeMachineFilter);
  }, [activeMachineFilter, sidebar.onSelectedMachineChange]);
  if (allSections.length === 0) return <>{sidebar.status}</>;
  const visibleSections =
    activeMachineFilter === "all"
      ? allSections
      : allSections.filter((s) => s.machineId === activeMachineFilter);
  const heading = visibleSections.length > 1 || (showHostChips && activeMachineFilter !== "all");
  const list = visibleSections.map((section, index) =>
    groupedTouch ? (
      <TouchWorktreeSection
        key={section.machineId}
        section={section}
        sidebar={sidebar}
        first={index === 0}
        showMachineName={heading}
        query={query}
      />
    ) : (
      <MachineSection
        key={section.machineId}
        section={section}
        sidebar={sidebar}
        first={index === 0}
        heading={heading}
        {...(touch ? { sharedQuery: query } : {})}
      />
    ),
  );
  if (!touch) return <SidebarHoverCardProvider>{list}</SidebarHoverCardProvider>;
  return (
    <SidebarHoverCardProvider>
      {showTouchSearch ? <SidebarFilter value={query} onChange={setQuery} density="touch" /> : null}
      {showHostChips ? (
        <div
          data-testid="remote-worktrees-host-filter"
          role="tablist"
          aria-label="Filter computers"
          className="flex shrink-0 gap-1.5 overflow-x-auto px-4 pb-2.5 pt-0.5 scrollbar-sleek"
        >
          <button
            type="button"
            role="tab"
            aria-selected={activeMachineFilter === "all"}
            onClick={() => setSelectedMachineId("all")}
            className={cn(
              "inline-flex min-h-11 shrink-0 items-center rounded-full px-3 text-phone-label font-medium transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
              activeMachineFilter === "all"
                ? "bg-primary/15 font-semibold text-status-working"
                : "bg-chat-surface-raised text-chat-foreground-secondary",
            )}
          >
            All · {allSections.length}
          </button>
          {allSections.map((section) => {
            const selected = activeMachineFilter === section.machineId;
            return (
              <button
                key={section.machineId}
                type="button"
                role="tab"
                aria-selected={selected}
                onClick={() => setSelectedMachineId(section.machineId)}
                className={cn(
                  "inline-flex min-h-11 shrink-0 items-center rounded-full px-3 text-phone-label font-medium transition-colors focus-visible:outline-none focus-visible:ring-1 focus-visible:ring-ring",
                  selected
                    ? "bg-primary/15 font-semibold text-status-working"
                    : "bg-chat-surface-raised text-chat-foreground-secondary",
                )}
              >
                {section.label}
              </button>
            );
          })}
        </div>
      ) : null}
      <div data-testid="remote-sidebar-scroller" className="flex min-h-0 flex-1 flex-col overflow-y-auto overflow-x-hidden pb-4 scrollbar-sleek">
        {list}
      </div>
    </SidebarHoverCardProvider>
  );
}
