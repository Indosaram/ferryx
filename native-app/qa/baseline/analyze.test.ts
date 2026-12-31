import { parseFrames, parseFrameStats, parseMemory, percentile, settleTime } from "./analyze";

const recording = `frame:0    pts:0       pts_time:0
lavfi.scene_score=0.000000
frame:1    pts:45000   pts_time:0.5
lavfi.scene_score=0.120000
frame:2    pts:108000  pts_time:1.2
lavfi.scene_score=0.031000
frame:3    pts:270000  pts_time:3
lavfi.scene_score=0.000200
`;

test("a launch lasts from the first visible change to the last one", () => {
  const frames = parseFrames(recording);
  expect(frames).toHaveLength(4);
  expect(settleTime(frames, 8)).toBe(700);
});

test("a recording that ends while the screen still changes gives no time", () => {
  expect(settleTime(parseFrames(recording), 1.5)).toBeUndefined();
  expect(settleTime([], 8)).toBeUndefined();
});

test("percentiles name a measured run", () => {
  const runs = [5, 1, 4, 2, 3];
  expect([percentile(runs, 50), percentile(runs, 95), percentile([], 50)]).toEqual([3, 5, undefined]);
});

test("frame statistics come from the gfxinfo summary", () => {
  const output = "Total frames rendered: 400\nJanky frames: 6 (1.50%)\n50th percentile: 6ms\n90th percentile: 9ms\n95th percentile: 11ms\n99th percentile: 23ms\n";
  expect(parseFrameStats(output)).toEqual({ frames: 400, janky: 6, jankyPercent: 1.5, p50: 6, p90: 9, p95: 11, p99: 23 });
  expect(parseFrameStats("Total frames rendered: 0\nJanky frames: 0 (0.00%)")).toBeUndefined();
});

test("memory adds up the app's processes", () => {
  expect(parseMemory("TOTAL PSS:   100    TOTAL RSS: 9\n...\n TOTAL PSS:    50   TOTAL RSS: 9")).toBe(150);
  expect(parseMemory("No process found")).toBeUndefined();
});
