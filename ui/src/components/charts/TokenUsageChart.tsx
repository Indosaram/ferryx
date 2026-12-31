import { Bar, BarChart, Cell, XAxis, YAxis } from "recharts";

import { CHART_AXIS_TICK, chartColor } from "./chartTheme";
import type { TokenUsageRow } from "./tokenUsage";
import { useChartWidth } from "./useChartWidth";

/** Token counts per kind as horizontal bars: one run's breakdown, not a series over time. */
export default function TokenUsageChart({ rows, height }: { rows: readonly TokenUsageRow[]; height: number }) {
  const [ref, width] = useChartWidth<HTMLDivElement>(360);
  const summary = rows.map((row) => `${row.label} ${row.value.toLocaleString("en-US")} tokens`).join(", ");
  return (
    <div ref={ref} role="img" aria-label={summary} data-testid="token-usage-chart" className="w-full">
      <BarChart
        width={width}
        height={height}
        data={[...rows]}
        layout="vertical"
        margin={{ top: 4, right: 8, bottom: 4, left: 0 }}
        accessibilityLayer={false}
      >
        <XAxis type="number" hide domain={[0, "dataMax"]} />
        <YAxis
          type="category"
          dataKey="label"
          width={76}
          tick={CHART_AXIS_TICK}
          axisLine={false}
          tickLine={false}
        />
        <Bar dataKey="value" barSize={10} radius={[0, 3, 3, 0]} isAnimationActive={false}>
          {rows.map((row) => (
            <Cell key={row.label} fill={chartColor(row.token)} />
          ))}
        </Bar>
      </BarChart>
    </div>
  );
}
