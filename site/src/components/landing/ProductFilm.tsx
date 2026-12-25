import { useEffect, useRef, useState } from "react";
import { PlaybackButton } from "@/components/landing/PlaybackButton";
import type { LandingLocale } from "@/lib/locale";

/** The HyperFrames product film (site/film), looping. The web copy has no sound. */
export function ProductFilm({ basePath, locale }: { readonly basePath: string; readonly locale: LandingLocale }) {
  const video = useRef<HTMLVideoElement>(null);
  const pausedByVisitor = useRef(false);
  const [playing, setPlaying] = useState(false);

  // Autoplay is started here rather than by attribute so a reduced-motion visitor gets the
  // poster and a play button instead of a moving hero.
  useEffect(() => {
    const element = video.current;
    if (!element || window.matchMedia("(prefers-reduced-motion: reduce)").matches) return;
    const observer = new IntersectionObserver(([entry]) => {
      if (!entry!.isIntersecting) element.pause();
      else if (!pausedByVisitor.current) element.play().catch(() => setPlaying(false));
    }, { threshold: 0.2 });
    observer.observe(element);
    return () => observer.disconnect();
  }, []);

  const togglePlay = () => {
    const element = video.current!;
    pausedByVisitor.current = !element.paused;
    if (element.paused) void element.play();
    else element.pause();
  };

  return (
    <div className="band-ink relative overflow-hidden rounded-xl bg-page shadow-window sm:rounded-[20px]">
      <video
        ref={video}
        muted
        loop
        playsInline
        preload="metadata"
        width={1920}
        height={1080}
        poster={`${basePath}media/ferryx-demo-poster.webp`}
        aria-label={locale.film.label}
        className="block aspect-video h-auto w-full"
        onPlay={() => setPlaying(true)}
        onPause={() => setPlaying(false)}
      >
        <source src={`${basePath}media/ferryx-demo.mp4`} type="video/mp4" />
      </video>
      <div className="flex items-center justify-end gap-2 p-2 sm:absolute sm:bottom-3 sm:right-3 sm:p-0">
        <PlaybackButton playing={playing} labels={locale.film} onToggle={togglePlay} />
      </div>
    </div>
  );
}
