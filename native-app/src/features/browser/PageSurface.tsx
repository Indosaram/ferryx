import { useEffect, useRef, useState } from "react";
import { StyleSheet, View } from "react-native";
import { Gesture, GestureDetector } from "react-native-gesture-handler";
import Animated, { cancelAnimation, useAnimatedReaction, useAnimatedStyle, useSharedValue, withDecay } from "react-native-reanimated";
import { scheduleOnRN } from "react-native-worklets";

import { strings } from "../../strings";
import { useTheme } from "../../ui";
import { clampZoom, NO_ZOOM, pagePoint, type PagePoint, pan as panned, pictureIn, pinchedZoom, scrollDelta, type Size, type Zoom } from "./geometry";
import { PagePicture } from "./PagePicture";
import type { Frame } from "./reference";

const SLOP = 8;
const MARKER = 36;
const MARKER_MS = 600;
const say = strings.browser;

export type PageSurfaceProps = {
  frame: Frame | null;
  title: string;
  /** Changing it shows the whole page again. */
  fit: number;
  onZoomed: (zoomed: boolean) => void;
  onShown: (frame: Frame) => void;
  /** Null for a tap beside the page. */
  onTap: (at: PagePoint | null) => void;
  /** Before the first `onScroll` of a finger. */
  onScrollStart: () => void;
  onScroll: (at: PagePoint, way: { deltaX: number; deltaY: number }) => void;
};

/** The page of the computer under the fingers: tap to click, drag to scroll, pinch to zoom. */
export function PageSurface({ frame, title, fit, onZoomed, onShown, onTap, onScrollStart, onScroll }: PageSurfaceProps) {
  const { colors } = useTheme();
  const [size, setSize] = useState<Size>({ width: 0, height: 0 });
  const [marker, setMarker] = useState<{ x: number; y: number } | null>(null);
  const zoom = useSharedValue<Zoom>(NO_ZOOM);
  const pinchStart = useSharedValue({ zoom: NO_ZOOM, x: 0, y: 0 });
  const finger = useSharedValue({ x: 0, y: 0 });
  const flingX = useSharedValue(0);
  const flingY = useSharedValue(0);

  useEffect(() => {
    zoom.value = NO_ZOOM;
  }, [fit, zoom]);
  // The keyboard makes the surface smaller; the zoom stays, so the field being typed into stays in view.
  useEffect(() => {
    if (size.width > 0) zoom.value = clampZoom(zoom.value, size);
  }, [size, zoom]);
  useEffect(() => {
    if (!marker) return;
    const timer = setTimeout(() => setMarker(null), MARKER_MS);
    return () => clearTimeout(timer);
  }, [marker]);

  const latest = useRef({ frame, size, onTap, onScrollStart, onScroll, onZoomed });
  latest.current = { frame, size, onTap, onScrollStart, onScroll, onZoomed };
  const [{ tap: onTapRN, scroll: onScrollRN, scrollStart: onScrollStartRN, zoomed: onZoomedRN }] = useState(() => {
    const pictureNow = () => {
      const { frame: seen, size: area } = latest.current;
      if (!seen || area.width <= 0 || area.height <= 0) return null;
      const { imageWidth, imageHeight } = seen.metadata;
      return { seen, picture: pictureIn(area, { width: imageWidth, height: imageHeight }) };
    };
    return {
      tap(x: number, y: number, at: Zoom) {
        const now = pictureNow();
        if (!now) return;
        const point = pagePoint({ x, y }, at, now.picture);
        if (point) setMarker({ x: (x - at.x) / at.scale, y: (y - at.y) / at.scale });
        latest.current.onTap(point);
      },
      scroll(x: number, y: number, dx: number, dy: number, at: Zoom) {
        const now = pictureNow();
        if (!now) return;
        const point = pagePoint({ x, y }, at, now.picture) ?? { u: 0.5, v: 0.5 };
        latest.current.onScroll(point, scrollDelta({ x: dx, y: dy }, at, now.picture, now.seen));
      },
      scrollStart: () => latest.current.onScrollStart(),
      zoomed: (on: boolean) => latest.current.onZoomed(on),
    };
  });

  useAnimatedReaction(
    () => zoom.value.scale > 1,
    (on, before) => {
      if (on !== before) scheduleOnRN(onZoomedRN, on);
    },
  );
  /** Moves the zoomed view first, and scrolls the page by what is left of the way. */
  const travel = (dx: number, dy: number) => {
    "worklet";
    const { zoom: next, left } = panned(zoom.value, dx, dy, size);
    zoom.value = next;
    if (left.x !== 0 || left.y !== 0) scheduleOnRN(onScrollRN, finger.value.x, finger.value.y, left.x, left.y, next);
  };
  useAnimatedReaction(
    () => ({ x: flingX.value, y: flingY.value }),
    (now, before) => {
      // A new touch sets both back to zero, which is no movement.
      if (before && (now.x !== 0 || now.y !== 0)) travel(now.x - before.x, now.y - before.y);
    },
  );
  const halt = () => {
    "worklet";
    cancelAnimation(flingX);
    cancelAnimation(flingY);
    flingX.value = 0;
    flingY.value = 0;
  };

  const drag = Gesture.Pan()
    .withTestId("page-drag")
    .maxPointers(1)
    .minDistance(SLOP)
    .onBegin((event) => {
      halt();
      finger.value = { x: event.x, y: event.y };
    })
    .onStart(() => scheduleOnRN(onScrollStartRN))
    .onChange((event) => travel(event.changeX, event.changeY))
    .onEnd((event, success) => {
      if (!success) return;
      flingX.value = withDecay({ velocity: event.velocityX });
      flingY.value = withDecay({ velocity: event.velocityY });
    });
  const pinch = Gesture.Pinch()
    .withTestId("page-pinch")
    .onStart((event) => {
      halt();
      pinchStart.value = { zoom: zoom.value, x: event.focalX, y: event.focalY };
    })
    .onUpdate((event) => {
      const start = pinchStart.value;
      zoom.value = pinchedZoom(start.zoom, start, { x: event.focalX, y: event.focalY }, event.scale, size);
    });
  const tap = Gesture.Tap()
    .withTestId("page-tap")
    .maxDistance(SLOP)
    .onEnd((event, success) => {
      if (success) scheduleOnRN(onTapRN, event.x, event.y, zoom.value);
    });

  const moved = useAnimatedStyle(() => ({
    transformOrigin: "0 0",
    transform: [{ translateX: zoom.value.x }, { translateY: zoom.value.y }, { scale: zoom.value.scale }],
  }));
  const scrollBy = (share: number) => {
    onScrollStartRN();
    onScrollRN(size.width / 2, size.height / 2, 0, size.height * share, NO_ZOOM);
  };
  return (
    <GestureDetector gesture={Gesture.Simultaneous(pinch, drag, tap)}>
      <View
        testID="page-surface"
        collapsable={false}
        accessible
        accessibilityRole="image"
        accessibilityLabel={say.pageLabel(title)}
        accessibilityHint={say.pageHint}
        accessibilityActions={[
          { name: "scrollDown", label: say.scrollDown },
          { name: "scrollUp", label: say.scrollUp },
        ]}
        onAccessibilityAction={({ nativeEvent }) => scrollBy(nativeEvent.actionName === "scrollDown" ? -0.5 : 0.5)}
        onLayout={({ nativeEvent: { layout } }) => setSize({ width: layout.width, height: layout.height })}
        style={[styles.surface, { backgroundColor: colors.surface }]}
      >
        <Animated.View style={[StyleSheet.absoluteFill, moved]}>
          <PagePicture frame={frame} onShown={onShown} />
          {marker ? <View testID="tap-marker" style={[styles.marker, { left: marker.x - MARKER / 2, top: marker.y - MARKER / 2, borderColor: colors.primary }]} /> : null}
        </Animated.View>
      </View>
    </GestureDetector>
  );
}

const styles = StyleSheet.create({
  surface: { flex: 1, overflow: "hidden" },
  marker: { position: "absolute", width: MARKER, height: MARKER, borderRadius: MARKER / 2, borderWidth: 3 },
});
