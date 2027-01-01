import type { PageDocument } from "../protocol";
import { send, type View } from "./bridge";
import { h, sourceUrl } from "./dom";
import { pictureOf } from "./image";

/** iOS goes full screen only through the video element itself. */
type IosVideo = HTMLVideoElement & { webkitEnterFullscreen?: () => void };

const REASONS = ["", "aborted", "network", "decode", "format not supported"];

export function openMedia(content: Extract<PageDocument, { kind: "audio" | "video" }>, root: HTMLElement): View {
  const video = content.kind === "video";
  // Only the first bytes are read until playback starts, so a large file opens at once.
  const player = h(video ? "video" : "audio", { controls: "", preload: "metadata", playsinline: "", "aria-label": content.name });
  root.append(h("div", { class: video ? "media" : "media sound" }, player));
  player.addEventListener("error", () => send({ on: "failed", what: "file", detail: REASONS[player.error?.code ?? 0] ?? "" }));
  player.src = sourceUrl(content.source);
  const fail = (what: "frame" | "fullscreen") => (error: unknown) => send({ on: "failed", what, detail: String(error) });
  return {
    speed({ rate }) {
      player.defaultPlaybackRate = rate;
      player.playbackRate = rate;
    },
    loop: ({ on }) => void (player.loop = on),
    snapshot() {
      if (!(player instanceof HTMLVideoElement)) return;
      try {
        send({ on: "picture", what: "frame", base64: pictureOf(player, player.videoWidth, player.videoHeight) });
      } catch (error) {
        fail("frame")(error);
      }
    },
    fullscreen() {
      const target = player as IosVideo;
      if (document.fullscreenEnabled) target.requestFullscreen().catch(fail("fullscreen"));
      else if (target.webkitEnterFullscreen && target.readyState > 0) target.webkitEnterFullscreen();
      else fail("fullscreen")("the video has not loaded yet");
    },
  };
}
