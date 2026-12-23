import { toast } from "sonner";
import { requestBrowserAgentAction, type BrowserAgentAttachment } from "../../../lib/browserAgentAttach";
import { copyTextToClipboard } from "../../../lib/clipboard";
import { openContextMenu, type NativeMenuEntry, type NativeMenuPoint } from "../../../lib/contextMenu";
import type { BrowserStore, BrowserStoreTab } from "../../../state/browserStore";
import {
  addTabToFavorites,
  moveTabToPinned,
  moveTabToToday,
  suspendMahoTab,
} from "./mahoBrowserTabActions";

export type OpenMahoTabContextMenuOptions = {
  tab: BrowserStoreTab;
  store: BrowserStore;
  position: NativeMenuPoint;
  signal?: AbortSignal;
  attachment: BrowserAgentAttachment | null;
  onOpenBesideTerminal?: (browserId: string) => void;
  onClose?: (browserId: string) => void;
};

/**
 * Shared context menu for Maho sidebar rows (Pinned, Folders, Today) and Favorites grid tiles.
 */
export function openMahoTabContextMenu({
  tab,
  store,
  position,
  signal,
  attachment,
  onOpenBesideTerminal,
  onClose,
}: OpenMahoTabContextMenuOptions): Promise<() => void> {
  const canUnload = tab.section === "pinned" && !tab.suspended;
  const hasUrl = Boolean(tab.url.trim() && tab.url !== "about:blank");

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

  if (onClose) {
    items.push({ kind: "separator" });
    items.push({ kind: "item", id: "close", label: "Close Tab", destructive: true });
  }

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
        void suspendMahoTab(store, tab.browserId).catch(() => toast.error("Could not unload tab"));
      } else if (id === "open-beside") {
        onOpenBesideTerminal?.(tab.browserId);
      } else if (id === "copy-url" && hasUrl) {
        void copyTextToClipboard(tab.url).then(
          (ok) => {
            if (ok) toast.success("Copied URL");
            else toast.error("Failed to copy URL");
          },
          () => toast.error("Failed to copy URL"),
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
