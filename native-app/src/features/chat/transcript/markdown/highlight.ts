// Colors of code, as pieces of text with the theme color of each.
import hljs from "highlight.js/lib/core";
import type { LanguageFn } from "highlight.js";
import bash from "highlight.js/lib/languages/bash";
import c from "highlight.js/lib/languages/c";
import cpp from "highlight.js/lib/languages/cpp";
import csharp from "highlight.js/lib/languages/csharp";
import css from "highlight.js/lib/languages/css";
import diff from "highlight.js/lib/languages/diff";
import dockerfile from "highlight.js/lib/languages/dockerfile";
import go from "highlight.js/lib/languages/go";
import ini from "highlight.js/lib/languages/ini";
import java from "highlight.js/lib/languages/java";
import javascript from "highlight.js/lib/languages/javascript";
import json from "highlight.js/lib/languages/json";
import kotlin from "highlight.js/lib/languages/kotlin";
import makefile from "highlight.js/lib/languages/makefile";
import markdown from "highlight.js/lib/languages/markdown";
import php from "highlight.js/lib/languages/php";
import python from "highlight.js/lib/languages/python";
import ruby from "highlight.js/lib/languages/ruby";
import rust from "highlight.js/lib/languages/rust";
import scss from "highlight.js/lib/languages/scss";
import sql from "highlight.js/lib/languages/sql";
import swift from "highlight.js/lib/languages/swift";
import typescript from "highlight.js/lib/languages/typescript";
import xml from "highlight.js/lib/languages/xml";
import yaml from "highlight.js/lib/languages/yaml";

import type { ColorName } from "../../../../ui/theme/palette";

const LANGUAGES: Readonly<Record<string, LanguageFn>> = {
  bash, c, cpp, csharp, css, diff, dockerfile, go, ini, java, javascript, json, kotlin, makefile, markdown, php, python, ruby, rust, scss, sql, swift, typescript, xml, yaml,
};
for (const [name, language] of Object.entries(LANGUAGES)) hljs.registerLanguage(name, language);
hljs.registerAliases(["zsh", "shell", "console", "shellsession", "terminal"], { languageName: "bash" });
hljs.registerAliases(["jsonc", "json5"], { languageName: "json" });
hljs.registerAliases(["vue", "svelte"], { languageName: "xml" });

/** Coloring longer code would hold up the phone for a moment that can be felt. */
const LONGEST = 30_000;

const COLORS: readonly (readonly [RegExp, ColorName])[] = [
  [/^(keyword|selector-tag|built_in|doctag)/, "link"],
  [/^(string|regexp|addition|char)/, "success"],
  [/^(number|literal|attr|variable|template-variable|symbol|bullet)/, "warning"],
  [/^(title|type|section|name|selector-class|selector-id|property)/, "code"],
  [/^deletion/, "danger"],
  [/^(comment|meta|quote)/, "textSecondary"],
];

export type Token = { readonly text: string; readonly color: ColorName | null };
type Node = { readonly scope?: string; readonly children: readonly (string | Node)[] };

/** The languages that only color added and removed lines. */
export const isDiff = (language: string | null | undefined): boolean => /^(diff|patch)$/i.test(language ?? "");

export function highlight(code: string, language: string | null | undefined): readonly Token[] {
  const name = isDiff(language) ? "diff" : language?.toLowerCase();
  if (!name || code.length > LONGEST || !hljs.getLanguage(name)) return [{ text: code, color: null }];
  const tokens: Token[] = [];
  const walk = (node: Node, color: ColorName | null) => {
    const own = node.scope ? (COLORS.find(([scope]) => scope.test(node.scope!))?.[1] ?? color) : color;
    for (const child of node.children) {
      if (typeof child !== "string") walk(child, own);
      else {
        const last = tokens.at(-1);
        if (last?.color === own) tokens[tokens.length - 1] = { text: last.text + child, color: own };
        else tokens.push({ text: child, color: own });
      }
    }
  };
  walk((hljs.highlight(code, { language: name, ignoreIllegals: true })._emitter as unknown as { root: Node }).root, null);
  return tokens;
}
