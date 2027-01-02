import type { PageDocument } from "../protocol";
import { send, type View } from "./bridge";
import { h, sourceUrl } from "./dom";
import { createStage } from "./stage";

/** The longest edge of a copied picture; phones refuse to hold more on a canvas. */
const LONGEST = 4096;

/** What is on the screen as a PNG, which every clipboard takes. */
export function pictureOf(source: HTMLImageElement | HTMLVideoElement, width: number, height: number): string {
  const shrink = Math.min(1, LONGEST / Math.max(width, height));
  const canvas = h("canvas");
  canvas.width = Math.round(width * shrink);
  canvas.height = Math.round(height * shrink);
  const context = canvas.getContext("2d");
  if (!context || canvas.width === 0 || canvas.height === 0) throw new Error("there is no picture to copy yet");
  context.drawImage(source, 0, 0, canvas.width, canvas.height);
  return canvas.toDataURL("image/png").slice("data:image/png;base64,".length);
}

export function openImage(content: Extract<PageDocument, { kind: "image" }>, root: HTMLElement): View {
  const picture = h("img", { alt: content.name });
  const stage = createStage(picture);
  root.append(stage.element);
  document.body.classList.add("covered");
  picture.addEventListener("load", stage.fit);
  picture.addEventListener("error", () => send({ on: "failed", what: "file", detail: "the image could not be decoded" }));
  picture.src = sourceUrl(content.source);
  return {
    zoom: ({ to }) => stage.zoom(to),
    rotate: stage.rotate,
    checkerboard: ({ on }) => void stage.element.classList.toggle("checkerboard", on),
    copyImage() {
      try {
        send({ on: "picture", what: "image", base64: pictureOf(picture, picture.naturalWidth || stage.element.clientWidth, picture.naturalHeight || stage.element.clientHeight) });
      } catch (error) {
        send({ on: "failed", what: "image", detail: String(error) });
      }
    },
  };
}
