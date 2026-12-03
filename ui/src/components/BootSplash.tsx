import { useLayoutEffect, useRef } from "react";

/**
 * Full-screen boot splash, shown while the initial project bootstrap resolves.
 *
 * This mirrors the static `#boot-splash` markup in `index.html` so the handoff from the
 * document to React is invisible: the crown keeps the same size and position, and the
 * animation adopts the document's clock instead of restarting. Keep the two in step when
 * changing either.
 *
 * Pure CSS on purpose - no timers, no state. The specular band sweeps the brushed metal from
 * the first frame, and the ferry ring is held back by an `animation-delay` so it only appears
 * when booting genuinely runs long (>= 3s).
 */
export function BootSplash({ label = "Loading Ferryx" }: { label?: string }) {
  const root = useRef<HTMLDivElement>(null);

  useLayoutEffect(() => {
    const node = root.current;
    if (!node) return;
    // The document splash painted in index.html has been animating since the HTML parsed, and
    // React replaces that subtree. Without this the sweep would snap back to its first frame and
    // a slow boot's ring would restart its 3s delay, so adopt the elapsed document time.
    const elapsed = performance.now();
    try {
      for (const animation of node.getAnimations({ subtree: true })) {
        animation.currentTime = elapsed;
      }
    } catch {
      // An engine without subtree support keeps the CSS timeline; the splash still renders.
    }
  }, []);

  return (
    <div id="boot-splash" ref={root} role="status" aria-label={label}>
      <div className="boot-halo" />
      <div className="boot-mark">
        <img className="boot-crown" src="/boot-crown.png" alt="" />
        <img className="boot-shine" src="/boot-crown.png" alt="" />
      </div>
      <div className="boot-ring" />
    </div>
  );
}
