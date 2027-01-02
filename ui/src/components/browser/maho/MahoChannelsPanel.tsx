// Maho Channels sidebar panel: Hub Slack, Telegram, and Discord connections for
// browser task routing. Never reads, stores, or displays bot tokens.

import {
  AlertCircle,
  Hash,
  LoaderCircle,
  MessageSquare,
  Radio,
  RefreshCw,
  Send,
  Settings,
  X,
} from "lucide-react";
import { useCallback, useEffect, useState } from "react";

import { openSettingsSection } from "../../../lib/browserExtensions";
import {
  extractParityError,
  listBrowserChannels,
  toggleBrowserChannel,
  type BrowserChannel,
  type BrowserChannelProvider,
} from "../../../lib/browserParityIpc";

function providerIcon(provider: BrowserChannelProvider) {
  switch (provider) {
    case "slack":
      return Hash;
    case "telegram":
      return Send;
    case "discord":
      return MessageSquare;
  }
}

function statusLabel(status: BrowserChannel["status"]): string {
  switch (status) {
    case "online":
      return "Online";
    case "attention":
      return "Needs attention";
    case "disconnected":
    default:
      return "Disconnected";
  }
}

function statusBadgeClass(status: BrowserChannel["status"]): string {
  switch (status) {
    case "online":
      return "bg-primary/15 text-primary";
    case "attention":
      return "bg-destructive/15 text-destructive";
    case "disconnected":
    default:
      return "bg-muted text-muted-foreground";
  }
}

export type MahoChannelsPanelProps = {
  onOpenSettings?: () => void;
  onClose?: () => void;
  listChannels?: typeof listBrowserChannels;
  toggleChannel?: typeof toggleBrowserChannel;
};

export function MahoChannelsPanel({
  onOpenSettings,
  onClose,
  listChannels = listBrowserChannels,
  toggleChannel = toggleBrowserChannel,
}: MahoChannelsPanelProps) {
  const [channels, setChannels] = useState<BrowserChannel[]>([]);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);
  const [busyId, setBusyId] = useState<string | null>(null);

  const load = useCallback(async () => {
    setLoading(true);
    setError(null);
    try {
      const items = await listChannels();
      setChannels(items);
    } catch (err) {
      setError(extractParityError(err, "Could not load connected channels.").message);
    } finally {
      setLoading(false);
    }
  }, [listChannels]);

  useEffect(() => {
    void load();
  }, [load]);

  const handleToggleRouting = async (channel: BrowserChannel) => {
    setBusyId(channel.id);
    setError(null);
    try {
      const updated = await toggleChannel(channel.id, !channel.browserRoutingEnabled);
      setChannels((current) => current.map((item) => (item.id === updated.id ? updated : item)));
    } catch (err) {
      setError(extractParityError(err, "Could not update browser task routing.").message);
    } finally {
      setBusyId((current) => (current === channel.id ? null : current));
    }
  };

  const handleOpenSettings = () => {
    if (onOpenSettings) {
      onOpenSettings();
      return;
    }
    openSettingsSection("remote");
  };

  const onlineCount = channels.filter((item) => item.status === "online").length;

  return (
    <section
      aria-label="Browser channels"
      data-testid="maho-channels-panel"
      className="flex h-full min-h-0 flex-col gap-2 px-2 py-2 text-[var(--maho-space-foreground,var(--foreground))]"
    >
      <header className="flex items-center justify-between gap-1.5">
        <div className="flex min-w-0 items-center gap-1.5">
          <Radio className="size-3.5 shrink-0 text-[var(--maho-space-muted-foreground,var(--muted-foreground))]" aria-hidden="true" />
          <h2 className="truncate text-xs font-semibold">Channels</h2>
          <span
            data-testid="maho-channels-online-count"
            className="rounded-full bg-[var(--maho-space-surface-hover,var(--surface-hover))] px-1.5 py-0.5 text-[10px] font-medium text-[var(--maho-space-muted-foreground,var(--muted-foreground))]"
          >
            {onlineCount}/{channels.length}
          </span>
        </div>
        <div className="flex items-center gap-1">
          <button
            type="button"
            aria-label="Refresh channels"
            title="Refresh channels"
            disabled={loading}
            onClick={() => void load()}
            className="inline-flex size-6 items-center justify-center rounded-md text-[var(--maho-space-muted-foreground,var(--muted-foreground))] transition-colors hover:bg-[var(--maho-space-surface-hover,var(--surface-hover))] hover:text-[var(--maho-space-foreground,var(--foreground))] disabled:opacity-40"
          >
            <RefreshCw className={`size-3 ${loading ? "animate-spin" : ""}`} aria-hidden="true" />
          </button>
          <button
            type="button"
            aria-label="Channel settings"
            title="Open Settings"
            data-testid="maho-channels-settings-btn"
            onClick={handleOpenSettings}
            className="inline-flex size-6 items-center justify-center rounded-md text-[var(--maho-space-muted-foreground,var(--muted-foreground))] transition-colors hover:bg-[var(--maho-space-surface-hover,var(--surface-hover))] hover:text-[var(--maho-space-foreground,var(--foreground))]"
          >
            <Settings className="size-3.5" aria-hidden="true" />
          </button>
          {onClose ? (
            <button
              type="button"
              aria-label="Close channels"
              onClick={onClose}
              className="inline-flex size-6 items-center justify-center rounded-md text-[var(--maho-space-muted-foreground,var(--muted-foreground))] transition-colors hover:bg-[var(--maho-space-surface-hover,var(--surface-hover))] hover:text-[var(--maho-space-foreground,var(--foreground))]"
            >
              <X className="size-3.5" aria-hidden="true" />
            </button>
          ) : null}
        </div>
      </header>

      {error ? (
        <div
          role="alert"
          data-testid="maho-channels-error"
          className="flex items-start gap-1.5 rounded-md border border-destructive/40 bg-destructive/10 px-2 py-1.5 text-[11px] text-destructive"
        >
          <AlertCircle className="mt-0.5 size-3 shrink-0" aria-hidden="true" />
          <span className="min-w-0 flex-1">{error}</span>
        </div>
      ) : null}

      <div className="flex min-h-0 flex-1 flex-col gap-1.5 overflow-y-auto">
        {loading && channels.length === 0 ? (
          <div className="flex items-center justify-center gap-2 py-6 text-[11px] text-[var(--maho-space-muted-foreground,var(--muted-foreground))]">
            <LoaderCircle className="size-3.5 animate-spin" aria-hidden="true" />
            <span>Loading channels…</span>
          </div>
        ) : (
          <ul aria-label="Connected chat channels" className="flex flex-col gap-1.5">
            {channels.map((channel) => {
              const Icon = providerIcon(channel.provider);
              const isBusy = busyId === channel.id;
              return (
                <li
                  key={channel.id}
                  data-testid={`maho-channel-row-${channel.provider}`}
                  data-status={channel.status}
                  className="flex flex-col gap-1.5 rounded-lg border border-border/50 bg-[var(--maho-space-surface-hover,var(--card))] p-2"
                >
                  <div className="flex items-center justify-between gap-2">
                    <div className="flex min-w-0 items-center gap-1.5">
                      <Icon className="size-3.5 shrink-0 text-[var(--maho-space-muted-foreground,var(--muted-foreground))]" aria-hidden="true" />
                      <span className="truncate text-xs font-medium">{channel.name}</span>
                    </div>
                    <span
                      data-testid={`maho-channel-status-${channel.provider}`}
                      className={`shrink-0 rounded-full px-1.5 py-0.5 text-[9px] font-semibold uppercase tracking-wide ${statusBadgeClass(channel.status)}`}
                    >
                      {statusLabel(channel.status)}
                    </span>
                  </div>

                  {channel.workspaceLabel || channel.projectLabel ? (
                    <div className="flex flex-wrap items-center gap-1 text-[10px] text-[var(--maho-space-muted-foreground,var(--muted-foreground))]">
                      {channel.workspaceLabel ? <span>{channel.workspaceLabel}</span> : null}
                      {channel.workspaceLabel && channel.projectLabel ? <span aria-hidden="true">·</span> : null}
                      {channel.projectLabel ? <span>{channel.projectLabel}</span> : null}
                    </div>
                  ) : null}

                  {channel.statusDetail ? (
                    <p className="text-[10px] text-[var(--maho-space-muted-foreground,var(--muted-foreground))]">
                      {channel.statusDetail}
                    </p>
                  ) : null}

                  <div className="flex items-center justify-between gap-2 pt-0.5">
                    <span className="text-[11px] text-[var(--maho-space-muted-foreground,var(--muted-foreground))]">
                      Route browser tasks
                    </span>
                    <button
                      type="button"
                      role="switch"
                      aria-checked={channel.browserRoutingEnabled}
                      aria-label={`Route browser tasks via ${channel.name}`}
                      data-testid={`maho-channel-route-${channel.provider}`}
                      disabled={isBusy}
                      onClick={() => void handleToggleRouting(channel)}
                      className={`inline-flex h-5 w-9 shrink-0 items-center rounded-full border border-border/70 p-0.5 transition-colors disabled:opacity-40 ${
                        channel.browserRoutingEnabled ? "justify-end bg-primary" : "justify-start bg-muted"
                      }`}
                    >
                      <span className="block size-3.5 rounded-full bg-background shadow-sm" aria-hidden="true" />
                    </button>
                  </div>
                </li>
              );
            })}
          </ul>
        )}
      </div>

      <footer className="border-t border-border/50 pt-2">
        <button
          type="button"
          onClick={handleOpenSettings}
          className="flex w-full items-center justify-center gap-1.5 rounded-md border border-border/60 bg-[var(--maho-space-surface-hover,var(--card))] px-2 py-1.5 text-[11px] font-medium transition-colors hover:opacity-90"
        >
          <Settings className="size-3" aria-hidden="true" />
          <span>Manage Hub channels in Settings</span>
        </button>
      </footer>
    </section>
  );
}
