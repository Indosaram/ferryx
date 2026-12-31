import { applyGridFrame, parseGridFrame, type TerminalGridState } from "../../ui/src/remote/terminalGridProtocol";
import { busyFrame, Loopback, percentile, utf8Hex } from "./loopback";

const screen = (frames: string[]) =>
  frames
    .reduce<TerminalGridState | null>((state, frame) => applyGridFrame(state, parseGridFrame(frame)!), null)!
    .lines.map(line => line.runs.map(run => run.text).join(""));

test("echoes input as frames the web client reads the same way", () => {
  const loopback = new Loopback(20, 3);
  const frames = [loopback.clear(), loopback.input("안녕"), loopback.input("\u007f하\r"), loopback.input("ok")];
  expect(screen(frames)).toEqual(["안하", "ok", ""]);
  expect(loopback.received).toBe("안녕\u007f하\rok");
  expect(utf8Hex("값")).toBe("ea b0 92");
});

test("a scrolled screen is sent whole", () => {
  const loopback = new Loopback(10, 2);
  expect(screen([loopback.clear(), loopback.input("a\rb\rc")])).toEqual(["b", "c"]);
});

test("a busy frame fits the screen", () => {
  const frame = parseGridFrame(busyFrame(48, 26, 3))!;
  expect(frame.lines).toHaveLength(13);
  for (const line of frame.lines) expect(line.runs.reduce((sum, run) => sum + run.cells!, 0)).toBeLessThanOrEqual(48);
});

test("percentile takes the nearest rank", () => {
  expect(percentile([5, 1, 4, 2, 3], 95)).toBe(5);
  expect(percentile([5, 1, 4, 2, 3], 50)).toBe(3);
});
