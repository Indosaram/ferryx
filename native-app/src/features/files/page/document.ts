// Entry of the page that shows every kind of file but PDF.
import { start } from "./bridge";
import { openCsv } from "./csv";
import { prepareHtml } from "./html";
import { openImage } from "./image";
import { closeLightbox } from "./lightbox";
import { openMarkdown } from "./markdown";
import { openMedia } from "./media";
import { openNotebook } from "./notebook";
import { openText } from "./text";

start((content, root) => {
  const closeOverlay = closeLightbox;
  switch (content.kind) {
    case "text":
      return openText(content, root);
    case "markdown":
      return { ...openMarkdown(content.text, root), closeOverlay };
    case "html":
      return prepareHtml(content.text);
    case "csv":
      return openCsv(content, root);
    case "notebook":
      return { ...openNotebook(content.text, root), closeOverlay };
    case "image":
      return openImage(content, root);
    case "audio":
    case "video":
      return openMedia(content, root);
    case "pdf":
      throw new Error("a PDF has a page of its own");
  }
});
