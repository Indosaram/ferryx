import { toast } from "sonner";
import { toastError } from "../../../lib/toastError";
import { tr } from "../../../mail/app/i18n/language";
import { requestBrowserAgentAction, type BrowserAgentAttachment } from "../../../lib/browserAgentAttach";
import { isPrivateBrowserProfileId } from "../../../lib/browserSettings";
import { copyTextToClipboard } from "../../../lib/clipboard";
import { openContextMenu, type NativeMenuEntry, type NativeMenuPoint } from "../../../lib/contextMenu";
import type { LiveViewOffer } from "../../../lib/syncedTabBehavior";
import type { BrowserStore, BrowserStoreTab } from "../../../state/browserStore";
import {
  addTabToFavorites,
  moveTabToPinned,
  moveTabToToday,
  suspendMahoTab,
} from "./mahoBrowserTabActions";

/** Online peer machine target offered by Todo 15 ("Use this login on <machine>"). */
export type SendLoginToMachineTarget = {
  machineId: string;
  machineName: string;
  hostId?: string;
};

/** Optional custom context-menu item injected by downstream synced-tab features. */
export type SyncedTabExtraMenuItem = {
  id: string;
  label: string;
  enabled?: boolean;
  destructive?: boolean;
  onSelect: (tab: BrowserStoreTab) => void;
};

/**
 * Extension hook carried by tab rows, favorites tiles, and the browser shell for cross-machine
 * tab actions (Todo 14 "View live on <machine>" and Todo 15 "Use this login on <machine>").
 */
export type SyncedTabActions = {
  /** Remote machine where this tab is currently live. */
  liveViewOffer?: LiveViewOffer | null;
  /** Opens this tab through the existing `RemoteBrowserPane` on the remote machine. */
  onViewLiveOnMachine?: (browserId: string, offer: LiveViewOffer) => void;
  /** Todo 15 hook: machines eligible for `"Use this login on <machine>"`. */
  sendLoginTargets?: readonly SendLoginToMachineTarget[];
  /** Todo 15 hook: invoked when the user picks `"Use this login on <machine>"`. */
  onSendLoginToMachine?: (browserId: string, target: SendLoginToMachineTarget) => void;
  /** Optional custom entries appended before Close Tab. */
  extraMenuItems?: readonly SyncedTabExtraMenuItem[];
};

export type OpenMahoTabContextMenuOptions = {
  tab: BrowserStoreTab;
  store: BrowserStore;
  position: NativeMenuPoint;
  signal?: AbortSignal;
  attachment: BrowserAgentAttachment | null;
  onOpenBesideTerminal?: (browserId: string) => void;
  onClose?: (browserId: string) => void;
  /** Cross-machine synced-tab actions (Todo 14 live view + Todo 15 send-login slot). */
  syncedActions?: SyncedTabActions;
  /** Direct shorthand for `syncedActions.liveViewOffer`. */
  liveViewOffer?: LiveViewOffer | null;
  /** Direct shorthand for `syncedActions.onViewLiveOnMachine`. */
  onViewLiveOnMachine?: (browserId: string, offer: LiveViewOffer) => void;
  /** Direct shorthand for `syncedActions.onSendLoginToMachine`. */
  onSendLoginToMachine?: (browserId: string, target: SendLoginToMachineTarget) => void;
};

const SEND_LOGIN_PREFIX = "send-login:";
const EXTRA_ITEM_PREFIX = "synced-extra:";

/** Builds the deterministic context-menu entry list for a Maho tab row or favorite tile. */
export function buildMahoTabContextMenuItems(
  options: Pick<
    OpenMahoTabContextMenuOptions,
    | "tab"
    | "attachment"
    | "onOpenBesideTerminal"
    | "onClose"
    | "syncedActions"
    | "liveViewOffer"
    | "onViewLiveOnMachine"
    | "onSendLoginToMachine"
  >,
): NativeMenuEntry[] {
  const { tab, attachment, onOpenBesideTerminal, onClose, syncedActions } = options;
  const canUnload = tab.section === "pinned" && !tab.suspended;
  const hasUrl = Boolean(tab.url.trim() && tab.url !== "about:blank");
  const liveViewOffer = syncedActions?.liveViewOffer ?? options.liveViewOffer ?? null;
  const onViewLive = syncedActions?.onViewLiveOnMachine ?? options.onViewLiveOnMachine;
  const sendLoginTargets = syncedActions?.sendLoginTargets ?? [];
  const onSendLogin = syncedActions?.onSendLoginToMachine ?? options.onSendLoginToMachine;
  const extraItems = syncedActions?.extraMenuItems ?? [];

  const items: NativeMenuEntry[] = [];
  if (tab.section === "favorite") {
    items.push({ kind: "item", id: "unfavorite", label: "Remove from Favorites" });
    items.push({ kind: "item", id: "pin", label: "Move to Pinned" });
  } else if (tab.section === "pinned") {
    items.push({ kind: "item", id: "pin", label: "Unpin to Today" });
    items.push({ kind: "item", id: "favorite", label: "Add to Favorites" });
    if (canUnload) {
      items.push({ kind: "item", id: "unload", label: "Unload Tab" });
    }
  } else {
    items.push({ kind: "item", id: "pin", label: "Pin Tab" });
    items.push({ kind: "item", id: "favorite", label: "Add to Favorites" });
  }

  items.push({ kind: "separator" });
  if (liveViewOffer && onViewLive) {
    items.push({ kind: "item", id: "view-live-on-machine", label: liveViewOffer.label });
  }
  const isPrivateTab = Boolean(tab.private || isPrivateBrowserProfileId(tab.profileId));
  if (onSendLogin && sendLoginTargets.length > 0 && hasUrl && !isPrivateTab) {
    for (const target of sendLoginTargets) {
      items.push({
        kind: "item",
        id: `${SEND_LOGIN_PREFIX}${target.machineId}`,
        label: `Use this login on ${target.machineName}`,
      });
    }
  }
  if (onOpenBesideTerminal) {
    items.push({ kind: "item", id: "open-beside", label: "Open Beside Terminal" });
  }
  items.push({ kind: "item", id: "copy-url", label: "Copy URL", enabled: hasUrl });

  items.push({ kind: "separator" });
  items.push(
    attachment
      ? { kind: "item", id: "agent-detach", label: `Detach ${attachment.label}` }
      : { kind: "item", id: "agent-attach", label: "Attach Agent to This Tab…" },
  );
  items.push({ kind: "item", id: "agent-ask-selection", label: "Ask Agent About Selection" });

  if (extraItems.length > 0) {
    items.push({ kind: "separator" });
    for (const extra of extraItems) {
      items.push({
        kind: "item",
        id: `${EXTRA_ITEM_PREFIX}${extra.id}`,
        label: extra.label,
        ...(extra.enabled !== undefined ? { enabled: extra.enabled } : {}),
        ...(extra.destructive ? { destructive: true } : {}),
      });
    }
  }

  if (onClose) {
    items.push({ kind: "separator" });
    items.push({ kind: "item", id: "close", label: "Close Tab", destructive: true });
  }

  return items;
}

/**
 * Shared context menu for Maho sidebar rows (Pinned, Folders, Today) and Favorites grid tiles.
 */
export function openMahoTabContextMenu(options: OpenMahoTabContextMenuOptions): Promise<() => void> {
  const {
    tab,
    store,
    position,
    signal,
    onOpenBesideTerminal,
    onClose,
    syncedActions,
  } = options;
  const hasUrl = Boolean(tab.url.trim() && tab.url !== "about:blank");
  const liveViewOffer = syncedActions?.liveViewOffer ?? options.liveViewOffer ?? null;
  const onViewLive = syncedActions?.onViewLiveOnMachine ?? options.onViewLiveOnMachine;
  const sendLoginTargets = syncedActions?.sendLoginTargets ?? [];
  const onSendLogin = syncedActions?.onSendLoginToMachine ?? options.onSendLoginToMachine;
  const extraItems = syncedActions?.extraMenuItems ?? [];

  const items = buildMahoTabContextMenuItems(options);

  return openContextMenu(
    "cmd_native_sidebar_context_menu",
    items,
    position,
    (id) => {
      if (id === "pin") {
        if (tab.section === "pinned") moveTabToToday(store, tab.browserId);
        else moveTabToPinned(store, tab.browserId);
      } else if (id === "unfavorite") {
        moveTabToToday(store, tab.browserId);
      } else if (id === "favorite") {
        addTabToFavorites(store, tab.browserId);
      } else if (id === "unload") {
        void suspendMahoTab(store, tab.browserId).catch((error: unknown) => toastError(error, tr("Couldn't unload the tab.", "탭을 언로드하지 못했습니다.")));
      } else if (id === "view-live-on-machine" && liveViewOffer && onViewLive) {
        onViewLive(tab.browserId, liveViewOffer);
      } else if (id.startsWith(SEND_LOGIN_PREFIX) && onSendLogin) {
        const machineId = id.slice(SEND_LOGIN_PREFIX.length);
        const target = sendLoginTargets.find((candidate) => candidate.machineId === machineId);
        if (target) onSendLogin(tab.browserId, target);
      } else if (id.startsWith(EXTRA_ITEM_PREFIX)) {
        const extraId = id.slice(EXTRA_ITEM_PREFIX.length);
        const item = extraItems.find((candidate) => candidate.id === extraId);
        item?.onSelect(tab);
      } else if (id === "open-beside") {
        onOpenBesideTerminal?.(tab.browserId);
      } else if (id === "copy-url" && hasUrl) {
        void copyTextToClipboard(tab.url).then(
          (ok) => {
            if (ok) toast.success(tr("Copied URL", "URL을 복사했습니다."));
            else toast.error(tr("Couldn't copy the URL.", "URL을 복사하지 못했습니다."));
          },
          (error: unknown) => toastError(error, tr("Couldn't copy the URL.", "URL을 복사하지 못했습니다.")),
        );
      } else if (id === "agent-attach") {
        requestBrowserAgentAction({ browserId: tab.browserId, action: "attach" });
      } else if (id === "agent-detach") {
        requestBrowserAgentAction({ browserId: tab.browserId, action: "detach" });
      } else if (id === "agent-ask-selection") {
        requestBrowserAgentAction({ browserId: tab.browserId, action: "ask-selection" });
      } else if (id === "close") {
        onClose?.(tab.browserId);
      }
    },
    { signal, ariaLabel: "Browser tab actions" },
  );
}
