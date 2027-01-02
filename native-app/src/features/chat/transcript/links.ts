// Links an agent writes name files too, often with the line after a colon.

const LINE = /^(.+?):(\d+)(?::\d+)?$/;
/** `src/a.ts`, `a.ts` or `Makefile` in a folder; not `localhost` or an IP address with a port. */
const NAMES_A_FILE = /[\\/]|^(?![\d.]+$)[^:]+\.[a-z0-9]+$/i;
const WEB = /^(?!file:)[a-z][a-z0-9+.-]+:\/\/|^\/\//i;

/** The same link as documents write it: `src/a.ts#L12` for `src/a.ts:12:5`. */
export function documentLink(href: string): string {
  const text = href.trim();
  const found = WEB.test(text) ? null : LINE.exec(text);
  return found && NAMES_A_FILE.test(found[1]!) ? `${found[1]}#L${found[2]}` : text;
}
