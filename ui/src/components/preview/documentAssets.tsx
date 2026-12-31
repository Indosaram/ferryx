/**
 * Markdown images and links of an opened document. Plugs into a Markdown renderer through its
 * `components` and `urlTransform` props. Chat messages do not use this: there, remote content
 * loads only on a tap.
 */
import { ImageOff } from "lucide-react";
import { useEffect, useMemo, useRef, useState, type ReactNode } from "react";

import {
  classifyAssetReference,
  createAssetLoader,
  type AssetLoader,
  type ReadAsset,
} from "../../lib/previewAssets";
import { previewAnchorId } from "../../lib/previewMarkdown";
import { userFacingError } from "../../lib/userFacingError";
import { tr } from "../../mail/app/i18n/language";

/** Keeps references as written: every one is classified before it reaches the DOM. */
export function keepDocumentUrl(url: string): string {
  return classifyAssetReference(url).kind === "unsafe" ? "" : url;
}

/** One loader per `read` function; its requests stop and its Blob URLs are revoked on unmount. */
export function useAssetLoader(read: ReadAsset | null): AssetLoader | null {
  const [loader, setLoader] = useState<{ read: ReadAsset; loader: AssetLoader } | null>(null);
  useEffect(() => {
    if (!read) return;
    const next = createAssetLoader(read);
    setLoader({ read, loader: next });
    return () => next.dispose();
  }, [read]);
  return loader && loader.read === read ? loader.loader : null;
}

export function DocumentImage({
  src,
  alt,
  width,
  loader,
}: {
  readonly src: string;
  readonly alt: string;
  readonly width?: number | string;
  readonly loader: AssetLoader | null;
}) {
  const kind = classifyAssetReference(src).kind;
  const [state, setState] = useState<{ src: string; loader: AssetLoader | null; url?: string; failure?: string }>({ src, loader });
  const [visible, setVisible] = useState(() => typeof IntersectionObserver === "undefined");
  const placeholder = useRef<HTMLSpanElement | null>(null);
  // A replaced loader has revoked its URLs, so its results are never painted again.
  const current: typeof state = state.src === src && state.loader === loader ? state : { src, loader };

  useEffect(() => {
    const node = placeholder.current;
    if (visible || !node) return;
    const observer = new IntersectionObserver((entries) => {
      if (entries.some((entry) => entry.isIntersecting)) setVisible(true);
    });
    observer.observe(node);
    return () => observer.disconnect();
  }, [visible]);

  useEffect(() => {
    if (kind !== "local" || !loader || !visible) return;
    let alive = true;
    loader.url([src]).then(
      (url) => alive && setState({ src, loader, url }),
      (error: unknown) => alive && setState({ src, loader, failure: userFacingError(error) }),
    );
    return () => {
      alive = false;
    };
  }, [src, kind, loader, visible]);

  const direct = kind === "remote" || (kind === "inline" && src.startsWith("data:image/"));
  const url = direct ? src : current.url;
  if (url && !current.failure) {
    return (
      <img width={width}
        data-testid="document-image"
        src={url}
        alt={alt}
        loading="lazy"
        decoding="async"
        referrerPolicy="no-referrer"
        onError={() => setState({ src, loader, failure: tr("The image couldn't be loaded.", "이미지를 불러오지 못했습니다.") })}
        className="my-2 inline-block h-auto max-w-full"
      />
    );
  }
  const failure = current.failure ?? (kind === "local" || direct ? undefined : tr("Unsupported image address.", "지원하지 않는 이미지 주소입니다."));
  return (
    <span
      ref={placeholder}
      data-testid={failure ? "document-image-error" : "document-image-loading"}
      className="my-1 inline-flex items-center gap-1.5 rounded-md border border-dashed border-border px-2 py-1 text-[11px] text-muted-foreground"
    >
      <ImageOff aria-hidden className="size-3.5" />
      {failure ? `${tr("Image unavailable", "이미지를 표시할 수 없습니다")} (${failure})` : tr("Loading image", "이미지 불러오는 중")}
      {alt ? ` - ${alt}` : null}
    </span>
  );
}

export type DocumentLinkActions = {
  /** A link to another local file, as written in the document. */
  readonly onOpenDocument: (reference: string) => void;
  readonly onOpenExternal: (url: string) => void;
  readonly onFragment: (id: string) => void;
};

export function DocumentLink({
  href,
  children,
  onOpenDocument,
  onOpenExternal,
  onFragment,
}: DocumentLinkActions & { readonly href: string; readonly children?: ReactNode }) {
  const target = useMemo(() => classifyAssetReference(href), [href]);
  if (target.kind === "unsafe" || target.kind === "inline") return <span>{children}</span>;
  return (
    <a
      href={href}
      rel="noreferrer noopener"
      className="underline underline-offset-2"
      onClick={(event) => {
        event.preventDefault();
        if (target.kind === "fragment") onFragment(target.id);
        else if (target.kind === "remote") onOpenExternal(href);
        else onOpenDocument(href);
      }}
    >
      {children}
    </a>
  );
}

function textOf(node: ReactNode): string {
  if (typeof node === "string" || typeof node === "number") return String(node);
  if (Array.isArray(node)) return node.map(textOf).join("");
  if (typeof node === "object" && node !== null && "props" in node) {
    return textOf((node as { props: { children?: ReactNode } }).props.children);
  }
  return "";
}

const HEADING_CLASS = [
  "mt-4 mb-2 text-xl font-semibold",
  "mt-4 mb-2 text-lg font-semibold",
  "mt-3 mb-1.5 text-base font-semibold",
  "mt-3 mb-1.5 text-sm font-semibold",
  "mt-2 mb-1 text-xs font-semibold",
  "mt-2 mb-1 text-xs font-semibold",
];

/** Headings carry the anchor id that the table of contents and `#heading` links scroll to. */
export function documentHeadings(slugByLine: ReadonlyMap<number, string>) {
  const heading = (level: 1 | 2 | 3 | 4 | 5 | 6) =>
    function Heading({ children, node }: { children?: ReactNode; node?: { position?: { start: { line: number } } } }) {
      const Tag = `h${level}` as const;
      return (
        <Tag id={slugByLine.get(node?.position?.start.line ?? -1) ?? previewAnchorId(textOf(children))} className={HEADING_CLASS[level - 1]}>
          {children}
        </Tag>
      );
    };
  return { h1: heading(1), h2: heading(2), h3: heading(3), h4: heading(4), h5: heading(5), h6: heading(6) };
}

export function scrollToAnchor(host: HTMLElement | null, id: string): void {
  if (!host || !id) return;
  const anchor = Array.from(host.querySelectorAll("[id]")).find((node) => node.id === id);
  anchor?.scrollIntoView({ block: "start" });
}
