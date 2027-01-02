import { Platform, type TextStyle } from "react-native";

const ios = Platform.OS === "ios";

export const space = { xs: 4, s: 8, m: 12, l: 16, xl: 24, xxl: 32 } as const;
export const radius = { control: 12, card: 20 } as const;
/** Smallest hit area: 44 pt on iOS, 48 dp on Android. */
export const TOUCH = ios ? 44 : 48;
/** Reading width on tablets; lists and forms stay centered in wider windows. */
export const CONTENT_WIDTH = 680;
/** From this width on a list stays beside what it opens: tablets, also in portrait, and no phone in landscape. */
export const WIDE = 744;
export const SIDEBAR_WIDTH = 340;
/** Text this much larger than normal puts side-by-side content on separate lines. */
export const LARGE_TEXT = 1.35;

export const mono = ios ? "Menlo" : "monospace";

type TypeStyle = Pick<TextStyle, "fontSize" | "lineHeight" | "fontWeight" | "fontFamily" | "letterSpacing">;

/** The system typeface in the platform's own body size: 17 on iOS, 16 on Android. */
export const type = {
  largeTitle: { fontSize: 30, lineHeight: 38, fontWeight: "700", letterSpacing: -0.4 },
  title: { fontSize: 22, lineHeight: 30, fontWeight: "600", letterSpacing: -0.2 },
  headline: { fontSize: ios ? 17 : 16, lineHeight: 24, fontWeight: "600" },
  body: { fontSize: ios ? 17 : 16, lineHeight: 25, fontWeight: "400" },
  secondary: { fontSize: ios ? 15 : 14, lineHeight: 21, fontWeight: "400" },
  caption: { fontSize: 13, lineHeight: 18, fontWeight: "400" },
  mono: { fontSize: 13, lineHeight: 19, fontWeight: "400", fontFamily: mono },
} as const satisfies Record<string, TypeStyle>;
export type TypeName = keyof typeof type;
