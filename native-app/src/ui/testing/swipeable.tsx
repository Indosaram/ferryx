import { type ReactNode, type Ref, useEffect, useImperativeHandle, useRef, useState } from "react";
import type { SwipeableMethods } from "react-native-gesture-handler/ReanimatedSwipeable";

type Instance = { close: jest.Mock; reset: jest.Mock; open: () => void };
/** Every swipeable that was drawn, in order. */
export const instances: Instance[] = [];

type Props = { ref?: Ref<SwipeableMethods>; children?: ReactNode; onSwipeableWillOpen?: () => void };

/** Stands in for the swipeable of the gesture library: a test opens it by hand. */
export default function Swipeable({ ref, children, onSwipeableWillOpen }: Props) {
  const willOpen = useRef(onSwipeableWillOpen);
  useEffect(() => {
    willOpen.current = onSwipeableWillOpen;
  });
  const [instance] = useState<Instance>(() => ({ close: jest.fn(), reset: jest.fn(), open: () => willOpen.current?.() }));
  useEffect(() => void instances.push(instance), [instance]);
  useImperativeHandle(ref, () => ({ close: instance.close, reset: instance.reset, openLeft: jest.fn(), openRight: jest.fn() }), [instance]);
  return children;
}
