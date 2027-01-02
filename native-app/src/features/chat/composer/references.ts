// Quotes, sessions and pull requests that a message names. They stand at its start as the links that
// every Ferryx app reads; the message box shows them as tiles and keeps them out of the typed text.
const LINK = /^\[((?:\\.|[^\]\\])*)\]\(ferryx:\/\/(cite|chip)\/[^)\s]+\)\s*/;

export type NamedThing = { readonly link: string; readonly label: string; readonly quote: boolean };
export type Written = { readonly named: readonly NamedThing[]; readonly body: string };

export function split(draft: string): Written {
  const named: NamedThing[] = [];
  let body = draft;
  for (let match = LINK.exec(body); match; match = LINK.exec(body)) {
    named.push({ link: match[0].trimEnd(), label: (match[1] ?? "").replace(/\\(.)/g, "$1"), quote: match[2] === "cite" });
    body = body.slice(match[0].length);
  }
  return { named, body };
}

export const join = ({ named, body }: { readonly named: readonly Pick<NamedThing, "link">[]; readonly body: string }): string =>
  named.length === 0 ? body : `${named.map(({ link }) => link).join(" ")}\n${body}`;
