// Procedural SVG state avatar for supervisors (`blocked | working | thinking | done | idle`).
// Shares one module-level `requestAnimationFrame` clock across all mounted instances, parks
// offscreen instances via `IntersectionObserver`, and halts immediately when `prefers-reduced-motion`
// is active or `<html data-page-hidden>` / `document.hidden` is set.
import { useEffect, useRef, useState } from "react";

import { cn } from "../../lib/cn";
import { PAGE_HIDDEN_ATTRIBUTE } from "../../lib/pageVisibility";
import { useSupervisorMood, type SupervisorMood } from "../../lib/supervisorMoodStore";

type FrameSubscriber = (nowMs: number) => void;

const clockSubscribers = new Set<FrameSubscriber>();
let clockRafId: number | null = null;
let visibilityBound = false;

function isReducedMotion(): boolean {
  return (
    typeof window !== "undefined" &&
    typeof window.matchMedia === "function" &&
    window.matchMedia("(prefers-reduced-motion: reduce)").matches
  );
}

function isPageHidden(): boolean {
  if (typeof document === "undefined") return false;
  return (
    document.hidden ||
    document.documentElement.hasAttribute(PAGE_HIDDEN_ATTRIBUTE)
  );
}

function stopClock(): void {
  if (clockRafId !== null && typeof cancelAnimationFrame === "function") {
    cancelAnimationFrame(clockRafId);
  }
  clockRafId = null;
}

function tickClock(nowMs: number): void {
  clockRafId = null;
  if (clockSubscribers.size === 0 || isPageHidden() || isReducedMotion()) {
    return;
  }
  for (const subscriber of [...clockSubscribers]) {
    subscriber(nowMs);
  }
  if (clockSubscribers.size > 0 && !isPageHidden() && !isReducedMotion()) {
    clockRafId = requestAnimationFrame(tickClock);
  }
}

function syncClock(): void {
  if (clockSubscribers.size === 0 || isPageHidden() || isReducedMotion()) {
    stopClock();
    return;
  }
  if (clockRafId === null && typeof requestAnimationFrame === "function") {
    clockRafId = requestAnimationFrame(tickClock);
  }
}

function bindVisibilityListeners(): void {
  if (visibilityBound || typeof document === "undefined") return;
  visibilityBound = true;
  document.addEventListener("visibilitychange", syncClock);
}

function subscribeClock(subscriber: FrameSubscriber): () => void {
  bindVisibilityListeners();
  clockSubscribers.add(subscriber);
  syncClock();
  return () => {
    clockSubscribers.delete(subscriber);
    if (clockSubscribers.size === 0) {
      stopClock();
    }
  };
}

/** Test inspection helper for verifying single-clock sharing and offscreen parking. */
export function getActiveAvatarClockSubscriberCountForTest(): number {
  return clockSubscribers.size;
}

export interface SupervisorAvatarProps {
  /** Direct mood override; when omitted, reads live mood for `supervisorId`. */
  readonly mood?: SupervisorMood;
  /** Supervisor id to subscribe to when `mood` is not passed directly. */
  readonly supervisorId?: string;
  readonly size?: number;
  readonly label?: string;
  readonly className?: string;
}

const MOOD_TONE: Record<SupervisorMood, string> = {
  blocked: "bg-status-warning/15 text-status-warning ring-1 ring-status-warning/40",
  working: "bg-primary/15 text-status-working ring-1 ring-status-working/35",
  thinking: "bg-primary/15 text-primary ring-1 ring-primary/30",
  done: "bg-status-success/15 text-status-success ring-1 ring-status-success/35",
  idle: "bg-primary text-primary-foreground",
};

function SupervisorAvatarBody({
  mood,
  size = 24,
  label,
  className,
}: {
  readonly mood: SupervisorMood;
  readonly size: number;
  readonly label?: string;
  readonly className?: string;
}) {
  const hostRef = useRef<HTMLSpanElement | null>(null);
  const ribbonRef = useRef<SVGCircleElement | null>(null);
  const dot0Ref = useRef<SVGCircleElement | null>(null);
  const dot1Ref = useRef<SVGCircleElement | null>(null);
  const dot2Ref = useRef<SVGCircleElement | null>(null);
  const [inView, setInView] = useState(true);

  useEffect(() => {
    const el = hostRef.current;
    if (!el || typeof IntersectionObserver === "undefined") return;
    const observer = new IntersectionObserver((entries) => {
      const entry = entries[entries.length - 1];
      if (entry) setInView(entry.isIntersecting);
    });
    observer.observe(el);
    return () => observer.disconnect();
  }, []);

  const animated = mood === "working" || mood === "thinking";

  useEffect(() => {
    if (!animated || !inView || isReducedMotion()) return;
    return subscribeClock((nowMs) => {
      if (mood === "working" && ribbonRef.current) {
        const deg = ((nowMs * 0.18) % 360).toFixed(1);
        ribbonRef.current.setAttribute("transform", `rotate(${deg} 12 12)`);
      } else if (mood === "thinking") {
        const dots = [dot0Ref.current, dot1Ref.current, dot2Ref.current];
        const phase = (nowMs / 1000) * Math.PI * 2;
        dots.forEach((dot, idx) => {
          if (!dot) return;
          const wave = Math.sin(phase - idx * 0.9);
          const opacity = 0.35 + 0.65 * Math.max(0, wave);
          dot.setAttribute("opacity", opacity.toFixed(2));
        });
      }
    });
  }, [animated, inView, mood]);

  return (
    <span
      ref={hostRef}
      data-testid="supervisor-avatar"
      data-mood={mood}
      data-parked={inView ? "false" : "true"}
      role={label ? "img" : undefined}
      aria-label={label}
      aria-hidden={label ? undefined : true}
      style={{ width: size, height: size }}
      className={cn(
        "relative inline-grid shrink-0 place-items-center rounded-md",
        MOOD_TONE[mood],
        className,
      )}
    >
      <svg
        viewBox="0 0 24 24"
        width={Math.round(size * 0.78)}
        height={Math.round(size * 0.78)}
        fill="none"
        aria-hidden="true"
      >
        {mood === "blocked" ? (
          <>
            <circle cx="12" cy="12" r="9" stroke="currentColor" strokeWidth="1.8" opacity="0.35" />
            <line x1="12" y1="7.2" x2="12" y2="13.2" stroke="currentColor" strokeWidth="2.2" strokeLinecap="round" />
            <circle cx="12" cy="16.6" r="1.25" fill="currentColor" />
          </>
        ) : mood === "working" ? (
          <>
            <circle cx="12" cy="12" r="8.5" stroke="currentColor" strokeWidth="1.8" opacity="0.22" />
            <circle
              ref={ribbonRef}
              cx="12"
              cy="12"
              r="8.5"
              stroke="currentColor"
              strokeWidth="2.2"
              strokeLinecap="round"
              strokeDasharray="18 36"
            />
            <circle cx="9.5" cy="12" r="1.15" fill="currentColor" />
            <circle cx="14.5" cy="12" r="1.15" fill="currentColor" />
          </>
        ) : mood === "thinking" ? (
          <>
            <rect x="4" y="5.5" width="16" height="13" rx="4.5" stroke="currentColor" strokeWidth="1.7" opacity="0.45" />
            <circle ref={dot0Ref} cx="8.5" cy="12" r="1.4" fill="currentColor" opacity="0.9" />
            <circle ref={dot1Ref} cx="12" cy="12" r="1.4" fill="currentColor" opacity="0.6" />
            <circle ref={dot2Ref} cx="15.5" cy="12" r="1.4" fill="currentColor" opacity="0.35" />
          </>
        ) : mood === "done" ? (
          <>
            <circle cx="12" cy="12" r="8.8" stroke="currentColor" strokeWidth="1.8" opacity="0.45" />
            <path
              d="M8.3 12.2l2.4 2.4 5-5.2"
              stroke="currentColor"
              strokeWidth="2.1"
              strokeLinecap="round"
              strokeLinejoin="round"
            />
          </>
        ) : (
          <>
            <rect x="4.5" y="6" width="15" height="12" rx="4" stroke="currentColor" strokeWidth="1.7" />
            <line x1="12" y1="3" x2="12" y2="6" stroke="currentColor" strokeWidth="1.7" strokeLinecap="round" />
            <circle cx="9.5" cy="12" r="1.3" fill="currentColor" />
            <circle cx="14.5" cy="12" r="1.3" fill="currentColor" />
          </>
        )}
      </svg>
    </span>
  );
}

function LiveSupervisorAvatar({
  supervisorId,
  size = 24,
  label,
  className,
}: {
  readonly supervisorId: string;
  readonly size: number;
  readonly label?: string;
  readonly className?: string;
}) {
  const mood = useSupervisorMood(supervisorId);
  return <SupervisorAvatarBody mood={mood} size={size} label={label} className={className} />;
}

export function SupervisorAvatar({
  mood,
  supervisorId,
  size = 24,
  label,
  className,
}: SupervisorAvatarProps) {
  if (mood !== undefined) {
    return <SupervisorAvatarBody mood={mood} size={size} label={label} className={className} />;
  }
  if (supervisorId) {
    return <LiveSupervisorAvatar supervisorId={supervisorId} size={size} label={label} className={className} />;
  }
  return <SupervisorAvatarBody mood="idle" size={size} label={label} className={className} />;
}
