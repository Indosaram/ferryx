import { useEffect, useRef, useState, type ReactNode } from "react";
import Markdown, { type Components } from "react-markdown";
import remarkGfm from "remark-gfm";
import { BookOpen, FileText, Loader2, RefreshCw, X } from "lucide-react";

import { browserErrorText, isRawBrowserErrorCode, logBrowserError } from "../../lib/browserErrorText";
import { extractBrowserErrorCode, focusAppWebview } from "../../lib/browserTauri";
import { readBrowserArticle, readerLinkUrl, readerViewFromRead, type BrowserReaderView as ReaderView } from "../../lib/browserReader";
import { errorDetail, userFacingError, type PlainError } from "../../lib/userFacingError";
import { tr } from "../../mail/app/i18n/language";
import { ErrorNote } from "../ui/ErrorNote";

type ReaderState =
  | { readonly phase: "loading" }
  | { readonly phase: "ready"; readonly view: ReaderView }
  | { readonly phase: "failed"; readonly code: string; readonly error: PlainError };

interface BrowserReaderViewProps {
  browserId: string;
  /** The page being read; a new page reads again. */
  pageUrl: string;
  privateTab?: boolean;
  onClose: () => void;
  onOpenLink: (url: string) => void;
}

const SECONDARY_BUTTON =
  "inline-flex items-center gap-1.5 rounded border border-border px-3 py-1.5 text-xs text-foreground hover:bg-accent focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring";

/** The reader overlay: the distilled article in the active theme's tokens, over the hidden page. */
export function BrowserReaderView({ browserId, pageUrl, privateTab = false, onClose, onOpenLink }: BrowserReaderViewProps) {
  const [state, setState] = useState<ReaderState>({ phase: "loading" });
  const [attempt, setAttempt] = useState(0);
  const rootRef = useRef<HTMLElement>(null);

  useEffect(() => {
    let disposed = false;
    setState({ phase: "loading" });
    readBrowserArticle(browserId)
      .then((read) => {
        if (!disposed) setState({ phase: "ready", view: readerViewFromRead(read) });
      })
      .catch((error: unknown) => {
        if (!disposed) {
          logBrowserError("reader-view", error, { privateTab });
          const code = extractBrowserErrorCode(error);
          const text = isRawBrowserErrorCode(code)
            ? browserErrorText(code)
            : userFacingError(error, { lead: tr("Couldn't read this page.", "이 페이지를 읽지 못했습니다.") });
          setState({ phase: "failed", code, error: { text, detail: errorDetail(error) } });
        }
      });
    return () => {
      disposed = true;
    };
  }, [browserId, pageUrl, attempt, privateTab]);

  useEffect(() => {
    // Opened by Mod+Alt+R from a focused page, the page view (a Chromium engine window or a child
    // webview) keeps OS keyboard focus while hidden under the reader, so neither the same chord
    // nor Esc would reach Ferryx to close it. The app webview takes the keyboard back first, then
    // the reader is focused, and focused again once the native focus moved (also when it failed).
    let cancelled = false;
    const focusReader = () => rootRef.current?.focus({ preventScroll: true });
    const nativeFocus = focusAppWebview();
    focusReader();
    void nativeFocus
      .catch(() => undefined)
      .then(() => {
        if (!cancelled) focusReader();
      });
    return () => {
      cancelled = true;
    };
  }, []);

  return (
    <section
      ref={rootRef}
      tabIndex={-1}
      aria-label="Reader view"
      data-testid="browser-reader"
      data-reader-state={state.phase === "ready" ? state.view.kind : state.phase}
      onKeyDown={(event) => {
        if (event.key !== "Escape") return;
        event.preventDefault();
        onClose();
      }}
      className="absolute inset-0 z-20 overflow-y-auto bg-background text-foreground outline-none [scrollbar-color:var(--border)_transparent] selection:bg-primary/25"
    >
      <div className="sticky top-0 z-10 flex items-center justify-between bg-background/95 px-4 py-2">
        <span className="flex items-center gap-1.5 text-[11px] text-muted-foreground">
          <BookOpen className="size-3.5" aria-hidden="true" />
          Reader view
        </span>
        <button
          type="button"
          onClick={onClose}
          aria-label="Close reader view"
          title="Close reader view (Esc)"
          className="inline-flex size-7 items-center justify-center rounded text-muted-foreground hover:bg-accent hover:text-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring"
        >
          <X className="size-3.5" />
        </button>
      </div>
      {state.phase === "loading" ? (
        <div role="status" aria-busy="true" className="flex items-center justify-center gap-2 py-24 text-xs text-muted-foreground">
          <Loader2 className="size-4 animate-spin motion-reduce:animate-none" aria-hidden="true" />
          Preparing reader view
        </div>
      ) : state.phase === "failed" ? (
        <ReaderNotice
          title={tr("Reader view could not read this page", "읽기 모드에서 이 페이지를 읽지 못했습니다")}
          detail={state.error}
          code={state.code}
        >
          <button type="button" onClick={() => setAttempt((current) => current + 1)} className={SECONDARY_BUTTON}>
            <RefreshCw className="size-3.5" /> {tr("Try again", "다시 시도")}
          </button>
          <button type="button" onClick={onClose} className={SECONDARY_BUTTON}>{tr("Back to page", "페이지로 돌아가기")}</button>
        </ReaderNotice>
      ) : state.view.kind === "article" ? (
        <ReaderArticle view={state.view} pageUrl={pageUrl} onOpenLink={onOpenLink} />
      ) : (
        <NoReadableContent view={state.view} onClose={onClose} />
      )}
    </section>
  );
}

function ReaderArticle({
  view,
  pageUrl,
  onOpenLink,
}: {
  view: Extract<ReaderView, { kind: "article" }>;
  pageUrl: string;
  onOpenLink: (url: string) => void;
}) {
  const components: Components = {
    a: ({ href, children }) => {
      const target = readerLinkUrl(href, pageUrl);
      if (!target) return <span>{children}</span>;
      return (
        <a
          href={target}
          onClick={(event) => {
            event.preventDefault();
            onOpenLink(target);
          }}
          className="text-primary underline decoration-primary/40 underline-offset-[3px] hover:decoration-primary"
        >
          {children}
        </a>
      );
    },
    // Images are not part of the distilled text; their alt text stands in so nothing is fetched.
    img: ({ alt }) => (alt ? <span className="text-muted-foreground">{alt}</span> : null),
  };
  return (
    <article className="mx-auto max-w-[68ch] px-6 pb-24 pt-6" data-testid="browser-reader-article">
      <header className="mb-10">
        <h1 className="text-balance text-[2rem] font-semibold leading-[1.15] tracking-[-0.02em]">{view.title}</h1>
        {view.byline ? <p className="mt-3 text-sm text-muted-foreground" data-testid="browser-reader-byline">{view.byline}</p> : null}
      </header>
      <div
        className={[
          "text-[17px] leading-[1.7] [font-variant-numeric:tabular-nums]",
          "[&_p]:mb-5 [&_h2]:mb-3 [&_h2]:mt-12 [&_h2]:text-[1.4rem] [&_h2]:font-semibold [&_h2]:leading-snug",
          "[&_h3]:mb-2 [&_h3]:mt-9 [&_h3]:text-[1.15rem] [&_h3]:font-semibold",
          "[&_h4]:mb-2 [&_h4]:mt-7 [&_h4]:font-semibold",
          "[&_ul]:mb-5 [&_ul]:list-disc [&_ul]:pl-6 [&_ol]:mb-5 [&_ol]:list-decimal [&_ol]:pl-6 [&_li]:mb-1.5 [&_li_ul]:mb-0 [&_li_ol]:mb-0",
          "[&_blockquote]:mb-5 [&_blockquote]:border-l [&_blockquote]:border-border [&_blockquote]:pl-4 [&_blockquote]:text-muted-foreground",
          "[&_pre]:mb-5 [&_pre]:overflow-x-auto [&_pre]:rounded-md [&_pre]:bg-muted [&_pre]:p-4 [&_pre]:text-[13px] [&_pre]:leading-relaxed",
          "[&_code]:font-mono [&_:not(pre)>code]:rounded [&_:not(pre)>code]:bg-muted [&_:not(pre)>code]:px-1 [&_:not(pre)>code]:text-[0.9em]",
          "[&_table]:mb-5 [&_table]:w-full [&_table]:border-collapse [&_table]:text-sm [&_th]:border-b [&_th]:border-border [&_th]:py-1.5 [&_th]:pr-3 [&_th]:text-left [&_th]:font-semibold [&_td]:border-b [&_td]:border-border [&_td]:py-1.5 [&_td]:pr-3",
          "[&_hr]:my-10 [&_hr]:border-border",
        ].join(" ")}
      >
        <Markdown remarkPlugins={[remarkGfm]} skipHtml components={components}>
          {view.body}
        </Markdown>
      </div>
      {view.truncated ? (
        <p className="mt-10 border-t border-border pt-4 text-xs text-muted-foreground" data-testid="browser-reader-truncated">
          This article is longer than reader view shows. The rest is on the page.
        </p>
      ) : null}
    </article>
  );
}

function NoReadableContent({ view, onClose }: { view: Extract<ReaderView, { kind: "no-readable-content" }>; onClose: () => void }) {
  const [showText, setShowText] = useState(false);
  return (
    <ReaderNotice
      title="No readable article on this page"
      detail="Reader view works on pages with a main article, like posts and documentation."
      testId="browser-reader-empty"
    >
      {view.pageText && !showText ? (
        <button type="button" onClick={() => setShowText(true)} className={SECONDARY_BUTTON}>
          <FileText className="size-3.5" /> Show page text
        </button>
      ) : null}
      <button type="button" onClick={onClose} className={SECONDARY_BUTTON}>Back to page</button>
      {showText && view.pageText ? (
        <pre className="mt-6 w-full whitespace-pre-wrap text-left font-sans text-sm leading-relaxed text-foreground" data-testid="browser-reader-page-text">
          {view.pageText}
        </pre>
      ) : null}
    </ReaderNotice>
  );
}

function ReaderNotice({
  title,
  detail,
  code,
  testId,
  children,
}: {
  title: string;
  detail: PlainError | string;
  code?: string;
  testId?: string;
  children: ReactNode;
}) {
  return (
    <div
      data-testid={testId ?? "browser-reader-error"}
      data-error-code={code}
      className="mx-auto flex max-w-[68ch] flex-col items-center px-6 py-20 text-center"
    >
      <h2 className="text-base font-semibold">{title}</h2>
      {typeof detail === "string" ? (
        <p className="mt-2 text-sm text-muted-foreground">{detail}</p>
      ) : (
        <ErrorNote error={detail} className="mt-2 text-sm text-muted-foreground" />
      )}
      <div className="mt-6 flex w-full flex-wrap items-center justify-center gap-2">{children}</div>
    </div>
  );
}
