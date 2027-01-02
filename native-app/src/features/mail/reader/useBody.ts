import { useEffect, useMemo, useState } from "react";
import { Platform, useWindowDimensions } from "react-native";

import { askOffline } from "../../../../modules/ferryx-mail-webview";
import type { BodyRequest, PreparedBody } from "../../../../../packages/mail-html/src/request";
import { useTheme } from "../../../ui";
import { useReading } from "./settings";

export type Body = { state: "preparing" } | { state: "failed" } | { state: "ready"; page: PreparedBody };

const PREPARING: Body = { state: "preparing" };

/** Turns the HTML of a message into a safe page. Nothing of it is shown before that, and nothing of another message ever. */
export function useBody(html: string | null, { dark, pictures, translation }: { dark: boolean; pictures: boolean; translation: readonly string[] | undefined }): Body {
  const { blockImages, blockTrackers, fontFamily, fontSize } = useReading();
  const { colors } = useTheme();
  const { fontScale } = useWindowDimensions();
  // Android's web view enlarges text with the system by itself.
  const size = Platform.OS === "ios" ? Math.round(fontSize * fontScale) : fontSize;
  const request = useMemo<BodyRequest | null>(
    () =>
      html === null
        ? null
        : { kind: "body", html, blockImages: blockImages && !pictures, blockTrackers, translation, isDark: dark, fontFamily, fontSize: size, background: colors.screen },
    [html, blockImages, pictures, blockTrackers, translation, dark, fontFamily, size, colors.screen],
  );
  const [done, setDone] = useState<{ request: BodyRequest; body: Body } | null>(null);

  useEffect(() => {
    if (!request) return;
    let current = true;
    askOffline(request).then(
      (page) => current && setDone({ request, body: { state: "ready", page } }),
      () => current && setDone({ request, body: { state: "failed" } }),
    );
    return () => {
      current = false;
    };
  }, [request]);

  // Other colors or pictures of the same text: what is on screen stays until the new page is there.
  return done && request && done.request.html === request.html && done.request.translation === request.translation ? done.body : PREPARING;
}
