import { Fragment } from "react";
import { Text } from "react-native";

import { useTheme } from "../../../../ui";
import { useChatLook } from "../context";

/** Where `find` is in the text: pairs of start and end. */
export function matchesIn(text: string, find: string): readonly (readonly [number, number])[] {
  if (!find) return [];
  const lower = text.toLowerCase();
  // Some letters change their length with their case; positions in them would be wrong.
  if (lower.length !== text.length) return [];
  const found: [number, number][] = [];
  for (let at = lower.indexOf(find); at >= 0; at = lower.indexOf(find, at + find.length)) found.push([at, at + find.length]);
  return found;
}

/** Plain text in which the search shows its matches. Goes inside a Text. */
export function Marked({ children: text }: { children: string }) {
  const { find } = useChatLook();
  const { colors } = useTheme();
  const found = matchesIn(text, find);
  if (found.length === 0) return text;
  return (
    <>
      {found.map(([start, end], index) => (
        <Fragment key={start}>
          {text.slice(found[index - 1]?.[1] ?? 0, start)}
          <Text style={{ backgroundColor: colors.warning, color: colors.screen }}>{text.slice(start, end)}</Text>
        </Fragment>
      ))}
      {text.slice(found.at(-1)![1])}
    </>
  );
}
