import { useState } from "react";
import { Image, StyleSheet } from "react-native";

import { toBase64 } from "../files/reference";
import type { Frame } from "./reference";

/**
 * The newest frame. It is decoded in a picture of its own behind the visible one and comes to the
 * front when it is ready, because a picture that gets a new source is blank for a moment.
 */
export function PagePicture({ frame, onShown }: { frame: Frame | null; onShown: (frame: Frame) => void }) {
  const [front, setFront] = useState<Frame | null>(null);
  const pictures = frame && frame !== front ? [front, frame] : [front];
  return pictures.map((shown) => {
    if (!shown) return null;
    const { key, uri } = pictureOf(shown);
    return (
      <Image
        // A picture of its own for every frame: one that gets the same bytes again never says that it loaded.
        key={key}
        testID={`page-picture-${shown.seq}`}
        accessible={false}
        source={{ uri }}
        resizeMode="contain"
        fadeDuration={0}
        style={[StyleSheet.absoluteFill, { opacity: shown === front ? 1 : 0 }]}
        onLoad={() => {
          setFront(shown);
          onShown(shown);
        }}
        onError={() => onShown(shown)}
      />
    );
  });
}

type Picture = Readonly<{ key: string; uri: string }>;
const made = new WeakMap<Frame, Picture>();
let count = 0;

/** A stream opened again may count from the start, so stream and number alone do not tell two frames apart. */
function pictureOf(frame: Frame): Picture {
  const known = made.get(frame);
  if (known) return known;
  const { metadata, seq, format, imageBytes } = frame;
  const picture = { key: `${metadata.streamId}-${seq}-${(count += 1)}`, uri: `data:image/${format};base64,${toBase64(imageBytes)}` };
  made.set(frame, picture);
  return picture;
}
