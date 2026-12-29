/**
 * Browsers and chat apps put the copied image's address beside the image, so a lone URL next to
 * image data is the image's locator rather than text the user meant to paste.
 */
function isImageLocatorText(text: string): boolean {
  const trimmed = text.trim();
  return trimmed.length > 0 && !/\s/.test(trimmed) && /^(https?:\/\/|file:\/\/|data:image\/)/i.test(trimmed);
}

/** The text a DOM paste should insert; empty when the clipboard is really an image. */
export function clipboardTextToPaste(data: DataTransfer | null | undefined): string {
  const text = data?.getData("text/plain") || data?.getData("text") || "";
  if (!text) return "";
  const hasImage = Array.from(data?.items ?? []).some(
    (item) => item.kind === "file" && item.type.startsWith("image/"),
  );
  return hasImage && isImageLocatorText(text) ? "" : text;
}
