import { Pause, Play } from "lucide-react";

/** Pauses or plays something that moves by itself. Keep it outside any aria-hidden scene. */
export function PlaybackButton({ playing, labels, onToggle }: { readonly playing: boolean; readonly labels: { readonly pause: string; readonly play: string }; readonly onToggle: () => void }) {
  return (
    <button type="button" onClick={onToggle} aria-label={playing ? labels.pause : labels.play} className="inline-flex h-11 w-11 items-center justify-center rounded-full bg-page/90 text-ink transition-colors hover:bg-surface focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-bay-focus">
      {playing ? <Pause aria-hidden="true" className="h-4 w-4" /> : <Play aria-hidden="true" className="h-4 w-4" />}
    </button>
  );
}
