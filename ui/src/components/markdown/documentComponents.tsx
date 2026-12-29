/** The document-variant vocabulary of the shared Markdown renderer. */
import type { Components } from "react-markdown";

import { cn } from "../../lib/cn";
import { handleExternalLinkClick } from "../../lib/externalLinks";
import { HighlightedCodeLines } from "../../remote/chat/messages/codeHighlight";
import { isExternalLinkHref } from "../../remote/chat/messages/markdownLinks";
import { MermaidCodeBlock } from "../../remote/chat/messages/mermaidBlock";
import { ChatMarkdownImage } from "./chatComponents";
import { TaskCheckbox, TaskListItem } from "./taskList";

export const HEADING_CLASS: Record<number, string> = {
  1: "mt-4 mb-2 text-[20px] font-semibold",
  2: "mt-4 mb-2 text-[17px] font-semibold",
  3: "mt-3 mb-1.5 text-[15px] font-semibold",
  4: "mt-3 mb-1.5 text-[13px] font-semibold",
  5: "mt-2 mb-1 text-[12px] font-semibold uppercase tracking-wide text-muted-foreground",
  6: "mt-2 mb-1 text-[11px] font-semibold uppercase tracking-wide text-muted-foreground",
};

function DocumentCodeBlock({ code, language, className }: { code: string; language: string; className?: string }) {
  return (
    <pre className="my-3 overflow-x-auto rounded-md bg-muted p-3 font-mono text-[12px] leading-5 text-foreground">
      <code className={cn("font-mono text-[12px]", className)}>
        <HighlightedCodeLines code={code} fenceLanguage={language} />
      </code>
    </pre>
  );
}

export const DOCUMENT_MARKDOWN_COMPONENTS: Components = {
  pre: ({ children }) => <>{children}</>,
  code: ({ className, children }) => {
    const text = String(children);
    const language = /(?:^|\s)language-([^\s]+)/.exec(className ?? "")?.[1] ?? "";
    // A fenced or indented block keeps its trailing newline; an inline span never has one.
    if (!language && !text.includes("\n")) {
      return <code className="break-words rounded-sm bg-muted px-1 py-0.5 font-mono text-[12px]">{children}</code>;
    }
    const code = text.replace(/\n$/, "");
    const block = <DocumentCodeBlock code={code} language={language} className={className} />;
    return language === "mermaid" ? <MermaidCodeBlock code={code} fallback={block} /> : block;
  },
  input: ({ checked }) => <TaskCheckbox checked={checked} />,
  li: ({ className, children }) => <TaskListItem className={className}>{children}</TaskListItem>,
  a: ({ href, children }) =>
    typeof href === "string" && isExternalLinkHref(href) ? (
      <a
        href={href}
        target="_blank"
        rel="noopener noreferrer"
        onClick={handleExternalLinkClick}
        className="underline underline-offset-2"
      >
        {children}
      </a>
    ) : (
      <span>{children}</span>
    ),
  img: ({ src, alt }) => <ChatMarkdownImage src={typeof src === "string" ? src : undefined} alt={alt} />,
  h1: ({ children }) => <h1 className={HEADING_CLASS[1]}>{children}</h1>,
  h2: ({ children }) => <h2 className={HEADING_CLASS[2]}>{children}</h2>,
  h3: ({ children }) => <h3 className={HEADING_CLASS[3]}>{children}</h3>,
  h4: ({ children }) => <h4 className={HEADING_CLASS[4]}>{children}</h4>,
  h5: ({ children }) => <h5 className={HEADING_CLASS[5]}>{children}</h5>,
  h6: ({ children }) => <h6 className={HEADING_CLASS[6]}>{children}</h6>,
  table: ({ children }) => (
    <div className="my-3 overflow-x-auto rounded-md border border-worktree-sidebar-border">
      <table className="w-full border-collapse text-[12px]">{children}</table>
    </div>
  ),
  th: ({ children }) => (
    <th className="border-b border-worktree-sidebar-border bg-background/60 px-2 py-1 text-left font-medium">
      {children}
    </th>
  ),
  td: ({ children }) => (
    <td className="border-b border-worktree-sidebar-border/60 px-2 py-1 align-top">{children}</td>
  ),
  ul: ({ children }) => <ul className="my-2 list-disc pl-5">{children}</ul>,
  ol: ({ children }) => <ol className="my-2 list-decimal pl-5">{children}</ol>,
  p: ({ children }) => <p className="my-2">{children}</p>,
  blockquote: ({ children }) => (
    <blockquote className="my-3 border-l-2 border-worktree-sidebar-ring pl-3 text-muted-foreground">
      {children}
    </blockquote>
  ),
  hr: () => <hr className="my-4 border-worktree-sidebar-border" />,
};
