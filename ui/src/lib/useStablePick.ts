import { useCallback, useEffect, useRef, useState } from "react";

/**
 * The shown position in a list that changes under the reader. The pick follows its item when
 * others arrive or leave, so a press never lands on a different item than the one being read.
 * When the picked item itself leaves, the one that took its place is shown.
 */
export function useStablePick(ids: readonly string[]): readonly [number, (index: number) => void] {
  const [pick, setPick] = useState<{ readonly id: string | undefined; readonly at: number }>({ id: ids[0], at: 0 });
  const found = pick.id === undefined ? -1 : ids.indexOf(pick.id);
  const index = found >= 0 ? found : Math.max(0, Math.min(pick.at, ids.length - 1));
  const id = ids[index];
  useEffect(() => {
    setPick((previous) => (previous.id === id && previous.at === index ? previous : { id, at: index }));
  }, [id, index]);
  const idsRef = useRef(ids);
  idsRef.current = ids;
  const choose = useCallback((next: number) => setPick({ id: idsRef.current[next], at: next }), []);
  return [index, choose];
}
