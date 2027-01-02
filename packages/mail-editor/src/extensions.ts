import Image from "@tiptap/extension-image";
import Link from "@tiptap/extension-link";
import StarterKit from "@tiptap/starter-kit";

import { mahoComposeMarkers } from "./markers";

/** What a mail body may hold. Every editor of Ferryx uses these, so that a draft opens anywhere as it was. */
export const mailExtensions = (linkClass = "") => [
  StarterKit,
  Link.configure({ openOnClick: false, HTMLAttributes: linkClass ? { class: linkClass } : {} }),
  Image.configure({ inline: true, allowBase64: true }),
  ...mahoComposeMarkers,
];
