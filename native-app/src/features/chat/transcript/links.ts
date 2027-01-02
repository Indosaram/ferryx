// Links an agent writes. Next to addresses they name files, often with the line after a colon.
import { linkTarget, type LinkTarget } from "../../files/links";

const LINE = /^(.+?):(\d+)(?::\d+)?$/;
/** `src/a.ts`, `a.ts` or `Makefile` in a folder; not `localhost` or an IP address with a port. */
const NAMES_A_FILE = /[\\/]|^(?![\d.]+$)[^:]+\.[a-z0-9]+$/i;
const WEB = /^(?:[a-z][a-z0-9+.-]+:\/\/|\/\/)/i;

export function chatLink(href: string): LinkTarget {
  const text = href.trim();
  const found = WEB.test(text) && !/^file:/i.test(text) ? null : LINE.exec(text);
  if (!found || !NAMES_A_FILE.test(found[1]!)) return linkTarget("", text);
  const target = linkTarget("", found[1]!);
  return target.kind === "file" ? { ...target, line: Number(found[2]) } : target;
}
