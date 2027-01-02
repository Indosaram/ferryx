import { describe, expect, test } from "bun:test";
import {
  classifyRendererDecision,
  DEFAULT_BURST_LINES,
  FRAME_BUDGET_MS,
  generateBurstFrames,
  runDomBurstBenchmark,
  runDomCjkImeBenchmark,
  runFullDomGridBenchmark,
  runProtocolBurstBenchmark,
  summarizeLatencyMs,
} from "./domGridBench";

describe("mobile DOM terminal burst and CJK IME benchmark gate", () => {
  test("computes nearest-rank latency percentiles without mutating input samples", () => {
    const samples = [12, 2, 18, 1, 9, 4, 15, 3, 20, 6];
    const summary = summarizeLatencyMs(samples);
    expect(summary).toEqual({
      sampleCount: 10,
      min: 1,
      mean: 9,
      p50: 6,
      p90: 18,
      p95: 20,
      p99: 20,
      max: 20,
    });
    expect(samples).toEqual([12, 2, 18, 1, 9, 4, 15, 3, 20, 6]);
    expect(() => summarizeLatencyMs([])).toThrow();
  });

  test("generates deterministic 10,000-line styled + CJK gridDiff burst frames", () => {
    const { initialFrameJson, diffFramesJson, totalLines } = generateBurstFrames(DEFAULT_BURST_LINES, 80, 24, 24);
    expect(totalLines).toBe(10_000);
    expect(JSON.parse(initialFrameJson).type).toBe("grid");
    expect(diffFramesJson.length).toBe(Math.ceil(10_000 / 24));
    const tail = JSON.parse(diffFramesJson[diffFramesJson.length - 1]);
    expect(tail.type).toBe("gridDiff");
    const tailText = tail.lines[tail.lines.length - 1].runs.map((r: { text: string }) => r.text).join("");
    expect(tailText).toContain("[10000]");
  });

  test("benchmarks 10,000-line protocol parse + apply throughput against 16.7ms budget", () => {
    const metrics = runProtocolBurstBenchmark({ totalLines: 10_000, cols: 80, rows: 24, linesPerFrame: 24 });
    expect(metrics.mode).toBe("protocol");
    expect(metrics.totalLines).toBe(10_000);
    expect(metrics.frameBudgetMs).toBe(FRAME_BUDGET_MS);
    expect(metrics.frameCount).toBe(Math.ceil(10_000 / 24));
    expect(metrics.linesPerSecond).toBeGreaterThan(0);
    expect(metrics.frameLatencyMs.min).toBeGreaterThanOrEqual(0);
    expect(metrics.frameLatencyMs.min).toBeLessThanOrEqual(metrics.frameLatencyMs.p50);
    expect(metrics.frameLatencyMs.p50).toBeLessThanOrEqual(metrics.frameLatencyMs.p95);
    expect(metrics.frameLatencyMs.p95).toBeLessThanOrEqual(metrics.frameLatencyMs.max);
    expect(metrics.lastRenderedLineText).toContain("[10000]");
  });

  test("benchmarks 10,000-line DOM grid burst and rapid CJK IME updates with structured JSON output", async () => {
    const report = await runFullDomGridBenchmark({
      totalLines: 10_000,
      cols: 80,
      rows: 24,
      linesPerFrame: 24,
      imeCycles: 10,
      frameBudgetMs: FRAME_BUDGET_MS,
    });

    expect(report.schemaVersion).toBe(1);
    expect(report.frameBudgetMs).toBe(16.7);
    expect(report.domBurst.mode).toBe("dom");
    expect(report.domBurst.totalLines).toBe(10_000);
    expect(report.domBurst.frameCount).toBe(Math.ceil(10_000 / 24));
    expect(report.domBurst.lastRenderedLineText).toContain("[10000]");
    expect(report.domBurst.linesPerSecond).toBeGreaterThan(0);
    expect(report.domBurst.frameLatencyMs.sampleCount).toBe(report.domBurst.frameCount);
    expect(report.domBurst.overBudgetRatio).toBeGreaterThanOrEqual(0);
    expect(report.domBurst.overBudgetRatio).toBeLessThanOrEqual(1);

    expect(report.cjkIme.cycles).toBe(10);
    expect(report.cjkIme.committedSequences).toBe(40);
    expect(report.cjkIme.updateCount).toBeGreaterThanOrEqual(200);
    expect(report.cjkIme.integrityVerified).toBe(true);
    expect(report.cjkIme.frameBudgetMs).toBe(16.7);
    expect(report.cjkIme.updateLatencyMs.p50).toBeLessThanOrEqual(report.cjkIme.updateLatencyMs.p95);

    // Structured JSON must round-trip cleanly for CI/evidence pipelines.
    const serialized = JSON.stringify(report);
    const parsed = JSON.parse(serialized);
    expect(parsed.measurement).toBe("mobile-dom-grid-burst-and-cjk-ime-benchmark");
    expect(typeof parsed.recommendation.nativeRendererTriggered).toBe("boolean");
    expect(parsed.recommendation.rationale.length).toBeGreaterThan(0);
  });

  test("gates native-renderer recommendation strictly on 16.7ms p95 budget", () => {
    const within = classifyRendererDecision(
      {
        frameBudgetMs: FRAME_BUDGET_MS,
        overBudgetRatio: 0,
        frameLatencyMs: { sampleCount: 100, min: 0.4, mean: 1.2, p50: 1.0, p90: 2.1, p95: 3.4, p99: 5.0, max: 7.2 },
      },
      {
        frameBudgetMs: FRAME_BUDGET_MS,
        overBudgetRatio: 0,
        updateLatencyMs: { sampleCount: 100, min: 0.2, mean: 0.8, p50: 0.7, p90: 1.5, p95: 2.1, p99: 3.0, max: 4.1 },
      },
    );
    expect(within.nativeRendererTriggered).toBe(false);
    expect(within.triggers).toEqual([]);

    const exceeded = classifyRendererDecision(
      {
        frameBudgetMs: FRAME_BUDGET_MS,
        overBudgetRatio: 0.2,
        frameLatencyMs: { sampleCount: 100, min: 1.0, mean: 10.0, p50: 9.0, p90: 16.0, p95: 21.4, p99: 28.0, max: 35.0 },
      },
      {
        frameBudgetMs: FRAME_BUDGET_MS,
        overBudgetRatio: 0.1,
        updateLatencyMs: { sampleCount: 100, min: 0.5, mean: 8.0, p50: 6.0, p90: 15.0, p95: 19.2, p99: 24.0, max: 29.0 },
      },
    );
    expect(exceeded.nativeRendererTriggered).toBe(true);
    expect(exceeded.triggers).toHaveLength(2);
    expect(exceeded.triggers[0]).toContain("burst_p95_exceeded_budget");
    expect(exceeded.triggers[1]).toContain("cjk_ime_p95_exceeded_budget");
  });

  test("validates individual runners reject invalid configuration", async () => {
    expect(() => runProtocolBurstBenchmark({ totalLines: 0 })).toThrow();
    await expect(runDomBurstBenchmark({ totalLines: -10 })).rejects.toThrow();
    await expect(runDomCjkImeBenchmark({ cycles: 0 })).rejects.toThrow();
  });
});
