import { Gauge, Music, Repeat } from "lucide-react";
import { useCallback, useEffect, useRef, useState } from "react";
import type { KeyboardEvent as ReactKeyboardEvent } from "react";

import { cn } from "../lib/cn";
import { formatPreviewBytes } from "../lib/filePreviewExtras";
import type { FilePreviewAudioProps } from "../lib/filePreviewTypes";
import { tr } from "../mail/app/i18n/language";
import { formatMediaDuration, mediaFailure } from "./FilePreviewVideo";

const PLAYBACK_RATES = [0.5, 0.75, 1, 1.25, 1.5, 2] as const;

export type ExtendedFilePreviewAudioProps = FilePreviewAudioProps & {
  /** Auto-pauses playback when the hosting tab or pane becomes hidden. */
  readonly visible?: boolean;
};

export function FilePreviewAudio({
  payload,
  generation,
  onFailure,
  visible = true,
}: ExtendedFilePreviewAudioProps) {
  const audioRef = useRef<HTMLAudioElement>(null);
  const url = payload.mediaUrl;
  const instanceKey = `${generation}:${url ?? ""}`;
  const activeKeyRef = useRef(instanceKey);
  const [playbackRate, setPlaybackRate] = useState<number>(1);
  const [loopEnabled, setLoopEnabled] = useState(false);
  const [duration, setDuration] = useState<number | null>(null);

  useEffect(() => {
    activeKeyRef.current = instanceKey;
    setDuration(null);
    const audio = audioRef.current;
    return () => {
      if (!audio) return;
      audio.pause();
      audio.removeAttribute("src");
      audio.load();
    };
  }, [instanceKey]);

  useEffect(() => {
    if (!visible && audioRef.current && !audioRef.current.paused) {
      audioRef.current.pause();
    }
  }, [visible]);

  useEffect(() => {
    if (audioRef.current) {
      audioRef.current.playbackRate = playbackRate;
    }
  }, [playbackRate, instanceKey]);

  const cycleRate = useCallback(() => {
    setPlaybackRate((current) => {
      const idx = PLAYBACK_RATES.indexOf(current as (typeof PLAYBACK_RATES)[number]);
      return PLAYBACK_RATES[((idx >= 0 ? idx : 2) + 1) % PLAYBACK_RATES.length]!;
    });
  }, []);

  const handleKeyDown = useCallback((event: ReactKeyboardEvent<HTMLDivElement>) => {
    const audio = audioRef.current;
    if (!audio || event.metaKey || event.ctrlKey || event.altKey) return;
    if (event.target instanceof HTMLButtonElement) return;
    if (event.key === " ") {
      event.preventDefault();
      if (audio.paused) void audio.play?.().catch(() => {});
      else audio.pause();
    } else if (event.key === "ArrowLeft") {
      event.preventDefault();
      audio.currentTime = Math.max(0, audio.currentTime - 5);
    } else if (event.key === "ArrowRight") {
      event.preventDefault();
      const max = Number.isFinite(audio.duration) ? audio.duration : audio.currentTime + 5;
      audio.currentTime = Math.min(max, audio.currentTime + 5);
    } else if (event.key.toLowerCase() === "m") {
      event.preventDefault();
      audio.muted = !audio.muted;
    }
  }, []);

  if (!url) {
    return (
      <p data-testid="file-preview-audio-missing" className="px-4 py-6 text-sm text-muted-foreground">
        {tr("This audio file has no preview stream.", "이 오디오 파일의 미리 보기 스트림이 없습니다.")}
      </p>
    );
  }

  return (
    <div
      tabIndex={0}
      onKeyDown={handleKeyDown}
      className="flex h-full min-h-0 items-center justify-center bg-background p-6 outline-none"
      data-testid="file-preview-audio"
    >
      <div className="flex w-full max-w-xl flex-col gap-4 rounded-xl border border-border bg-card p-5 shadow-sm">
        <div className="flex items-center gap-3">
          <div className="flex size-10 shrink-0 items-center justify-center rounded-lg bg-accent text-foreground">
            <Music className="size-5" aria-hidden />
          </div>
          <div className="min-w-0 flex-1">
            <p className="truncate text-sm font-medium text-foreground" title={payload.displayName}>
              {payload.displayName}
            </p>
            <p className="font-mono text-[11px] text-muted-foreground">
              {payload.mediaType ?? tr("audio", "오디오")}
              {payload.byteLength > 0 ? ` · ${formatPreviewBytes(payload.byteLength)}` : ""}
              {duration !== null ? ` · ${formatMediaDuration(duration)}` : ""}
            </p>
          </div>
        </div>

        <audio
          key={instanceKey}
          ref={audioRef}
          data-testid="file-preview-audio-element"
          src={url}
          controls
          loop={loopEnabled || undefined}
          preload="metadata"
          className="w-full"
          onLoadedMetadata={(event) => {
            const a = event.currentTarget;
            a.playbackRate = playbackRate;
            if (Number.isFinite(a.duration) && a.duration > 0) {
              setDuration(a.duration);
            }
          }}
          onError={(event) => {
            if (activeKeyRef.current !== instanceKey) return;
            const failure = mediaFailure(payload.displayName, event.currentTarget.error);
            if (failure) onFailure(failure);
          }}
        />

        <div className="flex items-center justify-end gap-2">
          <button
            type="button"
            data-testid="file-preview-audio-speed"
            title={tr("Cycle playback speed", "재생 속도 변경")}
            onClick={cycleRate}
            className="inline-flex h-7 items-center gap-1 rounded-md border border-border px-2 font-mono text-[11px] text-muted-foreground hover:bg-accent hover:text-foreground"
          >
            <Gauge className="size-3" aria-hidden />
            {playbackRate}x
          </button>
          <button
            type="button"
            data-testid="file-preview-audio-loop"
            aria-pressed={loopEnabled}
            title={tr("Toggle loop", "반복 재생 전환")}
            onClick={() => setLoopEnabled((v) => !v)}
            className={cn(
              "inline-flex h-7 items-center gap-1 rounded-md border border-border px-2 text-[11px] hover:bg-accent hover:text-foreground",
              loopEnabled ? "bg-accent text-foreground" : "text-muted-foreground",
            )}
          >
            <Repeat className="size-3" aria-hidden />
            {tr("Loop", "반복")}
          </button>
        </div>
      </div>
    </div>
  );
}
