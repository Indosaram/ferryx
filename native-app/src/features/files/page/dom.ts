type Child = Node | string | null;

/** Builds an element. Text only ever becomes a text node, so no file can add markup of its own. */
export function h<Tag extends keyof HTMLElementTagNameMap>(tag: Tag, attributes: Record<string, string> = {}, ...children: Child[]): HTMLElementTagNameMap[Tag] {
  const element = document.createElement(tag);
  for (const [name, value] of Object.entries(attributes)) element.setAttribute(name, value);
  for (const child of children) if (child !== null) element.append(child);
  return element;
}

export const button = (label: string, className: string, onPress: () => void, ...children: Child[]): HTMLButtonElement => {
  const element = h("button", { type: "button", class: className, "aria-label": label }, ...children);
  element.addEventListener("click", onPress);
  return element;
};

export function sourceUrl(source: { url: string } | { base64: string; mediaType: string }): string {
  return "url" in source ? source.url : `data:${source.mediaType};base64,${source.base64}`;
}
