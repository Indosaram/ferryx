import { useMemo } from "react";
import { CartesianGrid, Line, LineChart, Tooltip, XAxis, YAxis } from "recharts";

import type { ResourceHistory } from "../../lib/systemResources";
import { CHART_AXIS_TICK, CHART_GRID_STROKE, CHART_TOOLTIP_CONTENT_STYLE, chartColor } from "./chartTheme";
import { useChartWidth } from "./useChartWidth";

function toPercent(ratio: number | null | undefined): number | null {
  return ratio === null || ratio === undefined ? null : Math.min(100, Math.max(0, ratio * 100));
}

/**
 * CPU and memory over the dialog's sampled history. A sample the host could not report stays a gap
 * (`connectNulls={false}`) instead of being drawn as zero or bridged.
 */
export default function ResourceHistoryChart({ history, height }: { history: ResourceHistory; height: number }) {
  const [ref, width] = useChartWidth<HTMLDivElement>(480);
  const data = useMemo(
    () =>
      history.cpu.map((cpu, index) => ({
        index,
        cpu: toPercent(cpu),
        memory: toPercent(history.memory[index]),
      })),
    [history],
  );
  const last = data.length - 1;
  return (
    <div ref={ref} data-testid="resource-history-chart" className="w-full">
      <LineChart width={width} height={height} data={data} margin={{ top: 6, right: 8, bottom: 0, left: 0 }}>
        <CartesianGrid vertical={false} stroke={CHART_GRID_STROKE} />
        <XAxis dataKey="index" hide />
        <YAxis
          domain={[0, 100]}
          ticks={[0, 50, 100]}
          tickFormatter={(value: number) => `${value}%`}
          width={36}
          tick={CHART_AXIS_TICK}
          axisLine={false}
          tickLine={false}
        />
        <Tooltip
          isAnimationActive={false}
          cursor={{ stroke: CHART_GRID_STROKE }}
          contentStyle={CHART_TOOLTIP_CONTENT_STYLE}
          labelStyle={{ color: chartColor("muted-foreground") }}
          labelFormatter={(label) => {
            const ago = typeof label === "number" ? last - label : null;
            if (ago === null) return "";
            return ago === 0 ? "Latest sample" : `${ago} ${ago === 1 ? "sample" : "samples"} ago`;
          }}
          formatter={(value) => (typeof value === "number" ? `${Math.round(value)}%` : "—")}
        />
        <Line
          type="monotone"
          dataKey="cpu"
          name="CPU"
          stroke={chartColor("status-working")}
          strokeWidth={1.5}
          dot={false}
          connectNulls={false}
          isAnimationActive={false}
        />
        <Line
          type="monotone"
          dataKey="memory"
          name="Memory"
          stroke={chartColor("status-success")}
          strokeWidth={1.5}
          dot={false}
          connectNulls={false}
          isAnimationActive={false}
        />
      </LineChart>
    </div>
  );
}
