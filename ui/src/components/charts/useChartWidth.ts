import { useLayoutEffect, useRef, useState } from "react";

/**
 * Width of the element the ref is attached to, for charts drawn at a fixed pixel size. Recharts'
 * ResponsiveContainer needs ResizeObserver, which jsdom lacks; here the chart keeps `fallback`
 * until a real width is measured and only tracks resizes where ResizeObserver exists.
 */
export function useChartWidth<T extends HTMLElement>(fallback: number) {
  const ref = useRef<T>(null);
  const [width, setWidth] = useState(fallback);
  useLayoutEffect(() => {
    const element = ref.current;
    if (!element) return;
    const measure = () => {
      const next = Math.floor(element.clientWidth);
      if (next > 0) setWidth(next);
    };
    measure();
    if (typeof ResizeObserver === "undefined") return;
    const observer = new ResizeObserver(measure);
    observer.observe(element);
    return () => observer.disconnect();
  }, []);
  return [ref, width] as const;
}
