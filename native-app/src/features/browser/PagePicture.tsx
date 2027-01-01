import { useEffect, useRef, useState } from "react";
import { Image, StyleSheet } from "react-native";

import { toBase64 } from "../files/reference";
import type { Frame } from "./reference";

/**
 * The newest frame. It is decoded in a second picture behind the visible one and comes to the
 * front when it is ready, because a picture that gets a new source is blank for a moment.
 */
export function PagePicture({ frame, onShown }: { frame: Frame | null; onShown: (frame: Frame) => void }) {
  const [slots, setSlots] = useState<readonly [Frame | null, Frame | null]>([null, null]);
  const [front, setFront] = useState<0 | 1>(0);
  const facing = useRef(front);
  facing.current = front;
  useEffect(() => {
    if (!frame) return;
    const behind = facing.current === 0 ? 1 : 0;
    setSlots(([first, second]) => (behind === 0 ? [frame, second] : [first, frame]));
  }, [frame]);

  const picture = (slot: 0 | 1) => {
    const shown = slots[slot];
    if (!shown) return null;
    const settle = () => onShown(shown);
    return (
      <Image
        key={slot}
        testID={`page-picture-${slot}`}
        accessible={false}
        source={{ uri: `data:image/${shown.format};base64,${encoded(shown)}` }}
        resizeMode="contain"
        fadeDuration={0}
        style={[StyleSheet.absoluteFill, { opacity: front === slot ? 1 : 0 }]}
        onLoad={() => {
          setFront(slot);
          settle();
        }}
        onError={settle}
      />
    );
  };
  return (
    <>
      {picture(0)}
      {picture(1)}
    </>
  );
}

const texts = new WeakMap<Frame, string>();
function encoded(frame: Frame): string {
  const text = texts.get(frame) ?? toBase64(frame.imageBytes);
  texts.set(frame, text);
  return text;
}
