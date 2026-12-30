/**
 * The one Markdown renderer for the desktop app and the phone web build: chat, file preview,
 * notebooks and release notes. Raw HTML is never enabled; it is shown as text (except `<br>`).
 */
import { memo, useEffect, useMemo, useState } from "react";
import ReactMarkdown, { defaultUrlTransform, type Components, type UrlTransform } from "react-markdown";
import remarkGfm from "remark-gfm";
import type { PluggableList } from "unified";

import { remarkLiteralHtml } from "../../lib/previewMarkdown";
import { usePaneChatPreferences } from "../../lib/usePaneChatPreferences";
import type * as ChatMathModule from "../../remote/chat/chatMath";
import { CHAT_MARKDOWN_COMPONENTS, chatMarkdownUrlTransform } from "./chatComponents";
import { DOCUMENT_MARKDOWN_COMPONENTS } from "./documentComponents";
import { markdownTextHasMath, remarkCjkStrong, remarkStrictDollars } from "./remarkSyntax";

// Only "~~text~~" strikes: a lone "~" is a range or a home path ("24~38", "~/notes").
const REMARK_PLUGINS: PluggableList = [[remarkGfm, { singleTilde: false }], remarkCjkStrong, remarkLiteralHtml];
const NO_PLUGINS: PluggableList = [];
// Belt and braces: raw HTML is already literalized before these could be produced.
const DISALLOWED_ELEMENTS = ["script", "iframe", "object", "embed", "form", "style", "link", "meta", "audio", "video"];

type MathPlugins = { remark: PluggableList; rehype: PluggableList };

let mathPlugins: MathPlugins | undefined;
let mathLoad: Promise<typeof ChatMathModule> | undefined;

function toMathPlugins(loaded: typeof ChatMathModule): MathPlugins {
  return (mathPlugins ??= {
    remark: [...REMARK_PLUGINS, loaded.remarkMath, remarkStrictDollars],
    rehype: loaded.chatMathRehypePlugins,
  });
}

export const MarkdownDocument = memo(function MarkdownDocument({
  text,
  variant = "document",
  renderMath,
  components,
  urlTransform,
  className,
}: {
  text: string;
  variant?: "document" | "chat";
  /** Overrides the user's math preference. */
  renderMath?: boolean;
  components?: Partial<Components>;
  urlTransform?: UrlTransform;
  className?: string;
}) {
  const preference = usePaneChatPreferences().renderMath;
  const enabled = (renderMath ?? preference) && markdownTextHasMath(text);
  const [math, setMath] = useState<MathPlugins | undefined>(mathPlugins);
  const [loadError, setLoadError] = useState(false);
  useEffect(() => {
    if (!enabled || math) return;
    let active = true;
    mathLoad ??= import("../../remote/chat/chatMath");
    void mathLoad.then((loaded) => {
      const plugins = toMathPlugins(loaded);
      if (active) setMath(plugins);
    }, () => {
      if (active) setLoadError(true);
    });
    return () => { active = false; };
  }, [enabled, math]);

  const base: Components = variant === "chat" ? CHAT_MARKDOWN_COMPONENTS : DOCUMENT_MARKDOWN_COMPONENTS;
  const merged = useMemo(() => (components ? { ...base, ...components } : base), [base, components]);
  const active = enabled ? math : undefined;

  const markdown = (
    <>
      {loadError && <span role="status">Math renderer unavailable; showing source.</span>}
      <ReactMarkdown
        remarkPlugins={active ? active.remark : REMARK_PLUGINS}
        rehypePlugins={active ? active.rehype : NO_PLUGINS}
        components={merged}
        urlTransform={urlTransform ?? (variant === "chat" ? chatMarkdownUrlTransform : defaultUrlTransform)}
        disallowedElements={DISALLOWED_ELEMENTS}
        unwrapDisallowed
      >
        {text}
      </ReactMarkdown>
    </>
  );
  return className ? <div className={className}>{markdown}</div> : markdown;
});
