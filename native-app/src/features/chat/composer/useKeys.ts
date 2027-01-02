import { useIsFocused } from "@react-navigation/native";
import { useEffect, useRef } from "react";

import { type KeyPress, onKey } from "../../../../modules/ferryx-composer";

/** The keys of a real keyboard, while this screen is in front. */
export function useKeys(onPress: (press: KeyPress) => void): void {
  const inFront = useIsFocused();
  const latest = useRef(onPress);
  latest.current = onPress;
  useEffect(() => (inFront ? onKey((press) => latest.current(press)) : undefined), [inFront]);
}
