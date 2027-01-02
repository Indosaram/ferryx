// Where a touch lands on the page of the computer. The picture of the page is drawn whole inside
// the surface ("contain"), and the surface can be zoomed and moved.
import type { Frame } from "./reference";

export type Size = Readonly<{ width: number; height: number }>;
export type Zoom = Readonly<{ scale: number; x: number; y: number }>;
export const NO_ZOOM: Zoom = { scale: 1, x: 0, y: 0 };
export const MAX_ZOOM = 4;

const between = (value: number, low: number, high: number) => {
  "worklet";
  return Math.min(Math.max(value, low), high);
};

/** Keeps the zoomed surface over the whole area. */
export function clampZoom({ scale: wanted, x, y }: Zoom, { width, height }: Size): Zoom {
  "worklet";
  const scale = between(wanted, 1, MAX_ZOOM);
  return { scale, x: between(x, width - width * scale, 0), y: between(y, height - height * scale, 0) };
}

/** Zooms so that what was under the fingers at the start stays under them. */
export function pinchedZoom(start: Zoom, from: { x: number; y: number }, to: { x: number; y: number }, factor: number, size: Size): Zoom {
  "worklet";
  const scale = between(start.scale * factor, 1, MAX_ZOOM);
  const grown = scale / start.scale;
  return clampZoom({ scale, x: to.x - (from.x - start.x) * grown, y: to.y - (from.y - start.y) * grown }, size);
}

/** Moves the zoomed view by a finger's way. What the view cannot take is left for the page to scroll. */
export function pan(zoom: Zoom, dx: number, dy: number, size: Size): { zoom: Zoom; left: { x: number; y: number } } {
  "worklet";
  const moved = clampZoom({ scale: zoom.scale, x: zoom.x + dx, y: zoom.y + dy }, size);
  return { zoom: moved, left: { x: dx - (moved.x - zoom.x), y: dy - (moved.y - zoom.y) } };
}

export type Picture = Readonly<{ left: number; top: number; width: number; height: number }>;

export function pictureIn(surface: Size, image: Size): Picture {
  const scale = Math.min(surface.width / image.width, surface.height / image.height);
  const width = image.width * scale;
  const height = image.height * scale;
  return { left: (surface.width - width) / 2, top: (surface.height - height) / 2, width, height };
}

export type PagePoint = Readonly<{ u: number; v: number }>;

/** The place on the page as shares of its width and height, or null beside the page. */
export function pagePoint(touch: { x: number; y: number }, zoom: Zoom, picture: Picture): PagePoint | null {
  const u = ((touch.x - zoom.x) / zoom.scale - picture.left) / picture.width;
  const v = ((touch.y - zoom.y) / zoom.scale - picture.top) / picture.height;
  return u >= 0 && u <= 1 && v >= 0 && v <= 1 ? { u, v } : null;
}

/** How far the page scrolls, in its own pixels, for a finger's way on the surface. */
export function scrollDelta(way: { x: number; y: number }, zoom: Zoom, picture: Picture, frame: Frame): { deltaX: number; deltaY: number } {
  const { captureRect } = frame.metadata;
  return {
    deltaX: (-way.x / zoom.scale) * (captureRect.width / picture.width),
    deltaY: (-way.y / zoom.scale) * (captureRect.height / picture.height),
  };
}
