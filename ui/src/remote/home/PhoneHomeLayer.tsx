import { forwardRef, useEffect, useImperativeHandle, useRef, useState, type ReactNode } from "react";
import { flushSync } from "react-dom";

import type { EdgeSwipeUnderlay } from "./useEdgeSwipeBack";

export type PhoneHomeLayerProps = {
  /** A Session screen lies on top. */
  readonly covered: boolean;
  readonly children: ReactNode;
};

/**
 * Keeps the phone home mounted under the Session screen, so going back finds the list where it
 * was left and an edge swipe uncovers it. While hidden it keeps its last content: streaming chat
 * renders the app many times a second, and none of that reaches the home.
 */
export const PhoneHomeLayer = forwardRef<EdgeSwipeUnderlay, PhoneHomeLayerProps>(function PhoneHomeLayer(
  { covered, children },
  ref,
) {
  const elementRef = useRef<HTMLDivElement>(null);
  const [revealed, setRevealed] = useState(false);
  const hidden = covered && !revealed;
  const wasHiddenRef = useRef(false);
  const contentRef = useRef(children);
  // The render that hides the home still updates it, so its content knows it is covered.
  if (!hidden || !wasHiddenRef.current) contentRef.current = children;
  wasHiddenRef.current = hidden;

  useEffect(() => {
    if (!covered) setRevealed(false);
  }, [covered]);

  useImperativeHandle(
    ref,
    () => ({
      element: () => elementRef.current,
      // The first dragged frame must already show it.
      reveal: () => flushSync(() => setRevealed(true)),
      conceal: () => setRevealed(false),
    }),
    [],
  );

  return (
    <div
      ref={elementRef}
      data-testid="phone-home-layer"
      data-covered={covered ? "true" : undefined}
      aria-hidden={covered ? true : undefined}
      {...(covered ? { inert: "" as unknown as boolean } : {})}
      className="absolute inset-0 flex flex-col"
      // Not display:none, which would drop the scroll position.
      style={hidden ? { visibility: "hidden" } : undefined}
    >
      {contentRef.current}
    </div>
  );
});
