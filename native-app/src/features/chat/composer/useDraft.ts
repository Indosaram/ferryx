import { useCallback, useEffect, useMemo, useRef, useState } from "react";

import type { ReferenceTargetRef } from "../transcript/contract";
import { join, type NamedThing, split } from "./references";
import type { Stores } from "./stores";

type Range = { readonly start: number; readonly end: number };

/** The unsent text of one chat and where the cursor is in it. */
export function useDraft(place: ReferenceTargetRef, stores: Stores) {
  const draft = stores.drafts.read(place).text;
  const { named, body } = useMemo(() => split(draft), [draft]);
  /** Set only to move the cursor; the field keeps its own otherwise, which a Korean keyboard needs. */
  const [move, setMove] = useState<Range | undefined>(undefined);
  const [caret, setCaret] = useState(0);
  const at = useRef(0);
  const now = useCallback(() => split(stores.drafts.read(place).text), [stores, place]);
  useEffect(() => {
    at.current = body.length;
    setCaret(body.length);
    setMove(undefined);
    // Only when another chat is shown.
  }, [place]);

  return useMemo(() => {
    const to = (position: number) => {
      at.current = position;
      setCaret(position);
      setMove({ start: position, end: position });
    };
    return {
      draft,
      named,
      body,
      caret,
      move,
      onSelection(range: Range) {
        at.current = range.start;
        setCaret(range.start);
        setMove(undefined);
      },
      bodyNow: () => now().body,
      caretNow: () => Math.min(at.current, now().body.length),
      type(text: string) {
        // The field does not tell of a cursor that was already there.
        setMove(undefined);
        stores.drafts.set(place, join({ named: now().named, body: text }));
      },
      /** A change that the person did not type. */
      replace(text: string, position = text.length) {
        stores.drafts.set(place, join({ named: now().named, body: text }));
        to(position);
      },
      insert(text: string) {
        const current = now().body;
        const start = Math.min(at.current, current.length);
        const gap = start > 0 && !/\s$/.test(current.slice(0, start)) ? " " : "";
        stores.drafts.set(place, join({ named: now().named, body: current.slice(0, start) + gap + text + current.slice(start) }));
        to(start + gap.length + text.length);
      },
      name(link: string) {
        const current = now();
        if (!current.named.some((thing) => thing.link === link)) stores.drafts.set(place, join({ named: [...current.named, { link }], body: current.body }));
      },
      unname(thing: NamedThing) {
        const current = now();
        stores.drafts.set(place, join({ named: current.named.filter(({ link }) => link !== thing.link), body: current.body }));
      },
    };
  }, [draft, named, body, caret, move, now, stores, place]);
}
