import { useEffect, useRef, useState } from "react";

/**
 * Plays a scene as numbered steps while it is on screen, holding step n for durations[n] ms and
 * looping until the visitor pauses it with toggle. The server render and a reduced-motion
 * visitor get the last step, paused, which must therefore read as the finished picture.
 */
export function useSteps<T extends HTMLElement>(durations: readonly number[]) {
  const ref = useRef<T>(null);
  const last = durations.length - 1;
  const [step, setStep] = useState(last);
  const [visible, setVisible] = useState(false);
  const [playing, setPlaying] = useState(false);

  useEffect(() => {
    if (!window.matchMedia("(prefers-reduced-motion: reduce)").matches) {
      setStep(0);
      setPlaying(true);
    }
    const observer = new IntersectionObserver(([entry]) => setVisible(entry!.isIntersecting), { threshold: 0.25 });
    observer.observe(ref.current!);
    return () => observer.disconnect();
  }, []);

  useEffect(() => {
    if (!visible || !playing) return;
    const timer = window.setTimeout(() => setStep(step === last ? 0 : step + 1), durations[step]);
    return () => window.clearTimeout(timer);
  }, [visible, playing, step, last, durations]);

  const toggle = () => {
    // The last step is the finished picture, so playing on from it starts the scene over.
    if (!playing && step === last) setStep(0);
    setPlaying(!playing);
  };

  return { ref, step, playing, toggle };
}
