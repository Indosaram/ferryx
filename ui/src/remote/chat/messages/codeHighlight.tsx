import React, { memo, useEffect, useMemo, useState } from "react";

import { cn } from "../../../lib/cn";

/**
 * Syntax highlighting for chat code blocks (t3code MarkdownCodeBlock /
 * HighlightedCodeLines), on the repo's existing highlight.js setup
 * (`lib/previewHighlight.ts`). Loaded lazily; the module itself skips very
 * large blocks by returning null, which falls back to plain code.
 */

type HighlightModule = typeof import("../../../lib/previewHighlight");

let highlightModule: HighlightModule | undefined;
let highlightLoad: Promise<HighlightModule | undefined> | undefined;

export function isHighlightLoaded(): boolean {
  return highlightModule !== undefined;
}

export function loadHighlight(): Promise<HighlightModule | undefined> {
  if (highlightModule) return Promise.resolve(highlightModule);
  highlightLoad ??= import("../../../lib/previewHighlight").then(
    (loaded) => {
      highlightModule = loaded;
      return loaded;
    },
    () => {
      highlightLoad = undefined;
      return undefined;
    },
  );
  return highlightLoad;
}

/** Fence language to a highlight.js grammar the preview setup registered. */
const LANGUAGE_ALIASES: ReadonlyMap<string, string> = new Map([
  ["ts", "typescript"],
  ["tsx", "typescript"],
  ["mts", "typescript"],
  ["cts", "typescript"],
  ["typescript", "typescript"],
  ["js", "javascript"],
  ["jsx", "javascript"],
  ["javascript", "javascript"],
  ["mjs", "javascript"],
  ["cjs", "javascript"],
  ["json", "json"],
  ["jsonc", "json"],
  ["rs", "rust"],
  ["rust", "rust"],
  ["py", "python"],
  ["pyi", "python"],
  ["python", "python"],
  ["go", "go"],
  ["sh", "bash"],
  ["bash", "bash"],
  ["shell", "bash"],
  ["zsh", "bash"],
  ["console", "bash"],
  ["yml", "yaml"],
  ["yaml", "yaml"],
  ["css", "css"],
  ["scss", "css"],
  ["html", "xml"],
  ["htm", "xml"],
  ["xml", "xml"],
  ["svg", "xml"],
  ["plist", "xml"],
  ["sql", "sql"],
  ["java", "java"],
  ["c", "c"],
  ["h", "c"],
  ["cpp", "cpp"],
  ["c++", "cpp"],
  ["cc", "cpp"],
  ["cxx", "cpp"],
  ["hpp", "cpp"],
  ["hh", "cpp"],
  ["csharp", "csharp"],
  ["c#", "csharp"],
  ["cs", "csharp"],
  ["ruby", "ruby"],
  ["rb", "ruby"],
  ["php", "php"],
  ["swift", "swift"],
  ["kotlin", "kotlin"],
  ["kt", "kotlin"],
  ["kts", "kotlin"],
  ["ini", "ini"],
  ["toml", "ini"],
  ["cfg", "ini"],
  ["diff", "diff"],
  ["patch", "diff"],
  ["dockerfile", "dockerfile"],
  ["makefile", "makefile"],
  ["mk", "makefile"],
]);

export function highlighterLanguageOf(fenceLanguage: string): string | null {
  const lower = fenceLanguage.toLowerCase();
  return LANGUAGE_ALIASES.get(lower) ?? null;
}

/** Pure path-to-grammar lookup against the already-loaded preview highlight module. */
export function languageForPathSync(path: string): string | null {
  return highlightModule?.languageForPath(path) ?? null;
}

export interface HighlightedCodeResult {
  /** Highlighted HTML per line; null falls back to plain code. */
  readonly lines: readonly string[] | null;
  readonly language: string | null;
}

/** Pure lookup against the already-loaded module; null when it is not loaded yet. */
export function highlightLinesSync(code: string, fenceLanguage: string): HighlightedCodeResult {
  const module = highlightModule;
  const language = highlighterLanguageOf(fenceLanguage);
  if (!module || language === null) return { lines: null, language: null };
  return { lines: module.highlightLines(code, language), language };
}

/**
 * One highlighted code line as HTML. The markup comes from highlight.js over
 * agent prose, with spans rebalanced per line by `highlightLines`; a standalone
 * image, script, or style tag is impossible in its output.
 */
function HighlightedLine({ html }: { html: string }) {
  return <span className="block" dangerouslySetInnerHTML={{ __html: html }} />;
}

/** Plain lines, the fallback whenever highlighting is unavailable or refused. */
function plainLines(code: string): readonly string[] {
  return code.split("\n");
}

function PlainLine({ line }: { line: string }) {
  return <span className="block">{line.length > 0 ? line : " "}</span>;
}

export const HighlightedCodeLines: React.FC<{
  code: string;
  fenceLanguage: string;
  className?: string;
  testId?: string;
}> = memo(({ code, fenceLanguage, className, testId }) => {
  const [loaded, setLoaded] = useState(() => highlightModule !== undefined);
  // A block too large to highlight never pays for the lazy load.
  const tooLarge = useMemo(() => isCodeBlockTooLarge(code), [code]);
  useEffect(() => {
    if (loaded || tooLarge) return;
    let active = true;
    void loadHighlight().then((module) => {
      if (active && module) setLoaded(true);
    });
    return () => {
      active = false;
    };
  }, [loaded, tooLarge]);

  const result = useMemo(
    () =>
      loaded && !tooLarge
        ? highlightLinesSync(code, fenceLanguage)
        : { lines: null, language: null },
    [loaded, tooLarge, code, fenceLanguage],
  );
  const fallbackLines = useMemo(
    () => (result.lines === null ? plainLines(code) : null),
    [result.lines, code],
  );
  // Plain code until the grammar arrives: the block never renders empty.
  if (result.lines === null) {
    return (
      <span data-testid={testId ?? "highlighted-code-lines"} data-highlighted="false">
        {fallbackLines!.map((line, index) => (
          <PlainLine key={index} line={line} />
        ))}
      </span>
    );
  }
  return (
    <span
      data-testid={testId ?? "highlighted-code-lines"}
      data-highlighted="true"
      role="presentation"
      className={cn("hljs", className)}
    >
      {result.lines.map((html, index) => (
        <HighlightedLine key={index} html={html} />
      ))}
    </span>
  );
});

/** True when a code block is too large to highlight; the plain code renders instead. */
export function isCodeBlockTooLarge(code: string): boolean {
  // Matches previewHighlight's own caps (LF, CRLF and lone CR), used to skip the lazy load entirely.
  if (code.length > 512 * 1024) return true;
  let breaks = 0;
  for (let i = 0; i < code.length; i++) {
    const ch = code.charCodeAt(i);
    if (ch === 10) {
      if (++breaks >= 20000) return true;
    } else if (ch === 13) {
      if (i + 1 < code.length && code.charCodeAt(i + 1) === 10) i++;
      if (++breaks >= 20000) return true;
    }
  }
  return false;
}
