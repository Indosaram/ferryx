// Chart colours come from the same `--<token>-rgb` triplets Tailwind's `rgb(var(--<token>-rgb) / <alpha-value>)`
// colours read (ui/tailwind.config.js), so every series follows the active t3code theme document.
export type ChartToken =
  | "status-working"
  | "status-success"
  | "status-warning"
  | "muted-foreground"
  | "popover"
  | "popover-foreground";

export function chartColor(token: ChartToken, alpha?: number): string {
  return alpha === undefined ? `rgb(var(--${token}-rgb))` : `rgb(var(--${token}-rgb) / ${alpha})`;
}

/** `border` is a translucent token: its alpha lives in `--border-alpha`, as in the Tailwind `border` colour. */
export const CHART_GRID_STROKE = "rgb(var(--border-rgb) / var(--border-alpha))";

export const CHART_AXIS_TICK = { fill: chartColor("muted-foreground"), fontSize: 10 } as const;

export const CHART_TOOLTIP_CONTENT_STYLE = {
  background: chartColor("popover"),
  border: `1px solid ${CHART_GRID_STROKE}`,
  borderRadius: 6,
  color: chartColor("popover-foreground"),
  fontSize: 11,
  padding: "4px 8px",
} as const;
