import { ArrowRight, Monitor, RefreshCw, RotateCcw, WifiOff, X } from "lucide-react";

import type { LiveViewOffer } from "../../lib/syncedTabBehavior";
import type {
  BrowserTabRemotelyClosed,
  BrowserTabRemoteNavigation,
} from "../../state/browserStore";

export type SyncedTabNavigationBannerProps = {
  pending: BrowserTabRemoteNavigation;
  onGo: () => void;
  onDismiss: () => void;
};

/** Non-blocking banner shown on a live tab when another machine navigates to a newer URL. */
export function SyncedTabNavigationBanner({
  pending,
  onGo,
  onDismiss,
}: SyncedTabNavigationBannerProps) {
  return (
    <div
      role="status"
      data-testid="synced-tab-navigation-banner"
      className="maho-synced-banner maho-synced-banner--nav"
    >
      <div className="maho-synced-banner__copy">
        <span className="maho-synced-banner__label">{pending.label}</span>
        <span className="maho-synced-banner__detail" title={pending.url}>
          {pending.url}
        </span>
      </div>
      <div className="maho-synced-banner__actions">
        <button
          type="button"
          className="maho-synced-banner__button maho-synced-banner__button--primary"
          data-testid="synced-tab-nav-go"
          onClick={onGo}
        >
          <span>Go</span>
          <ArrowRight aria-hidden="true" />
        </button>
        <button
          type="button"
          className="maho-synced-banner__icon-button"
          aria-label="Dismiss newer address"
          title="Dismiss"
          data-testid="synced-tab-nav-dismiss"
          onClick={onDismiss}
        >
          <X aria-hidden="true" />
        </button>
      </div>
    </div>
  );
}

export type SyncedTabRemotelyClosedBannerProps = {
  remotelyClosed: BrowserTabRemotelyClosed;
  onKeepOpen: () => void;
  onCloseNow: () => void;
};

/**
 * Non-blocking banner shown on a protected live tab that another machine closed.
 * Stays open until the user leaves it, closes it, or clicks "Keep open (Undo)" (new `tabId`).
 */
export function SyncedTabRemotelyClosedBanner({
  remotelyClosed,
  onKeepOpen,
  onCloseNow,
}: SyncedTabRemotelyClosedBannerProps) {
  return (
    <div
      role="status"
      data-testid="synced-tab-closed-banner"
      className="maho-synced-banner maho-synced-banner--closed"
    >
      <div className="maho-synced-banner__copy">
        <span className="maho-synced-banner__label">
          {`Closed on ${remotelyClosed.machineName}`}
        </span>
        <span className="maho-synced-banner__detail">
          Kept open while in use. Closes automatically when you leave it.
        </span>
      </div>
      <div className="maho-synced-banner__actions">
        <button
          type="button"
          className="maho-synced-banner__button maho-synced-banner__button--primary"
          data-testid="synced-tab-closed-keep"
          onClick={onKeepOpen}
        >
          <RotateCcw aria-hidden="true" />
          <span>Keep open (Undo)</span>
        </button>
        <button
          type="button"
          className="maho-synced-banner__button"
          data-testid="synced-tab-closed-dismiss"
          onClick={onCloseNow}
        >
          Close now
        </button>
      </div>
    </div>
  );
}

export type SyncedTabLiveViewChipProps = {
  offer: LiveViewOffer;
  active?: boolean;
  onOpenLiveView: (offer: LiveViewOffer) => void;
  onReturnToLocal?: () => void;
};

/**
 * Chip offering `"View live on <machine>"` when the tab is live on another online machine,
 * or showing `"Viewing live on <machine>"` while the screencast pane is active.
 */
export function SyncedTabLiveViewChip({
  offer,
  active = false,
  onOpenLiveView,
  onReturnToLocal,
}: SyncedTabLiveViewChipProps) {
  if (active) {
    return (
      <div
        role="status"
        data-testid="synced-tab-live-view-active"
        className="maho-synced-banner maho-synced-banner--live"
      >
        <div className="maho-synced-banner__copy">
          <Monitor className="maho-synced-banner__icon" aria-hidden="true" />
          <span className="maho-synced-banner__label">
            {`Viewing live on ${offer.machineName}`}
          </span>
        </div>
        {onReturnToLocal ? (
          <div className="maho-synced-banner__actions">
            <button
              type="button"
              className="maho-synced-banner__button"
              data-testid="synced-tab-live-open-local"
              onClick={onReturnToLocal}
            >
              Open locally
            </button>
          </div>
        ) : null}
      </div>
    );
  }

  return (
    <button
      type="button"
      className="maho-live-view-chip"
      data-testid="synced-tab-live-view-chip"
      title={offer.label}
      onClick={() => onOpenLiveView(offer)}
    >
      <Monitor aria-hidden="true" />
      <span>{offer.label}</span>
    </button>
  );
}

export type SyncedTabOfflineLocalhostViewProps = {
  machineName: string;
  url: string;
  onRetry?: () => void;
};

/**
 * Offline placeholder for a `localhost` tab owned by another machine that is currently offline.
 * Never loads a broken local page on this machine.
 */
export function SyncedTabOfflineLocalhostView({
  machineName,
  url,
  onRetry,
}: SyncedTabOfflineLocalhostViewProps) {
  return (
    <div
      className="maho-canvas__empty maho-synced-offline"
      role="status"
      data-testid="synced-tab-offline-localhost"
      data-machine-name={machineName}
    >
      <div className="maho-canvas__session-error">
        <div className="maho-canvas__session-error-icon" aria-hidden="true">
          <WifiOff aria-hidden="true" />
        </div>
        <div className="maho-canvas__session-error-copy">
          <h2 className="maho-canvas__session-error-title">{`Only on ${machineName}`}</h2>
          <p className="maho-canvas__session-error-description">
            {`${url} runs locally on ${machineName}, which is currently offline. Bring ${machineName} online to view it live.`}
          </p>
        </div>
        {onRetry ? (
          <button
            type="button"
            className="maho-search-pill maho-canvas__session-error-action"
            data-testid="synced-tab-offline-retry"
            onClick={onRetry}
          >
            <RefreshCw aria-hidden="true" />
            <span>Retry</span>
          </button>
        ) : null}
      </div>
    </div>
  );
}

export type SyncedTabBannerStackProps = {
  remotelyClosed?: BrowserTabRemotelyClosed | null;
  pendingRemoteNavigation?: BrowserTabRemoteNavigation | null;
  liveViewOffer?: LiveViewOffer | null;
  activeLiveView?: LiveViewOffer | null;
  canReturnToLocal?: boolean;
  onGoToRemoteNavigation?: () => void;
  onDismissRemoteNavigation?: () => void;
  onKeepRemotelyClosed?: () => void;
  onCloseRemotelyClosed?: () => void;
  onOpenLiveView?: (offer: LiveViewOffer) => void;
  onReturnToLocal?: () => void;
};

/** Combines non-blocking synced-tab banners for one pane above the page surface. */
export function SyncedTabBannerStack({
  remotelyClosed,
  pendingRemoteNavigation,
  liveViewOffer,
  activeLiveView,
  canReturnToLocal = true,
  onGoToRemoteNavigation,
  onDismissRemoteNavigation,
  onKeepRemotelyClosed,
  onCloseRemotelyClosed,
  onOpenLiveView,
  onReturnToLocal,
}: SyncedTabBannerStackProps) {
  const showClosed = Boolean(remotelyClosed && onKeepRemotelyClosed && onCloseRemotelyClosed);
  const showNav = Boolean(!activeLiveView && pendingRemoteNavigation && onGoToRemoteNavigation && onDismissRemoteNavigation);
  const showActiveLive = Boolean(activeLiveView && onOpenLiveView);
  const showLiveChip = Boolean(!activeLiveView && liveViewOffer && onOpenLiveView);

  if (!showClosed && !showNav && !showActiveLive && !showLiveChip) return null;

  return (
    <div className="maho-synced-banner-stack" data-testid="synced-tab-banner-stack">
      {showClosed && remotelyClosed ? (
        <SyncedTabRemotelyClosedBanner
          remotelyClosed={remotelyClosed}
          onKeepOpen={onKeepRemotelyClosed!}
          onCloseNow={onCloseRemotelyClosed!}
        />
      ) : null}
      {showNav && pendingRemoteNavigation ? (
        <SyncedTabNavigationBanner
          pending={pendingRemoteNavigation}
          onGo={onGoToRemoteNavigation!}
          onDismiss={onDismissRemoteNavigation!}
        />
      ) : null}
      {showActiveLive && activeLiveView ? (
        <SyncedTabLiveViewChip
          offer={activeLiveView}
          active
          onOpenLiveView={onOpenLiveView!}
          onReturnToLocal={canReturnToLocal ? onReturnToLocal : undefined}
        />
      ) : null}
      {showLiveChip && liveViewOffer ? (
        <div className="maho-synced-banner-stack__chip-row">
          <SyncedTabLiveViewChip
            offer={liveViewOffer}
            onOpenLiveView={onOpenLiveView!}
          />
        </div>
      ) : null}
    </div>
  );
}
