import { useEffect, useRef, useState } from "react";

/**
 * Plays a scene as numbered steps while it is on screen, holding step n for durations[n] ms and
 * looping. The server render and a reduced-motion visitor get the last step, which must
 * therefore read as the finished picture.
 */
export function useSteps<T extends HTMLElement>(durations: readonly number[]) {
  const ref = useRef<T>(null);
  const last = durations.length - 1;
  const [step, setStep] = useState(last);
  const [visible, setVisible] = useState(false);

  useEffect(() => {
    if (window.matchMedia("(prefers-reduced-motion: reduce)").matches) return;
    setStep(0);
    const observer = new IntersectionObserver(([entry]) => setVisible(entry!.isIntersecting), { threshold: 0.25 });
    observer.observe(ref.current!);
    return () => observer.disconnect();
  }, []);

  useEffect(() => {
    if (!visible) return;
    const timer = window.setTimeout(() => setStep(step === last ? 0 : step + 1), durations[step]);
    return () => window.clearTimeout(timer);
  }, [visible, step, last, durations]);

  return { ref, step };
}
