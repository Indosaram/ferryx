import { h } from "./dom";

const MOST = 8;
const STEP = 1.5;

export interface Stage {
  element: HTMLElement;
  zoom(to: "in" | "out" | "fit" | "actual"): void;
  rotate(): void;
  /** Back to the whole picture; call it when the picture has loaded. */
  fit(): void;
}

/** A picture to pinch, drag and turn. The scale counts from the picture's own pixels. */
export function createStage(picture: HTMLImageElement): Stage {
  const element = h("div", { class: "stage" }, picture);
  const fingers = new Map<number, { x: number; y: number }>();
  let scale = 1;
  let x = 0;
  let y = 0;
  let turn = 0;
  let fitted = true;

  const size = () => {
    // An SVG without a size of its own fills the screen.
    const width = picture.naturalWidth || element.clientWidth;
    const height = picture.naturalHeight || element.clientHeight;
    return turn % 180 === 0 ? { width, height } : { width: height, height: width };
  };
  const whole = () => {
    const { width, height } = size();
    return Math.min(1, element.clientWidth / width, element.clientHeight / height) || 1;
  };
  const clamp = (value: number, picture: number, room: number) => {
    const spare = Math.max(0, (picture - room) / 2);
    return Math.min(spare, Math.max(-spare, value));
  };
  const draw = () => {
    const { width, height } = size();
    x = clamp(x, width * scale, element.clientWidth);
    y = clamp(y, height * scale, element.clientHeight);
    picture.style.transform = `translate(-50%, -50%) translate(${x}px, ${y}px) rotate(${turn}deg) scale(${scale})`;
  };
  /** Zooms and keeps what is under the point where it is. */
  const zoomAt = (next: number, px: number, py: number) => {
    const least = whole();
    const to = Math.min(Math.max(next, least), Math.max(MOST, least));
    const cx = px - element.clientWidth / 2;
    const cy = py - element.clientHeight / 2;
    x = cx - ((cx - x) * to) / scale;
    y = cy - ((cy - y) * to) / scale;
    scale = to;
    fitted = to === least;
    draw();
  };
  const fit = () => {
    scale = whole();
    x = 0;
    y = 0;
    fitted = true;
    draw();
  };
  const middle = (): [number, number] => [element.clientWidth / 2, element.clientHeight / 2];

  let tapAt = 0;
  let moved = false;
  element.addEventListener("pointerdown", (event) => {
    element.setPointerCapture(event.pointerId);
    fingers.set(event.pointerId, { x: event.clientX, y: event.clientY });
    if (fingers.size === 1) moved = false;
  });
  element.addEventListener("pointermove", (event) => {
    const last = fingers.get(event.pointerId);
    if (!last) return;
    const now = { x: event.clientX, y: event.clientY };
    const other = [...fingers].find(([id]) => id !== event.pointerId)?.[1];
    if (Math.hypot(now.x - last.x, now.y - last.y) > 2) moved = true;
    if (other) {
      const before = Math.hypot(last.x - other.x, last.y - other.y);
      const after = Math.hypot(now.x - other.x, now.y - other.y);
      x += (now.x - last.x) / 2;
      y += (now.y - last.y) / 2;
      if (before > 0) zoomAt(scale * (after / before), (now.x + other.x) / 2, (now.y + other.y) / 2);
    } else {
      x += now.x - last.x;
      y += now.y - last.y;
      draw();
    }
    fingers.set(event.pointerId, now);
  });
  const lift = (event: PointerEvent) => {
    const last = fingers.get(event.pointerId);
    fingers.delete(event.pointerId);
    if (!last || moved || event.type !== "pointerup" || fingers.size > 0) return;
    const double = event.timeStamp - tapAt < 300;
    tapAt = double ? 0 : event.timeStamp;
    if (!double) return;
    if (fitted) zoomAt(Math.max(1, scale * 2.5), last.x, last.y);
    else fit();
  };
  element.addEventListener("pointerup", lift);
  element.addEventListener("pointercancel", lift);
  element.addEventListener("wheel", (event) => {
    event.preventDefault();
    zoomAt(scale * Math.exp(-event.deltaY / 300), event.clientX, event.clientY);
  }, { passive: false });
  new ResizeObserver(() => (fitted ? fit() : draw())).observe(element);

  return {
    element,
    fit,
    zoom(to) {
      if (to === "fit") fit();
      else if (to === "actual") zoomAt(1, ...middle());
      else zoomAt(to === "in" ? scale * STEP : scale / STEP, ...middle());
    },
    rotate() {
      turn = (turn + 90) % 360;
      fit();
    },
  };
}
