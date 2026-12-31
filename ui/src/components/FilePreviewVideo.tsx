import { Camera, Check, Gauge, Repeat } from "lucide-react";
import { useCallback, useEffect, useRef, useState } from "react";
import type { KeyboardEvent as ReactKeyboardEvent } from "react";

import { toast } from "./ui/sonner";
import { cn } from "../lib/cn";
import { copyPreviewImageToClipboard, formatPreviewBytes, rasterizeElementToPngBase64 } from "../lib/filePreviewExtras";
import type { FilePreviewFailure, FilePreviewVideoProps } from "../lib/filePreviewTypes";
import { toastError } from "../lib/toastError";
import { tr } from "../mail/app/i18n/language";

const MEDIA_ERR_ABORTED = 1;
const MEDIA_ERR_NETWORK = 2;
const MEDIA_ERR_DECODE = 3;
const MEDIA_ERR_SRC_NOT_SUPPORTED = 4;

const PLAYBACK_RATES = [0.5, 0.75, 1, 1.25, 1.5, 2] as const;

/** Pause, detach the capability URL and reset the engine. Safe on a detached element. */
function releaseMedia(media: HTMLVideoElement | null) {
  if (!media) return;
  media.pause();
  media.removeAttribute("src");
  media.load();
}

function unsupportedFormatFailure(displayName: string, message: string): FilePreviewFailure {
  return {
    reason: "UnsupportedFormat",
    message,
    details: { reason: "UnsupportedFormat", displayName },
  };
}

/**
 * Maps a `MediaError` onto the frozen failure contract.
 *
 * Returns `null` for events the modal must not see: teardown aborts and error
 * events that carry no `MediaError` at all. Shared by the audio renderer.
 */
export function mediaFailure(displayName: string, error: MediaError | null): FilePreviewFailure | null {
  if (!error) return null;
  switch (error.code) {
    case MEDIA_ERR_ABORTED:
      return null;
    case MEDIA_ERR_NETWORK:
      return {
        reason: null,
        message: tr(
          `Playback of ${displayName} stopped because the preview stream could not be read.`,
          `미리보기를 읽을 수 없어 ${displayName} 재생이 중단되었습니다.`,
        ),
        details: null,
      };
    case MEDIA_ERR_DECODE:
    case MEDIA_ERR_SRC_NOT_SUPPORTED:
      return unsupportedFormatFailure(
        displayName,
        tr(
          `${displayName} cannot be played here: this container or codec is not supported by the preview.`,
          `이 미리보기에서 지원하지 않는 형식이라 ${displayName} 파일을 재생할 수 없습니다.`,
        ),
      );
    default:
      return {
        reason: null,
        message: tr(`Playback of ${displayName} failed.`, `${displayName} 재생에 실패했습니다.`),
        details: null,
      };
  }
}

export function formatMediaDuration(seconds: number): string {
  if (!Number.isFinite(seconds) || seconds < 0) return "";
  const total = Math.floor(seconds);
  const hrs = Math.floor(total / 3600);
  const mins = Math.floor((total % 3600) / 60);
  const secs = total % 60;
  const pad = (n: number) => String(n).padStart(2, "0");
  return hrs > 0 ? `${hrs}:${pad(mins)}:${pad(secs)}` : `${mins}:${pad(secs)}`;
}

export type ExtendedFilePreviewVideoProps = FilePreviewVideoProps & {
  /** Suppress the standalone title/Reload/Open-externally row when hosted inside FilePreviewPane. */
  readonly hideHeader?: boolean;
  /** Auto-pauses playback when the hosting tab or pane becomes hidden. */
  readonly visible?: boolean;
};

export function FilePreviewVideo({
  payload,
  generation,
  onReload,
  onExternalOpen,
  onFailure,
  hideHeader = false,
  visible = true,
}: ExtendedFilePreviewVideoProps) {
  const { displayName, mediaUrl, mediaType, byteLength, handle } = payload;
  const instanceKey = `${generation}:${handle}`;
  const videoRef = useRef<HTMLVideoElement | null>(null);
  const activeKeyRef = useRef(instanceKey);
  const onFailureRef = useRef(onFailure);
  const [playbackRate, setPlaybackRate] = useState<number>(1);
  const [loopEnabled, setLoopEnabled] = useState(false);
  const [buffering, setBuffering] = useState(false);
  const [dimensions, setDimensions] = useState<{ w: number; h: number } | null>(null);
  const [duration, setDuration] = useState<number | null>(null);
  const [copiedFrame, setCopiedFrame] = useState(false);
  const copyTimerRef = useRef<ReturnType<typeof setTimeout> | null>(null);

  useEffect(() => {
    onFailureRef.current = onFailure;
  });

  useEffect(
    () => () => {
      if (copyTimerRef.current) clearTimeout(copyTimerRef.current);
    },
    [],
  );

  useEffect(() => {
    activeKeyRef.current = instanceKey;
    setBuffering(false);
    setDimensions(null);
    setDuration(null);
    setCopiedFrame(false);
    const media = videoRef.current;
    return () => releaseMedia(media);
  }, [instanceKey]);

  // Pause hidden video tabs so audio does not continue unexpectedly in the background.
  useEffect(() => {
    if (!visible && videoRef.current && !videoRef.current.paused) {
      videoRef.current.pause();
    }
  }, [visible]);

  useEffect(() => {
    if (videoRef.current) {
      videoRef.current.playbackRate = playbackRate;
    }
  }, [playbackRate, instanceKey]);

  useEffect(() => {
    if (mediaUrl) return;
    const missing = unsupportedFormatFailure(
      displayName,
      tr(`${displayName} has no playable media stream.`, `${displayName} 파일에 재생할 수 있는 미디어가 없습니다.`),
    );
    onFailureRef.current(missing);
  }, [instanceKey, mediaUrl, displayName]);

  const handleError = useCallback(
    (event: React.SyntheticEvent<HTMLVideoElement>) => {
      if (activeKeyRef.current !== instanceKey) return;
      setBuffering(false);
      const next = mediaFailure(displayName, event.currentTarget.error);
      if (!next) return;
      onFailure(next);
    },
    [displayName, instanceKey, onFailure],
  );

  const cycleRate = useCallback((delta: 1 | -1 = 1) => {
    setPlaybackRate((current) => {
      const idx = PLAYBACK_RATES.indexOf(current as (typeof PLAYBACK_RATES)[number]);
      const base = idx >= 0 ? idx : 2;
      const next = Math.max(0, Math.min(PLAYBACK_RATES.length - 1, base + delta));
      return PLAYBACK_RATES[delta === 1 && idx === PLAYBACK_RATES.length - 1 ? 0 : next]!;
    });
  }, []);

  const handleCopyFrame = useCallback(async () => {
    const video = videoRef.current;
    if (!video || !video.videoWidth || !video.videoHeight) return;
    try {
      const pngBase64 = rasterizeElementToPngBase64(video);
      if (!pngBase64) {
        toast.error(tr("Could not capture current video frame.", "현재 동영상 프레임을 캡처하지 못했습니다."));
        return;
      }
      const ok = await copyPreviewImageToClipboard({ pngBase64 });
      if (!ok) {
        toast.error(tr("Could not copy frame to clipboard.", "프레임을 클립보드에 복사하지 못했습니다."));
        return;
      }
      setCopiedFrame(true);
      if (copyTimerRef.current) clearTimeout(copyTimerRef.current);
      copyTimerRef.current = setTimeout(() => setCopiedFrame(false), 1500);
    } catch (error) {
      toastError(error, tr("Could not copy frame to clipboard.", "프레임을 클립보드에 복사하지 못했습니다."));
    }
  }, []);

  const handleKeyDown = useCallback(
    (event: ReactKeyboardEvent<HTMLDivElement>) => {
      const video = videoRef.current;
      if (!video || event.metaKey || event.ctrlKey || event.altKey) return;
      if (event.target instanceof HTMLButtonElement) return;
      const key = event.key;
      if (key === " " || key.toLowerCase() === "k") {
        event.preventDefault();
        if (video.paused) void video.play?.().catch(() => {});
        else video.pause();
      } else if (key === "ArrowLeft") {
        event.preventDefault();
        video.currentTime = Math.max(0, video.currentTime - 5);
      } else if (key === "ArrowRight") {
        event.preventDefault();
        const max = Number.isFinite(video.duration) ? video.duration : video.currentTime + 5;
        video.currentTime = Math.min(max, video.currentTime + 5);
      } else if (key.toLowerCase() === "j") {
        event.preventDefault();
        video.currentTime = Math.max(0, video.currentTime - 10);
      } else if (key.toLowerCase() === "l") {
        event.preventDefault();
        const max = Number.isFinite(video.duration) ? video.duration : video.currentTime + 10;
        video.currentTime = Math.min(max, video.currentTime + 10);
      } else if (key.toLowerCase() === "m") {
        event.preventDefault();
        video.muted = !video.muted;
      } else if (key.toLowerCase() === "f") {
        event.preventDefault();
        if (document.fullscreenElement) {
          void document.exitFullscreen?.().catch(() => {});
        } else {
          void video.requestFullscreen?.().catch(() => {});
        }
      } else if (key === "[") {
        event.preventDefault();
        setPlaybackRate((cur) => {
          const idx = PLAYBACK_RATES.indexOf(cur as (typeof PLAYBACK_RATES)[number]);
          return PLAYBACK_RATES[Math.max(0, (idx >= 0 ? idx : 2) - 1)]!;
        });
      } else if (key === "]") {
        event.preventDefault();
        setPlaybackRate((cur) => {
          const idx = PLAYBACK_RATES.indexOf(cur as (typeof PLAYBACK_RATES)[number]);
          return PLAYBACK_RATES[Math.min(PLAYBACK_RATES.length - 1, (idx >= 0 ? idx : 2) + 1)]!;
        });
      }
    },
    [],
  );

  return (
    <div
      data-testid="file-preview-video"
      data-generation={generation}
      tabIndex={0}
      onKeyDown={handleKeyDown}
      className="flex h-full min-h-0 flex-1 flex-col bg-background outline-none"
    >
      {!hideHeader ? (
        <div className="flex shrink-0 items-start justify-between gap-3 px-3 pt-2 pb-1">
          <div className="min-w-0">
            <p className="truncate text-xs font-medium text-foreground" title={displayName}>
              {displayName}
            </p>
            <p className="text-[11px] text-muted-foreground">
              {mediaType ?? "unknown type"} · {formatPreviewBytes(byteLength)}
            </p>
          </div>
          <div className="flex shrink-0 items-center gap-2">
            <button
              type="button"
              onClick={onReload}
              data-testid="file-preview-video-reload"
              className="rounded-md border border-border px-2 py-1 text-xs font-medium hover:bg-accent/50"
            >
              Reload
            </button>
            <button
              type="button"
              onClick={onExternalOpen}
              data-testid="file-preview-video-external"
              className="rounded-md border border-border px-2 py-1 text-xs font-medium hover:bg-accent/50"
            >
              Open externally
            </button>
          </div>
        </div>
      ) : null}

      <div className="relative flex min-h-0 flex-1 items-center justify-center bg-black">
        {mediaUrl ? (
          <video
            key={instanceKey}
            ref={videoRef}
            data-testid="file-preview-video-element"
            className="h-full max-h-full w-full object-contain"
            src={mediaUrl}
            crossOrigin="anonymous"
            controls
            loop={loopEnabled || undefined}
            preload="metadata"
            playsInline
            aria-label={`Video preview of ${displayName}`}
            onLoadedMetadata={(event) => {
              const v = event.currentTarget;
              v.playbackRate = playbackRate;
              if (v.videoWidth > 0 && v.videoHeight > 0) {
                setDimensions({ w: v.videoWidth, h: v.videoHeight });
              }
              if (Number.isFinite(v.duration) && v.duration > 0) {
                setDuration(v.duration);
              }
            }}
            onWaiting={() => setBuffering(true)}
            onCanPlay={() => setBuffering(false)}
            onPlaying={() => setBuffering(false)}
            onError={handleError}
          />
        ) : null}
        {buffering ? (
          <div
            role="status"
            data-testid="file-preview-video-buffering"
            className="pointer-events-none absolute right-3 top-3 rounded-md bg-black/75 px-2.5 py-1 text-[11px] font-medium text-white"
          >
            Buffering…
          </div>
        ) : null}
      </div>

      <div className="flex h-9 shrink-0 items-center gap-2 border-t border-border bg-card px-2.5 text-[11px] text-muted-foreground">
        <span className="truncate font-mono">
          {mediaType ?? "video"} · {formatPreviewBytes(byteLength)}
          {dimensions ? ` · ${dimensions.w}×${dimensions.h}` : ""}
          {duration !== null ? ` · ${formatMediaDuration(duration)}` : ""}
        </span>
        <span className="flex-1" />
        <button
          type="button"
          data-testid="file-preview-video-speed"
          title="Cycle playback speed ([ / ])"
          onClick={() => cycleRate(1)}
          className="inline-flex h-6 items-center gap-1 rounded-md px-1.5 font-mono text-[11px] text-muted-foreground hover:bg-accent hover:text-foreground"
        >
          <Gauge className="size-3" aria-hidden />
          {playbackRate}x
        </button>
        <button
          type="button"
          data-testid="file-preview-video-loop"
          aria-pressed={loopEnabled}
          title="Toggle loop"
          onClick={() => setLoopEnabled((v) => !v)}
          className={cn(
            "inline-flex h-6 items-center gap-1 rounded-md px-1.5 text-[11px] hover:bg-accent hover:text-foreground",
            loopEnabled ? "bg-accent text-foreground" : "text-muted-foreground",
          )}
        >
          <Repeat className="size-3" aria-hidden />
          Loop
        </button>
        <button
          type="button"
          data-testid="file-preview-video-snapshot"
          disabled={!dimensions}
          title="Copy current frame as PNG"
          onClick={() => void handleCopyFrame()}
          className="inline-flex h-6 items-center gap-1 rounded-md px-1.5 text-[11px] text-muted-foreground hover:bg-accent hover:text-foreground disabled:opacity-40"
        >
          {copiedFrame ? <Check className="size-3 text-status-success" aria-hidden /> : <Camera className="size-3" aria-hidden />}
          {copiedFrame ? "Copied" : "Frame"}
        </button>
      </div>
    </div>
  );
}
