// Recharts-free half of the token chart, so the inspector can decide whether to load the chart at all.
import type { DagNodeRunStats } from "../../lib/dagTypes";
import type { ChartToken } from "./chartTheme";

export type TokenUsageRow = { readonly label: string; readonly value: number; readonly token: ChartToken };

const TOKEN_USAGE_ROW_HEIGHT = 22;
const TOKEN_USAGE_PADDING = 8;

export function tokenUsageRows(stats: DagNodeRunStats): TokenUsageRow[] {
  const rows: { label: string; value: number | null | undefined; token: ChartToken }[] = [
    { label: "Input", value: stats.inputTokens, token: "status-working" },
    { label: "Output", value: stats.outputTokens, token: "status-success" },
    { label: "Cache read", value: stats.cacheReadTokens, token: "muted-foreground" },
    { label: "Cache write", value: stats.cacheWriteTokens, token: "status-warning" },
  ];
  return rows.filter(
    (row): row is TokenUsageRow => typeof row.value === "number" && Number.isFinite(row.value) && row.value >= 0,
  );
}

export function tokenUsageChartHeight(rowCount: number): number {
  return rowCount * TOKEN_USAGE_ROW_HEIGHT + TOKEN_USAGE_PADDING;
}
