// How the terminal looks: as on the computer that runs it.
import { useEffect, useState } from "react";

import type { TerminalTheme } from "../../../modules/ferryx-terminal";
import type { Link } from "../../connection/link";
import { parseJson } from "./tap";

export type HostSettings = {
  readonly fontFamilies: string[];
  readonly fontSize: number;
  readonly optionAsMeta: boolean;
  readonly theme: TerminalTheme;
};

const SIZES = { smallest: 10, largest: 36, usual: 13 } as const;
const MARKS = { match: "#fbbf2466", currentMatch: "#fb923cb3" } as const;
/** As the desktop app draws a terminal that nobody configured. */
export const DEFAULT_SETTINGS: HostSettings = {
  fontFamilies: [],
  fontSize: SIZES.usual,
  optionAsMeta: false,
  theme: { background: "#282c34", foreground: "#ffffff", cursor: "#ffffff", selection: "#6b8fd680", ...MARKS },
};

export const clampSize = (size: number) => Math.min(SIZES.largest, Math.max(SIZES.smallest, size));

export function readSettings(body: string): HostSettings {
  const settings = parseJson(body) ?? {};
  const theme = (typeof settings.theme === "object" && settings.theme !== null ? settings.theme : {}) as Record<string, unknown>;
  const usual = DEFAULT_SETTINGS.theme;
  const color = (name: string, other: TerminalTheme["cursor"]) => {
    const value = theme[name];
    return typeof value === "string" && /^#([\da-f]{6}|[\da-f]{8})$/i.test(value) ? value : other;
  };
  const foreground = color("foreground", usual.foreground);
  return {
    fontFamilies: typeof settings.fontFamily === "string" ? settings.fontFamily.split(",").map((name) => name.trim().replace(/^["']|["']$/g, "")).filter(Boolean) : [],
    fontSize: typeof settings.fontSize === "number" && Number.isFinite(settings.fontSize) ? clampSize(settings.fontSize) : SIZES.usual,
    optionAsMeta: settings.macosOptionAsAlt === true,
    theme: {
      background: color("background", usual.background), foreground, cursor: color("cursor", foreground),
      selection: color("selectionBackground", usual.selection), ...MARKS,
    },
  };
}

/** What a computer said last, so that its next terminal does not start in other colors. */
const known = new WeakMap<Link, HostSettings>();

export function useHostSettings(link: Link): HostSettings {
  const [settings, setSettings] = useState(() => known.get(link) ?? DEFAULT_SETTINGS);
  useEffect(() => {
    let over = false;
    let asked: unknown = null;
    async function read() {
      const connection = link.connection();
      if (!connection || asked === connection) return;
      asked = connection;
      try {
        const { status, body } = await connection.fetch("/api/v1/terminal/preferences");
        if (status !== 200) return;
        const next = readSettings(new TextDecoder().decode(body));
        known.set(link, next);
        if (!over) setSettings(next);
      } catch (error) {
        // The next connection asks again; until then the terminal keeps the look it has.
        console.warn("The look of the terminal was not read", error);
      }
    }
    void read();
    const stop = link.subscribe(() => void read());
    return () => {
      over = true;
      stop();
    };
  }, [link]);
  return settings;
}
