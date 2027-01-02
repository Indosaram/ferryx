import { composeJamoRuns } from "../../../ui/src/remote/hangulComposition";
import { applyGridFrame, parseGridFrame, type TerminalGridState } from "../../../packages/remote-core/src/terminalGridProtocol";
import frames from "./fixtures/frames.json";
import hangul from "./fixtures/hangul.json";

// The native code cannot share the web client's rules, so it is held to the same cases.

test.each(hangul)("%s is composed to %s", (letters, text) => {
  expect(composeJamoRuns(letters!)).toBe(text);
});

test.each(frames.apply)("$name", ({ frames, screen }) => {
  let state: TerminalGridState | null = null;
  for (const frame of frames) state = applyGridFrame(state, parseGridFrame(JSON.stringify(frame))!);
  expect({
    cols: state?.cols,
    rows: state?.rows,
    cursor: [state?.cursor.x, state?.cursor.y],
    text: state?.lines.map(line => line.runs.map(run => run.text).join("")),
  }).toEqual(screen);
});

test.each(frames.refuse)("refuses %s", text => {
  expect(parseGridFrame(text)).toBeNull();
});
