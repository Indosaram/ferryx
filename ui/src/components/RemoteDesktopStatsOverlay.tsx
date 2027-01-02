import { useEffect, useState, type ReactNode } from "react";

import { cn } from "../lib/cn";
import { rdStats, useRdMicState, type RdLatencyStats, type RdMicState, type RdSessionStats } from "../lib/remoteDesktop";
import type { StreamState } from "../state/useStreamState";

/**
 * Delay between one settled `cmd_rd_stats` and the next ask. Deliberately a chained timeout and
 * never an interval: a slow backend must not be able to stack overlapping requests.
 */
const POLL_INTERVAL_MS = 500;
/** Structured code the backend returns once a viewer session no longer exists. */
const SESSION_GONE_CODE = "RD_NOT_FOUND";

const TRANSPORT_LABELS: Record<string, string> = {
  quic_datagram: "QUIC datagram",
  ws_direct: "Direct WS",
  ws_relay: "Relay WS",
  directUdp: "Direct UDP",
};

function formatTransportMode(mode: string): string {
  return TRANSPORT_LABELS[mode] ?? "Network";
}

/** A reading only counts while it belongs to the session currently on screen. */
type OverlayReading =
  | { phase: "live"; rdSessionId: string; stats: RdSessionStats }
  | { phase: "ended"; rdSessionId: string };

function ipcErrorCode(error: unknown): string | null {
  if (error && typeof error === "object" && "code" in error) {
    const code = (error as { code?: unknown }).code;
    if (typeof code === "string") return code;
  }
  return null;
}

/** Microseconds as a one-decimal millisecond figure (`13333` -> `13.3`). */
function formatMillis(micros: number): string {
  return (micros / 1000).toFixed(1);
}

function LatencyValue({ latency }: { latency: RdLatencyStats | null }) {
  if (latency === null) return <span className="text-foreground/75">—</span>;
  return (
    <span className="inline-flex items-baseline justify-end whitespace-nowrap tabular-nums">
      <span className="inline-block min-w-[4ch] text-right">{formatMillis(latency.p50Us)}</span>
      <span className="whitespace-pre text-foreground/75">{" / "}</span>
      <span className="inline-block min-w-[4ch] text-right">{formatMillis(latency.p95Us)}</span>
      <span className="whitespace-pre text-foreground/75">{" / "}</span>
      <span className="inline-block min-w-[4ch] text-right">{formatMillis(latency.p99Us)}</span>
      <span className="whitespace-pre text-foreground/75">{" ms"}</span>
    </span>
  );
}

function formatBitrate(stats: RdSessionStats): string {
  // Both sides are already bits/s: the ABR target is negotiated bits/s and the receiver reports
  // `udp_receive_bps` as interval bytes * 8 / elapsed seconds. Prefer the negotiated target.
  const bitsPerSecond = stats.abrTargetBitrate ?? stats.udpReceiveBps;
  return bitsPerSecond === null ? "—" : `${(bitsPerSecond / 1_000_000).toFixed(1)} Mbps`;
}

function formatLoss(ratio: number | null): string {
  return ratio === null ? "—" : `${(ratio * 100).toFixed(1)}% loss`;
}

function formatScale(permille: number): string {
  const percent = permille / 10;
  return `${Number.isInteger(percent) ? percent.toFixed(0) : percent.toFixed(1)}%`;
}

const DEGRADED_VALUE_CLASS = "rounded bg-status-warning-container px-1 font-semibold text-status-warning-on";

/** Opaque semantic status pill so FPS ink clears WCAG AA over live video in light and dark. */
function fpsBadgeTone(stats: RdSessionStats): string {
  if (stats.targetFps <= 0) {
    return "border-border/70 bg-panel/80 text-foreground";
  }
  return stats.presentFps >= stats.targetFps * 0.9
    ? "border-status-success-border/35 bg-status-success-container text-status-success-on"
    : "border-status-warning-border/35 bg-status-warning-container text-status-warning-on";
}

function fpsDotTone(stats: RdSessionStats): string {
  if (stats.targetFps <= 0) return "bg-status-idle";
  return stats.presentFps >= stats.targetFps * 0.9 ? "bg-status-success" : "bg-status-warning";
}

function Metric({
  label,
  valueClassName,
  children,
}: {
  label: string;
  valueClassName?: string;
  children: ReactNode;
}) {
  return (
    <div className="flex items-baseline justify-between gap-3">
      <span className="shrink-0 text-foreground/75">{label}</span>
      <span className={cn("whitespace-nowrap text-right tabular-nums", valueClassName ?? "text-foreground")}>
        {children}
      </span>
    </div>
  );
}

/** The transport path and why it is in use; dimmed to the last known one while reconnecting. */
function StreamPathBadge({ state }: { state: StreamState }) {
  const path = state.path === "direct" ? "Direct" : "Relay";
  return (
    <div className="mb-2 flex max-w-[300px] items-start justify-between gap-3">
      <span
        data-testid="remote-desktop-stream-path"
        className={cn(
          "min-w-0 rounded-md border px-1.5 py-0.5 font-medium [overflow-wrap:anywhere]",
          !state.connected
            ? "border-border/70 bg-panel/80 text-foreground/75"
            : state.path === "direct"
              ? "border-status-success-border/35 bg-status-success-container text-status-success-on"
              : "border-status-warning-border/35 bg-status-warning-container text-status-warning-on",
        )}
      >
        {state.reason ? `${path} (${state.reason})` : path}
      </span>
      {state.connected ? null : (
        <span
          data-testid="remote-desktop-stream-reconnecting"
          className="inline-flex shrink-0 items-center gap-1.5 py-0.5 text-foreground/85"
        >
          <span
            aria-hidden="true"
            className="size-1.5 rounded-full bg-status-warning animate-pulse motion-reduce:animate-none"
          />
          Reconnecting…
        </span>
      )}
    </div>
  );
}

/** The uplink's own readings, shown only while the viewer's microphone is on. */
function MicSection({ mic }: { mic: RdMicState }) {
  const { latencyMs, stats } = mic;
  return (
    <div data-testid="remote-desktop-stats-mic" className="mt-2 flex flex-col gap-0.5 border-t border-border/60 pt-2">
      {/* Capture to the host's microphone buffer: the wait in the host's audio graph is not in it. */}
      <Metric label="Mic latency to host buffer">{latencyMs === null ? "—" : `${latencyMs.toFixed(1)} ms`}</Metric>
      <Metric label="Mic loss">{stats ? `${(stats.lossPermille / 10).toFixed(1)}%` : "—"}</Metric>
      <Metric label="Mic FEC / PLC">{stats ? `${stats.fecFrames} / ${stats.plcFrames}` : "—"}</Metric>
      <Metric label="Mic buffered">{stats ? `${stats.bufferedMs} ms` : "—"}</Metric>
    </div>
  );
}

export type RemoteDesktopStatsOverlayProps = {
  rdSessionId: string | null;
  /** Toggled by the viewer toolbar or its stats keyboard shortcut. */
  open: boolean;
  /** False while the owning tab is hidden. */
  visible: boolean;
  /** Transport path of the session; `null` until the backend reports one. */
  streamState?: StreamState | null;
  className?: string;
};

/**
 * Compact telemetry HUD for one viewer session. It renders bottom-right inside a `relative` pane and
 * never takes pointer input, so it cannot steal a click or a wheel tick from the streamed desktop.
 * `cmd_rd_stats` is re-read on a chained 500 ms timer that only exists while
 * `open && visible && rdSessionId` hold: hiding the tab, closing the HUD, switching sessions, or
 * unmounting all stop the chain, and `RD_NOT_FOUND` ends it for good.
 */
export function RemoteDesktopStatsOverlay({
  rdSessionId,
  open,
  visible,
  streamState = null,
  className,
}: RemoteDesktopStatsOverlayProps) {
  const [reading, setReading] = useState<OverlayReading | null>(null);
  const active = open && visible && Boolean(rdSessionId);
  const mic = useRdMicState(active ? rdSessionId : null);

  useEffect(() => {
    if (!open || !visible || !rdSessionId) return;
    const sessionId = rdSessionId;
    let cancelled = false;
    let timer: number | undefined;

    const poll = async () => {
      if (cancelled) return;
      try {
        const next = await rdStats(sessionId);
        if (cancelled) return;
        setReading({ phase: "live", rdSessionId: sessionId, stats: next });
      } catch (error) {
        if (cancelled) return;
        if (ipcErrorCode(error) === SESSION_GONE_CODE) {
          // The session ended underneath the HUD: stop asking instead of polling a dead id.
          cancelled = true;
          setReading({ phase: "ended", rdSessionId: sessionId });
          return;
        }
        // A transient failure keeps the last reading on screen and retries on the next tick.
      }
      timer = window.setTimeout(() => {
        void poll();
      }, POLL_INTERVAL_MS);
    };

    void poll();

    return () => {
      cancelled = true;
      if (timer !== undefined) window.clearTimeout(timer);
    };
  }, [open, visible, rdSessionId]);

  if (!active) return null;

  const current = reading && reading.rdSessionId === rdSessionId ? reading : null;
  const stats = current && current.phase === "live" ? current.stats : null;
  const ended = current?.phase === "ended";
  const lossDegraded = stats !== null && stats.packetLossRatio !== null && stats.packetLossRatio > 0.01;

  return (
    <div
      data-testid="remote-desktop-stats-overlay"
      data-native-terminal-yield="off"
      className={cn(
        "pointer-events-none absolute bottom-3 right-3 z-20 min-w-[244px] select-none rounded-lg border border-border bg-background/85 px-3 py-2.5 font-mono text-[12px] leading-snug text-foreground shadow-elevation-3 backdrop-blur-md md:text-[10px]",
        className,
      )}
    >
      {streamState && !ended ? <StreamPathBadge state={streamState} /> : null}
      {stats ? (
        <>
          <div className="flex items-center justify-between gap-3">
            <div className={cn("inline-flex items-center gap-1.5 rounded-md border px-1.5 py-0.5", fpsBadgeTone(stats))}>
              <span
                aria-hidden="true"
                className={cn("size-1.5 shrink-0 rounded-full", fpsDotTone(stats))}
              />
              <span className="text-[12px] font-semibold leading-none tracking-tight tabular-nums">
                {`${stats.presentFps.toFixed(1)} / ${stats.targetFps} Hz`}
              </span>
            </div>
            <span className="shrink-0 rounded border border-border/70 bg-panel/80 px-1.5 py-0.5 text-[12px] font-medium leading-none text-foreground/85 md:text-[10px]">
              {formatTransportMode(stats.transportMode)}
            </span>
          </div>
          <div className="mt-1 text-[12px] text-foreground/75 md:text-[10px]">
            {`${stats.presentBackend} · ${stats.hwAccel} · ${stats.codec}`}
          </div>

          <div className="mt-2 flex flex-col gap-1 border-t border-border/70 pt-2">
            <Metric label="Resolution">
              {`${stats.frameWidth}×${stats.frameHeight} (${formatScale(stats.scalePermille)})`}
            </Metric>
            <Metric label="Bitrate">
              <span>{formatBitrate(stats)}</span>
              <span className="text-foreground/75">{" · "}</span>
              <span className={lossDegraded ? DEGRADED_VALUE_CLASS : undefined}>
                {formatLoss(stats.packetLossRatio)}
              </span>
            </Metric>
          </div>

          <div className="mt-2 border-t border-border/70 pt-2">
            <div className="mb-1 flex items-baseline justify-between gap-3 text-[12px] font-medium text-foreground/75 md:text-[10px]">
              <span className="text-[12px] uppercase tracking-wider md:text-[9.5px]">Latency</span>
              <span className="inline-flex items-baseline justify-end whitespace-nowrap tabular-nums">
                <span className="inline-block min-w-[4ch] text-right">p50</span>
                <span className="whitespace-pre text-foreground/75">{" / "}</span>
                <span className="inline-block min-w-[4ch] text-right">p95</span>
                <span className="whitespace-pre text-foreground/75">{" / "}</span>
                <span className="inline-block min-w-[4ch] text-right">p99</span>
                <span className="whitespace-pre">{" ms"}</span>
              </span>
            </div>
            <div className="flex flex-col gap-0.5">
              <Metric label="Decode">
                <LatencyValue latency={stats.decodeUs} />
              </Metric>
              <Metric label="Present">
                <LatencyValue latency={stats.presentUs} />
              </Metric>
              <Metric label="Network">
                <LatencyValue latency={stats.networkUs} />
              </Metric>
              <Metric label="Capture→Present">
                <LatencyValue latency={stats.captureToPresentUs} />
              </Metric>
            </div>
          </div>

          <div className="mt-2 flex flex-col gap-1 border-t border-border/70 pt-2">
            <Metric
              label="Dropped frames"
              valueClassName={stats.droppedFrames > 0 ? DEGRADED_VALUE_CLASS : undefined}
            >
              {stats.droppedFrames}
            </Metric>
            <Metric label="Audio">
              <span className={stats.audioActive ? undefined : "text-foreground/75"}>
                {stats.audioActive ? "On" : "Off"}
              </span>
              <span className="text-foreground/75">{" · "}</span>
              <span className={stats.audioUnderruns > 0 ? DEGRADED_VALUE_CLASS : undefined}>
                {`${stats.audioUnderruns} underruns`}
              </span>
              <span className="text-foreground/75">{" · "}</span>
              <span className={stats.audioDrops > 0 ? DEGRADED_VALUE_CLASS : undefined}>
                {`${stats.audioDrops} drops`}
              </span>
            </Metric>
          </div>

          {mic?.enabled ? <MicSection mic={mic} /> : null}
        </>
      ) : (
        <div className="flex items-center gap-2 py-0.5">
          <span
            aria-hidden="true"
            className={cn(
              "size-1.5 shrink-0 rounded-full",
              ended ? "bg-status-idle" : "animate-pulse bg-status-working motion-reduce:animate-none",
            )}
          />
          <span className="font-medium text-foreground/85">
            {ended ? "Session ended" : "Waiting for telemetry…"}
          </span>
        </div>
      )}
    </div>
  );
}
