// Unified Aside-style per-pane contents header for Browser mode:
//   `< > ↻   [security] host | Page Title               [split] [copy] 🔑 [pinned...] 🧩 ⋯ [Ask Agent]`
//
// The 36px strip aligns flush with the sidebar titlebar (`h-titlebar`) and acts as the window
// drag handle across its open space (`data-tauri-drag-region`), while interactive controls opt
// out with `no-drag`.

import { isTauri } from "@tauri-apps/api/core";
import {
  ChevronLeft,
  ChevronRight,
  Code2,
  EyeOff,
  KeyRound,
  Languages,
  Link,
  MoreHorizontal,
  Printer,
  Puzzle,
  RotateCw,
  Search,
} from "lucide-react";
import { useEffect, useRef, useState, type ReactNode } from "react";

import { openBrowserExtensionPage, openSettingsSection } from "../../../lib/browserExtensions";
import { isPrivateBrowserProfileId } from "../../../lib/browserSettings";
import { printBrowser } from "../../../lib/browserSystem";
import { useBrowserTabNavigation } from "../../../lib/browserTabNavigation";
import {
  BROWSER_SHORTCUT_EVENT,
  focusAppWebview,
  openBrowserDevtools,
  type BrowserShortcutRequestedPayload,
} from "../../../lib/browserTauri";
import type { BrowserStoreTab } from "../../../state/browserStore";
import { dispatchBrowserPaneTool } from "../../BrowserPane";
import { BrowserExtensionsPopover, usePinnedBrowserExtensions } from "../BrowserExtensionsPopover";
import { UrlSecurityIcon, useUrlSecurity } from "../UrlSecurityIcon";
import { useEngineDrawsChrome } from "../useEngineDrawsChrome";
import { reportMahoActionFailure } from "./browserModeShortcutEvent";

export const MAHO_SEARCH_PLACEHOLDER = "Search or Enter URL...";

export function mahoHeaderHostText(url: string | null | undefined): string {
  if (!url || url === "about:blank") return MAHO_SEARCH_PLACEHOLDER;
  try {
    const parsed = new URL(url);
    if (parsed.protocol === "file:") {
      let decoded = parsed.pathname;
      try {
        decoded = decodeURIComponent(parsed.pathname);
      } catch {
        // Keep raw pathname when percent-encoding is malformed.
      }
      const segments = decoded.split("/").filter(Boolean);
      return segments.length > 0 ? segments[segments.length - 1] : "/";
    }
    if (parsed.protocol === "chrome:" || parsed.protocol === "chrome-extension:") {
      return parsed.hostname ? `${parsed.protocol}//${parsed.hostname}` : MAHO_SEARCH_PLACEHOLDER;
    }
    if (!parsed.hostname) return MAHO_SEARCH_PLACEHOLDER;
    return parsed.hostname.replace(/^www\./, "");
  } catch {
    return MAHO_SEARCH_PLACEHOLDER;
  }
}

/** Secondary page title shown beside the domain (`host | title`), omitted when redundant. */
export function mahoHeaderTitleText(
  title: string | null | undefined,
  url: string | null | undefined,
  host: string,
): string | null {
  const cleaned = title?.trim();
  if (!cleaned) return null;
  if (cleaned === host || cleaned === url || cleaned === MAHO_SEARCH_PLACEHOLDER) return null;
  if (cleaned.replace(/^www\./i, "").toLowerCase() === host.toLowerCase()) return null;
  return cleaned;
}

export type MahoContentsHeaderProps = {
  tab: BrowserStoreTab | null;
  active: boolean;
  onBack?: () => void;
  onForward?: () => void;
  onReload?: () => void;
  onOpenAddress?: () => void;
  onCopyUrl?: (url: string) => void;
  onOpenVault?: () => void;
  onOpenExtensions?: () => void;
  agentPanelOpen?: boolean;
  onToggleAgentPanel?: () => void;
  onActivate?: () => void;
  /** Left padding in pixels to clear macOS window traffic lights when the sidebar is collapsed. */
  trafficLightClearancePx?: number;
  trailing?: ReactNode;
};

export function MahoContentsHeader({
  tab,
  active,
  onBack,
  onForward,
  onReload,
  onOpenAddress,
  onCopyUrl,
  onOpenVault,
  onOpenExtensions,
  agentPanelOpen = false,
  onToggleAgentPanel,
  onActivate,
  trafficLightClearancePx = 0,
  trailing,
}: MahoContentsHeaderProps) {
  const host = mahoHeaderHostText(tab?.url);
  const hasPage = Boolean(tab && tab.url && tab.url !== "about:blank");
  const titleText = hasPage ? mahoHeaderTitleText(tab?.title, tab?.url, host) : null;
  const security = useUrlSecurity(tab?.url ?? "", tab?.browserId);
  const address = security ? `${host}, ${security.label}` : host;
  const navigation = useBrowserTabNavigation(
    tab?.browserId ?? "",
    Boolean(tab?.canGoBack),
    Boolean(tab?.canGoForward),
  );
  const isPrivate = Boolean(tab && (tab.private || isPrivateBrowserProfileId(tab.profileId)));
  const engineDrawsChrome = useEngineDrawsChrome(tab?.engine, tab?.browserId);

  const isChromiumTab = Boolean(tab && (!tab.engine || tab.engine === "chromium"));
  const canUseExtensionsPopover = Boolean(isChromiumTab && !isPrivate && isTauri());
  const pinnedExtensions = usePinnedBrowserExtensions(
    tab?.profileId,
    Boolean(isChromiumTab && !isPrivate),
  );

  const [extensionsPopoverOpen, setExtensionsPopoverOpen] = useState(false);
  const [moreMenuOpen, setMoreMenuOpen] = useState(false);
  const moreMenuRef = useRef<HTMLDivElement>(null);
  const moreAnchorRef = useRef<HTMLDivElement>(null);
  const extensionsAnchorRef = useRef<HTMLDivElement>(null);

  useEffect(() => {
    setExtensionsPopoverOpen(false);
    setMoreMenuOpen(false);
  }, [tab?.browserId]);

  useEffect(() => {
    if (!moreMenuOpen) return;
    moreMenuRef.current?.focus();
    void focusAppWebview()
      .catch(() => undefined)
      .then(() => moreMenuRef.current?.focus());

    const closeOnEscape = (event: KeyboardEvent) => {
      if (event.key !== "Escape" || event.defaultPrevented) return;
      event.preventDefault();
      setMoreMenuOpen(false);
    };
    const closeOnOutsidePointerDown = (event: PointerEvent) => {
      const target = event.target as Node | null;
      if (moreMenuRef.current && target && moreMenuRef.current.contains(target)) return;
      if (moreAnchorRef.current && target && moreAnchorRef.current.contains(target)) return;
      setMoreMenuOpen(false);
    };

    window.addEventListener("keydown", closeOnEscape, true);
    document.addEventListener("pointerdown", closeOnOutsidePointerDown, true);
    return () => {
      window.removeEventListener("keydown", closeOnEscape, true);
      document.removeEventListener("pointerdown", closeOnOutsidePointerDown, true);
    };
  }, [moreMenuOpen]);

  const handleOpenVault = () => {
    if (onOpenVault) {
      onOpenVault();
      return;
    }
    openSettingsSection("browser", "browser-passwords");
  };

  const handleOpenExtensions = () => {
    if (isPrivate) return;
    if (onOpenExtensions) {
      onOpenExtensions();
      return;
    }
    if (canUseExtensionsPopover) {
      setMoreMenuOpen(false);
      setExtensionsPopoverOpen((open) => !open);
      return;
    }
    openSettingsSection("browser", "browser-extensions");
  };

  const handleToggleTranslate = () => {
    if (!tab || !hasPage) return;
    setMoreMenuOpen(false);
    dispatchBrowserPaneTool({ browserId: tab.browserId, action: "toggle-translate" });
  };

  const handleFindInPage = () => {
    if (!tab) return;
    setMoreMenuOpen(false);
    window.dispatchEvent(
      new CustomEvent<BrowserShortcutRequestedPayload>(BROWSER_SHORTCUT_EVENT, {
        detail: { browserId: tab.browserId, action: "find" },
      }),
    );
  };

  const handlePrintPage = () => {
    if (!tab || !hasPage) return;
    setMoreMenuOpen(false);
    void printBrowser(tab.browserId).catch(reportMahoActionFailure("Print"));
  };

  const handleOpenDevtools = () => {
    if (!tab || !hasPage) return;
    setMoreMenuOpen(false);
    void openBrowserDevtools(tab.browserId).catch(reportMahoActionFailure("Developer Tools"));
  };

  return (
    <div
      className="maho-contents-header"
      role="toolbar"
      aria-label="Page"
      data-maho-toolbar=""
      data-testid="maho-contents-header"
      data-active={active ? "true" : "false"}
      data-engine-chrome={engineDrawsChrome ? "true" : "false"}
      data-tauri-drag-region
      style={
        trafficLightClearancePx > 0
          ? { paddingLeft: `${trafficLightClearancePx + 8}px` }
          : undefined
      }
      onPointerDown={onActivate}
      onFocusCapture={onActivate}
    >
      {engineDrawsChrome ? null : (
        <>
          <div className="maho-contents-header__nav no-drag">
            <button
              type="button"
              className="maho-contents-header__button"
              aria-label="Back"
              title="Back"
              disabled={!tab || !navigation.canGoBack}
              onClick={onBack}
            >
              <ChevronLeft aria-hidden="true" />
            </button>
            <button
              type="button"
              className="maho-contents-header__button"
              aria-label="Forward"
              title="Forward"
              disabled={!tab || !navigation.canGoForward}
              onClick={onForward}
            >
              <ChevronRight aria-hidden="true" />
            </button>
            <button
              type="button"
              className="maho-contents-header__button"
              aria-label="Reload"
              title="Reload"
              disabled={!tab}
              onClick={onReload}
            >
              <RotateCw aria-hidden="true" className={tab?.loading ? "animate-spin" : undefined} />
            </button>
          </div>
          <button
            type="button"
            className="maho-contents-header__host no-drag"
            data-placeholder={hasPage ? "false" : "true"}
            aria-label={`Address: ${address}. Press Enter to edit`}
            title={hasPage && tab ? (titleText ? `${titleText} — ${tab.url}` : tab.url) : host}
            onClick={onOpenAddress}
          >
            {tab ? <UrlSecurityIcon url={tab.url} browserId={tab.browserId} /> : null}
            <span className="maho-contents-header__host-text">{host}</span>
            {titleText ? (
              <>
                <span className="maho-contents-header__divider" aria-hidden="true" />
                <span className="maho-contents-header__title-text" data-testid="maho-contents-header-title">
                  {titleText}
                </span>
              </>
            ) : null}
          </button>
        </>
      )}
      <span className="maho-contents-header__spacer" data-tauri-drag-region />
      <div className="maho-contents-header__actions no-drag">
        {isPrivate ? (
          <span
            className="maho-contents-header__private"
            title="Private tab"
            data-testid="maho-contents-header-private"
          >
            <EyeOff role="img" aria-label="Private tab" />
          </span>
        ) : null}
        <button
          type="button"
          className="maho-contents-header__button"
          aria-label="Copy URL"
          title="Copy URL"
          disabled={!hasPage}
          onClick={() => {
            if (tab && hasPage) onCopyUrl?.(tab.url);
          }}
        >
          <Link aria-hidden="true" />
        </button>
        {trailing}
        <button
          type="button"
          className="maho-contents-header__button"
          aria-label="Passwords"
          title="Passwords & Vault"
          data-testid="maho-contents-header-vault"
          onClick={handleOpenVault}
        >
          <KeyRound aria-hidden="true" />
        </button>
        {pinnedExtensions.map((ext) => (
          <button
            key={ext.id}
            type="button"
            className="maho-contents-header__button"
            title={ext.name}
            aria-label={ext.name}
            data-testid={`maho-contents-header-ext-${ext.id}`}
            onClick={() => {
              void openBrowserExtensionPage({ kind: "popup", id: ext.id }, tab?.profileId ?? undefined).catch(
                reportMahoActionFailure(ext.name),
              );
            }}
          >
            {ext.iconDataUrl ? (
              <img src={ext.iconDataUrl} alt="" className="maho-contents-header__ext-icon" aria-hidden="true" />
            ) : (
              <Puzzle aria-hidden="true" />
            )}
          </button>
        ))}
        <div ref={extensionsAnchorRef} className="maho-contents-header__popover-anchor">
          <button
            type="button"
            className="maho-contents-header__button"
            aria-label="Extensions"
            title={isPrivate ? "Extensions are disabled in Private tabs" : "Extensions"}
            disabled={isPrivate}
            aria-haspopup={canUseExtensionsPopover && !onOpenExtensions ? "dialog" : undefined}
            aria-expanded={canUseExtensionsPopover && !onOpenExtensions ? extensionsPopoverOpen : undefined}
            data-testid="maho-contents-header-extensions"
            onClick={handleOpenExtensions}
          >
            <Puzzle aria-hidden="true" />
          </button>
          <BrowserExtensionsPopover
            open={extensionsPopoverOpen}
            onClose={() => setExtensionsPopoverOpen(false)}
            profileId={tab?.profileId}
            anchorRef={extensionsAnchorRef}
          />
        </div>
        <div ref={moreAnchorRef} className="maho-contents-header__popover-anchor">
          <button
            type="button"
            className="maho-contents-header__button"
            aria-label="More page tools"
            title="More page tools"
            aria-haspopup="dialog"
            aria-expanded={moreMenuOpen}
            data-testid="maho-contents-header-more"
            onClick={() => {
              setExtensionsPopoverOpen(false);
              setMoreMenuOpen((open) => !open);
            }}
          >
            <MoreHorizontal aria-hidden="true" />
          </button>
          {moreMenuOpen ? (
            <div
              ref={moreMenuRef}
              role="dialog"
              aria-label="Page tools"
              data-slot="menu-popup"
              data-testid="maho-contents-header-more-menu"
              data-native-terminal-occlusion="rect"
              tabIndex={-1}
              className="maho-contents-header__more-menu"
            >
              <button
                type="button"
                className="maho-contents-header__more-item"
                disabled={!hasPage}
                onClick={handleToggleTranslate}
              >
                <Languages aria-hidden="true" />
                <span>Translate page</span>
              </button>
              <button
                type="button"
                className="maho-contents-header__more-item"
                disabled={!tab}
                onClick={handleFindInPage}
              >
                <Search aria-hidden="true" />
                <span>Find in page</span>
              </button>
              <button
                type="button"
                className="maho-contents-header__more-item"
                disabled={!hasPage}
                onClick={handlePrintPage}
              >
                <Printer aria-hidden="true" />
                <span>Print page</span>
              </button>
              <button
                type="button"
                className="maho-contents-header__more-item"
                disabled={!hasPage}
                onClick={handleOpenDevtools}
              >
                <Code2 aria-hidden="true" />
                <span>Developer Tools</span>
              </button>
            </div>
          ) : null}
        </div>
        {onToggleAgentPanel ? (
          <button
            type="button"
            className="maho-contents-header__ask"
            aria-label="Ask Agent"
            aria-pressed={agentPanelOpen}
            title="Ask Agent"
            data-testid="maho-contents-header-ask-agent"
            onClick={onToggleAgentPanel}
          >
            Ask Agent
          </button>
        ) : null}
      </div>
    </div>
  );
}
