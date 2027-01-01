import { send, words } from "./bridge";
import { button, h } from "./dom";
import { createStage } from "./stage";

let close: (() => void) | null = null;

/** Shows a picture of a document alone on the screen. The app's back gesture closes it too. */
export function openLightbox(src: string, alt: string): void {
  close?.();
  const before = document.activeElement;
  const picture = h("img", { alt, src });
  const stage = createStage(picture);
  const done = button(words().closeImage, "close", () => close?.(), "\u2715");
  const box = h("div", { class: "lightbox", role: "dialog", "aria-modal": "true", "aria-label": alt || words().expandImage }, stage.element, done);
  close = () => {
    close = null;
    box.remove();
    document.body.classList.remove("covered");
    if (before instanceof HTMLElement) before.focus();
    send({ on: "overlay", open: false });
  };
  document.body.classList.add("covered");
  document.body.append(box);
  if (picture.complete) stage.fit();
  else picture.addEventListener("load", stage.fit);
  done.focus();
  send({ on: "overlay", open: true });
}

export const closeLightbox = (): void => close?.();
