import { clampZoom, MAX_ZOOM, NO_ZOOM, pagePoint, pan, pictureIn, pinchedZoom, scrollDelta } from "./geometry";
import type { Frame } from "./reference";

const SURFACE = { width: 400, height: 800 };
// A wide page on a tall phone: 400 x 300 in the middle, with 250 free above and below.
const PICTURE = pictureIn(SURFACE, { width: 800, height: 600 });

test("a touch lands on the page where the finger is, and beside it on nothing", () => {
  expect(PICTURE).toEqual({ left: 0, top: 250, width: 400, height: 300 });
  expect(pagePoint({ x: 100, y: 325 }, NO_ZOOM, PICTURE)).toEqual({ u: 0.25, v: 0.25 });
  expect(pagePoint({ x: 100, y: 249 }, NO_ZOOM, PICTURE)).toBeNull();
  expect(pagePoint({ x: 100, y: 551 }, NO_ZOOM, PICTURE)).toBeNull();
});

test("what is between the fingers stays there while they spread", () => {
  const fingers = { x: 100, y: 325 };
  const zoomed = pinchedZoom(NO_ZOOM, fingers, fingers, 2, SURFACE);
  expect(zoomed.scale).toBe(2);
  expect(pagePoint(fingers, zoomed, PICTURE)).toEqual({ u: 0.25, v: 0.25 });
});

test("zoom stays between the whole page and four times", () => {
  const at = { x: 200, y: 400 };
  expect(pinchedZoom(NO_ZOOM, at, at, 0.2, SURFACE)).toEqual(NO_ZOOM);
  expect(pinchedZoom(NO_ZOOM, at, at, 50, SURFACE).scale).toBe(MAX_ZOOM);
  expect(clampZoom({ scale: 2, x: 30, y: -5_000 }, SURFACE)).toEqual({ scale: 2, x: 0, y: -800 });
});

test("a drag moves the zoomed view to its edge and scrolls the page with the rest", () => {
  const moved = pan({ scale: 2, x: -100, y: -780 }, 0, -50, SURFACE);
  expect(moved).toEqual({ zoom: { scale: 2, x: -100, y: -800 }, left: { x: 0, y: -30 } });
  // Without zoom there is nothing to move, so all of it scrolls.
  expect(pan(NO_ZOOM, 0, -50, SURFACE).left).toEqual({ x: 0, y: -50 });
});

test("the page follows the finger: its pixels count, not those of the phone", () => {
  const frame = { metadata: { captureRect: { x: 0, y: 0, width: 800, height: 600 } } } as Frame;
  const up = scrollDelta({ x: 0, y: -50 }, NO_ZOOM, PICTURE, frame);
  expect(up.deltaY).toBe(100);
  expect(scrollDelta({ x: 0, y: -50 }, { scale: 2, x: 0, y: 0 }, PICTURE, frame).deltaY).toBe(50);
});
