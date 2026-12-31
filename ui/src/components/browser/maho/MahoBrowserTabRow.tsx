// One Maho tab row, shared by Pinned, Folders and Today.
//
// dnd-kit's sortable id lives on the row so a whole row is the drop target, while
// the drag *activator* is the small grip handle: a row that is itself a button
// cannot legally contain the close/pin buttons. The grip is a real button, so a
// keyboard user can Tab to it, then Space to lift and arrow keys to move.

import { useSortable } from "@dnd-kit/sortable";
import { CSS } from "@dnd-kit/utilities";
import { Bot, CircleAlert, EyeOff, Globe, GripVertical, Minus, Monitor, PanelRight, X } from "lucide-react";
import { memo, useEffect, useId, useMemo, useRef } from "react";
import { isPrivateBrowserProfileId } from "../../../lib/browserSettings";
import { toastError } from "../../../lib/toastError";
import { tr } from "../../../mail/app/i18n/language";
import { handleContextMenuKeyDown, type NativeMenuPoint } from "../../../lib/contextMenu";
import { useBrowserAgentAttachment } from "../../../lib/browserAgentAttach";
import {
  buildLiveViewOffer,
  resolveVisibleWorkspaceTag,
  type LiveViewOffer,
  type LocalWorkspaceKeysLookup,
  type RemoteLiveTabInfo,
} from "../../../lib/syncedTabBehavior";

import { browserStore, type BrowserStore, type BrowserStoreTab } from "../../../state/browserStore";
import { activateMahoTab, displayUrl, mahoDragId, suspendMahoTab, tabErrorText, worktreeTagLabel } from "./mahoBrowserTabActions";
import { openMahoTabContextMenu, type SyncedTabActions } from "./mahoTabContextMenu";

export type MahoBrowserTabRowProps = {
  tab: BrowserStoreTab;
  store?: BrowserStore;
  active?: boolean;
  onActivate: (browserId: string) => void;
  onClose?: (browserId: string) => void;
  /** Puts this tab in a pane beside the focused terminal, when the host has a pane system. */
  onOpenBesideTerminal?: (browserId: string) => void;
  /** Prefixes the row's accessible name, e.g. "Pinned". */
  sectionLabel?: string;
  /** Local workspace keys on this machine; hides workspace tags where the workspace does not exist locally. */
  localWorkspaceKeys?: LocalWorkspaceKeysLookup;
  /** Live instance of this tab on another online machine, if any. */
  remoteLiveTab?: RemoteLiveTabInfo | null;
  /** Opens this tab through the existing `RemoteBrowserPane` on the remote machine. */
  onViewLiveOnMachine?: (browserId: string, offer: LiveViewOffer) => void;
  /** Extension hook for synced-tab context-menu actions (Todo 14 & Todo 15). */
  syncedTabActions?: SyncedTabActions;
};

export const MahoBrowserTabRow = memo(function MahoBrowserTabRow({
  tab,
  store = browserStore,
  active = false,
  onActivate,
  onClose,
  onOpenBesideTerminal,
  sectionLabel,
  localWorkspaceKeys,
  remoteLiveTab,
  onViewLiveOnMachine,
  syncedTabActions,
}: MahoBrowserTabRowProps) {
  const { attributes, listeners, setNodeRef, setActivatorNodeRef, transform, transition, isDragging } = useSortable({
    id: mahoDragId({ kind: "tab", tabId: tab.browserId }),
  });
  const menuAbort = useRef<AbortController | null>(null);
  useEffect(() => () => menuAbort.current?.abort(), []);
  const unload = tab.section === "pinned" && !tab.suspended;
  const formattedUrl = useMemo(() => displayUrl(tab.url), [tab.url]);
  const label = tab.title.trim() || formattedUrl;
  const isPrivate = Boolean(tab.private || isPrivateBrowserProfileId(tab.profileId));
  const worktree = localWorkspaceKeys !== undefined
    ? (() => {
        const workspaceKey = tab.originWorkspaceKey ?? tab.worktreeTag?.workspaceId;
        const visible = resolveVisibleWorkspaceTag(workspaceKey, localWorkspaceKeys);
        if (visible === null) return null;
        return tab.worktreeTag ? worktreeTagLabel(tab.worktreeTag) : visible;
      })()
    : (tab.worktreeTag ? worktreeTagLabel(tab.worktreeTag) : null);
  const errorText = tabErrorText(tab);
  const errorTextId = useId();
  const attachment = useBrowserAgentAttachment(tab.browserId);
  const liveViewOffer = syncedTabActions?.liveViewOffer ?? buildLiveViewOffer(remoteLiveTab);
  const handleViewLive = syncedTabActions?.onViewLiveOnMachine ?? onViewLiveOnMachine;

  const openTabMenu = (position: NativeMenuPoint) => {
    menuAbort.current?.abort();
    const controller = new AbortController();
    menuAbort.current = controller;
    void openMahoTabContextMenu({
      tab,
      store,
      position,
      signal: controller.signal,
      attachment,
      onOpenBesideTerminal,
      onClose,
      syncedActions: syncedTabActions || liveViewOffer || handleViewLive
        ? {
            ...syncedTabActions,
            liveViewOffer,
            onViewLiveOnMachine: handleViewLive,
          }
        : undefined,
    }).catch((error: unknown) => toastError(error, tr("Couldn't open the tab menu.", "탭 메뉴를 열지 못했습니다.")));
  };

  return (
    <div
      ref={setNodeRef}
      className="maho-row maho-tab-row"
      data-selected={active ? "true" : undefined}
      data-dragging={isDragging ? "true" : undefined}
      data-suspended={tab.suspended ? "true" : undefined}
      data-error={tab.hydrationError ?? undefined}
      data-beside={onOpenBesideTerminal ? "true" : undefined}
      onKeyDown={(event) => {
        handleContextMenuKeyDown(event, openTabMenu);
      }}
      onContextMenu={(event) => {
        event.preventDefault();
        event.stopPropagation();
        openTabMenu({ x: event.clientX, y: event.clientY });
      }}
      style={{ transform: CSS.Transform.toString(transform), transition }}
    >
      <button
        ref={setActivatorNodeRef}
        type="button"
        className="maho-tab-row__grip"
        aria-label={`Reorder ${label}`}
        {...attributes}
        {...listeners}
      >
        <GripVertical aria-hidden="true" />
      </button>
      <button
        type="button"
        className="maho-tab-row__main"
        aria-label={`${sectionLabel ? `${sectionLabel}: ` : ""}${label}`}
        aria-describedby={errorText ? errorTextId : undefined}
        aria-current={active ? "page" : undefined}
        title={errorText ? `${formattedUrl}\n${errorText}` : formattedUrl}
        data-browser-id={tab.browserId}
        onClick={() => { void activateMahoTab(store, tab.browserId, onActivate).catch((error: unknown) => toastError(error, tr("Couldn't restore the tab.", "탭을 복원하지 못했습니다."))); }}
      >
        <span className="maho-row__icon maho-tab-row__icon">
          {tab.faviconUrl ? (
            <img src={tab.faviconUrl} alt="" width={17} height={17} />
          ) : (
            <Globe aria-hidden="true" />
          )}
        </span>
        <span className="maho-tab-row__title">{label}</span>
        {isPrivate ? (
          <span
            className="maho-private-indicator"
            title="Private tab"
            data-testid={`maho-private-${tab.browserId}`}
          >
            <EyeOff role="img" aria-label="Private tab" />
          </span>
        ) : null}
        {worktree ? (
          <span
            className="maho-worktree-tag"
            title={`Worktree ${tab.worktreeTag?.worktreePath ?? worktree}`}
            data-testid={`maho-worktree-tag-${tab.browserId}`}
          >
            {worktree}
          </span>
        ) : null}
        {tab.remotelyClosed ? (
          <span
            className="maho-tab-row__remote-closed"
            title={`Closed on ${tab.remotelyClosed.machineName}`}
            data-testid={`maho-tab-remote-closed-${tab.browserId}`}
          >
            {`Closed on ${tab.remotelyClosed.machineName}`}
          </span>
        ) : null}
        {tab.agentControlled ? <span className="maho-agent-badge" title="Agent controlled" aria-hidden="true" /> : null}
        {attachment ? (
          <span
            className="maho-agent-attached"
            title={`${attachment.label} is attached to this tab`}
            data-testid={`maho-agent-attached-${tab.browserId}`}
          >
            <Bot aria-hidden="true" />
            <span className="sr-only">{`${attachment.label} attached`}</span>
          </span>
        ) : null}
        {errorText ? (
          <span className="maho-tab-row__error" title={errorText} data-testid={`maho-tab-error-${tab.browserId}`} aria-hidden="true">
            <CircleAlert />
          </span>
        ) : null}
      </button>
      {/* WebKit does not expose aria-description, and the error icon is decorative, so the
          description is real (visually hidden) text the main button points at. */}
      {errorText ? <span id={errorTextId} className="sr-only">{errorText}</span> : null}
      <span className="maho-tab-row__actions">
        {liveViewOffer && handleViewLive ? (
          <button
            type="button"
            className="maho-row__action maho-tab-row__live-view"
            aria-label={liveViewOffer.label}
            title={liveViewOffer.label}
            data-testid={`maho-view-live-${tab.browserId}`}
            onClick={(event) => {
              event.stopPropagation();
              handleViewLive(tab.browserId, liveViewOffer);
            }}
          >
            <Monitor aria-hidden="true" />
          </button>
        ) : null}
        {onOpenBesideTerminal ? (
          <button
            type="button"
            className="maho-row__action maho-tab-row__beside"
            aria-label={`Open ${label} beside terminal`}
            title="Open beside terminal"
            data-testid={`maho-open-beside-${tab.browserId}`}
            onClick={(event) => {
              event.stopPropagation();
              onOpenBesideTerminal(tab.browserId);
            }}
          >
            <PanelRight aria-hidden="true" />
          </button>
        ) : null}
        {onClose ? (
          <button
            type="button"
            className="maho-row__action"
            aria-label={`${unload ? "Unload" : "Close"} ${label}`}
            title={unload ? "Unload tab" : "Close tab"}
            onClick={(event) => {
              event.stopPropagation();
              if (unload) void suspendMahoTab(store, tab.browserId).catch((error: unknown) => toastError(error, tr("Couldn't unload the tab.", "탭을 언로드하지 못했습니다.")));
              else onClose(tab.browserId);
            }}
          >
            {unload ? <Minus aria-hidden="true" /> : <X aria-hidden="true" />}
          </button>
        ) : null}
      </span>
    </div>
  );
});
