#!/usr/bin/env bun
/**
 * scripts/check-notification-boundaries.mjs
 *
 * CI architectural boundary gate for the Ferryx Notification & Attention subsystem:
 *   1. No Rust file outside `src-tauri/src/notification/`, `crates/ferryx-desktop-notify/src/`,
 *      or `crates/ferryx-notify/src/permission.rs` calls `UNUserNotificationCenter`,
 *      `notify_rust::Notification`, `apply_dock_badge_label`, or `NotificationAudioPlayer`.
 *   2. `tauri-plugin-notification` does not appear in `src-tauri/Cargo.toml`, `src-tauri/src/`,
 *      or `src-tauri/capabilities/`.
 *   3. No file in `ui/src/` uses `BroadcastChannel` or `localStorage` for cross-window
 *      attention/badge sync, or declares `ferryx://window-badge`, `ferryx://window-sessions`,
 *      `ferryx://window-attention`, or `ferryx://notification-forward`.
 *   4. No React/UI module invokes raw OS notification dispatch (`cmd_notification_dispatch`, etc.
 *      or browser `new Notification(...)`), except `ui/src/mail/app/hooks/useNotifications.ts`
 *      (explicitly exempted non-desktop web/mobile fallback).
 *   5. `NotificationSettings`, `AttentionItem`, `AttentionSnapshot`, `AttentionCounts`,
 *      `NavigationTarget`, and `AttentionKey` (`crates/ferryx-notify/src/model.rs`) are verified
 *      bidirectionally against `contracts/notification-wire-vectors.json` (and TS types).
 */

import { existsSync, readdirSync, readFileSync, statSync } from "node:fs";
import { dirname, join, relative, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const REPO_ROOT = resolve(dirname(fileURLToPath(import.meta.url)), "..");

const ALLOWED_WEB_NOTIFICATION_FILES = new Set(["mail/app/hooks/useNotifications.ts"]);

function walkFiles(dir, extFilter) {
  if (!existsSync(dir)) return [];
  const out = [];
  for (const name of readdirSync(dir)) {
    if (name === "target" || name === "node_modules" || name === ".git" || name === "dist") {
      continue;
    }
    const full = join(dir, name);
    const st = statSync(full);
    if (st.isDirectory()) {
      out.push(...walkFiles(full, extFilter));
    } else if (extFilter(name)) {
      out.push(full);
    }
  }
  return out.sort();
}

function isRustTestPath(rel) {
  return /(^|\/)tests?(\/|\.rs$)|_tests?\.rs$/.test(rel);
}

function isUiTestPath(rel) {
  return /(^|\/)__tests__\/|\.(test|spec)\.(ts|tsx|js|jsx)$/.test(rel);
}

function isRustIdentChar(ch) {
  return ch !== undefined && /[A-Za-z0-9_]/.test(ch);
}

function tryMatchRustRawStringStart(text, idx) {
  const ch = text[idx];
  let rPos = -1;
  if (ch === "r") {
    if (idx > 0 && isRustIdentChar(text[idx - 1])) return null;
    rPos = idx;
  } else if ((ch === "b" || ch === "c") && text[idx + 1] === "r") {
    if (idx > 0 && isRustIdentChar(text[idx - 1])) return null;
    rPos = idx + 1;
  } else {
    return null;
  }
  let j = rPos + 1;
  let hashes = 0;
  while (j < text.length && text[j] === "#") {
    hashes += 1;
    j += 1;
  }
  if (text[j] === '"') {
    return { hashes, afterQuoteIdx: j };
  }
  return null;
}

function scanRustLine(line, lex) {
  let codeForBraces = "";
  let codeWithoutComments = "";
  let i = 0;

  while (i < line.length) {
    const ch = line[i];
    const next = line[i + 1];

    if (lex.blockCommentDepth > 0) {
      if (ch === "/" && next === "*") {
        lex.blockCommentDepth += 1;
        i += 2;
      } else if (ch === "*" && next === "/") {
        lex.blockCommentDepth -= 1;
        codeForBraces += " ";
        codeWithoutComments += " ";
        i += 2;
      } else {
        i += 1;
      }
      continue;
    }

    if (lex.rawStringHashes >= 0) {
      codeWithoutComments += ch;
      if (ch === '"') {
        let closed = true;
        for (let k = 1; k <= lex.rawStringHashes; k += 1) {
          if (line[i + k] !== "#") {
            closed = false;
            break;
          }
        }
        if (closed) {
          for (let k = 1; k <= lex.rawStringHashes; k += 1) {
            codeWithoutComments += "#";
          }
          codeForBraces += '"';
          i += 1 + lex.rawStringHashes;
          lex.rawStringHashes = -1;
          continue;
        }
      }
      i += 1;
      continue;
    }

    if (lex.inString) {
      codeWithoutComments += ch;
      if (ch === "\\") {
        if (i + 1 < line.length) {
          codeWithoutComments += line[i + 1];
          i += 2;
        } else {
          i += 1;
        }
        continue;
      }
      if (ch === '"') {
        lex.inString = false;
        codeForBraces += '"';
      }
      i += 1;
      continue;
    }

    if (ch === "/" && next === "/") {
      break;
    }
    if (ch === "/" && next === "*") {
      lex.blockCommentDepth = 1;
      codeForBraces += " ";
      codeWithoutComments += " ";
      i += 2;
      continue;
    }

    const rawStart = tryMatchRustRawStringStart(line, i);
    if (rawStart) {
      lex.rawStringHashes = rawStart.hashes;
      codeWithoutComments += line.slice(i, rawStart.afterQuoteIdx + 1);
      codeForBraces += '"';
      i = rawStart.afterQuoteIdx + 1;
      continue;
    }

    if (ch === '"') {
      lex.inString = true;
      codeWithoutComments += '"';
      codeForBraces += '"';
      i += 1;
      continue;
    }

    if (ch === "'") {
      if (next === "\\") {
        const closeIdx = line.indexOf("'", i + 3);
        if (closeIdx >= i + 3 && closeIdx - i <= 14) {
          codeWithoutComments += line.slice(i, closeIdx + 1);
          codeForBraces += "''";
          i = closeIdx + 1;
          continue;
        }
      } else if (i + 2 < line.length && next !== "'" && line[i + 2] === "'") {
        codeWithoutComments += line.slice(i, i + 3);
        codeForBraces += "''";
        i += 3;
        continue;
      }
    }

    codeWithoutComments += ch;
    codeForBraces += ch;
    i += 1;
  }

  return { codeForBraces, codeWithoutComments };
}

function rustProductionLinesWithNumbers(source) {
  const lines = source.split("\n");
  const out = [];
  let pendingCfgTest = false;
  let skippingBlock = false;
  let braceDepth = 0;
  const lex = { blockCommentDepth: 0, inString: false, rawStringHashes: -1 };

  const updateDepth = (codeForBraces) => {
    for (let i = 0; i < codeForBraces.length; i += 1) {
      const ch = codeForBraces[i];
      if (ch === "{") braceDepth += 1;
      else if (ch === "}") braceDepth -= 1;
    }
  };

  const stripLeadingAttributes = (text) => {
    let s = text.trim();
    while (s.startsWith("#")) {
      const m = /^#\s*\[/.exec(s);
      if (!m) break;
      let depth = 0;
      let endIdx = -1;
      for (let i = m[0].length - 1; i < s.length; i += 1) {
        const ch = s[i];
        if (ch === "[") depth += 1;
        else if (ch === "]") {
          depth -= 1;
          if (depth === 0) {
            endIdx = i;
            break;
          }
        }
      }
      if (endIdx < 0) return "";
      s = s.slice(endIdx + 1).trim();
    }
    return s;
  };

  const consumeCfgTestItem = (rest) => {
    const code = rest.trim();
    if (!code) {
      pendingCfgTest = true;
      return;
    }
    if (code.includes("{")) {
      braceDepth = 0;
      updateDepth(code);
      if (braceDepth > 0) {
        skippingBlock = true;
      }
      pendingCfgTest = false;
      return;
    }
    if (code.endsWith(";")) {
      pendingCfgTest = false;
      return;
    }
    pendingCfgTest = true;
  };

  for (let idx = 0; idx < lines.length; idx += 1) {
    const line = lines[idx];
    const { codeForBraces, codeWithoutComments } = scanRustLine(line, lex);
    const trimmedCode = codeForBraces.trim();

    if (skippingBlock) {
      updateDepth(codeForBraces);
      if (braceDepth <= 0) {
        skippingBlock = false;
        braceDepth = 0;
      }
      continue;
    }

    if (pendingCfgTest) {
      if (!trimmedCode) {
        continue;
      }
      const rest = stripLeadingAttributes(trimmedCode);
      if (!rest) {
        continue;
      }
      consumeCfgTestItem(rest);
      continue;
    }

    if (/^#\s*\[\s*cfg\s*\(\s*(?:test|all\s*\(\s*test\b)/.test(trimmedCode)) {
      const rest = stripLeadingAttributes(trimmedCode);
      consumeCfgTestItem(rest);
      continue;
    }

    out.push({ lineNumber: idx + 1, line, code: codeWithoutComments });
  }
  return out;
}

const JS_REGEX_PREFIX_KEYWORDS = new Set([
  "return",
  "case",
  "throw",
  "typeof",
  "void",
  "delete",
  "in",
  "instanceof",
  "new",
  "of",
  "yield",
  "await",
  "else",
  "do",
  "export",
  "default",
]);

function tryReadJsRegexLiteral(source, startIdx) {
  let inCharClass = false;
  let escaped = false;
  let i = startIdx + 1;
  while (i < source.length) {
    const ch = source[i];
    if (ch === "\n" || ch === "\r") return null;
    if (escaped) {
      escaped = false;
      i += 1;
      continue;
    }
    if (ch === "\\") {
      escaped = true;
      i += 1;
      continue;
    }
    if (ch === "[") {
      inCharClass = true;
      i += 1;
      continue;
    }
    if (ch === "]" && inCharClass) {
      inCharClass = false;
      i += 1;
      continue;
    }
    if (ch === "/" && !inCharClass) {
      let endIdx = i;
      while (endIdx + 1 < source.length && /[a-zA-Z]/.test(source[endIdx + 1])) {
        endIdx += 1;
      }
      return { closeSlashIdx: i, endIdx };
    }
    i += 1;
  }
  return null;
}

function stripJsComments(source) {
  let out = "";
  let inSingle = false;
  let inDouble = false;
  let inTemplate = false;
  let inLineComment = false;
  let inBlockComment = false;
  let escaped = false;
  let prevTokenKind = "start";
  let prevWasDot = false;

  for (let i = 0; i < source.length; i += 1) {
    const ch = source[i];
    const next = source[i + 1];

    if (inLineComment) {
      if (ch === "\n") {
        inLineComment = false;
        out += "\n";
      } else {
        out += " ";
      }
      continue;
    }
    if (inBlockComment) {
      if (ch === "*" && next === "/") {
        inBlockComment = false;
        out += "  ";
        i += 1;
      } else {
        out += ch === "\n" ? "\n" : " ";
      }
      continue;
    }
    if (escaped) {
      out += ch;
      escaped = false;
      continue;
    }
    if (inSingle || inDouble || inTemplate) {
      out += ch;
      if (ch === "\\") escaped = true;
      else if (inSingle && ch === "'") {
        inSingle = false;
        prevTokenKind = "value";
        prevWasDot = false;
      } else if (inDouble && ch === '"') {
        inDouble = false;
        prevTokenKind = "value";
        prevWasDot = false;
      } else if (inTemplate && ch === "`") {
        inTemplate = false;
        prevTokenKind = "value";
        prevWasDot = false;
      }
      continue;
    }
    if (ch === "/" && next === "/") {
      inLineComment = true;
      out += "  ";
      i += 1;
      continue;
    }
    if (ch === "/" && next === "*") {
      inBlockComment = true;
      out += "  ";
      i += 1;
      continue;
    }
    if (ch === "'") {
      inSingle = true;
      out += ch;
      continue;
    }
    if (ch === '"') {
      inDouble = true;
      out += ch;
      continue;
    }
    if (ch === "`") {
      inTemplate = true;
      out += ch;
      continue;
    }
    if (/\s/.test(ch)) {
      out += ch;
      continue;
    }

    if (ch === "/") {
      const canStartRegex =
        prevTokenKind === "start" ||
        prevTokenKind === "exprPrefix" ||
        (prevTokenKind === "closeBrace" && next !== ">");
      if (canStartRegex) {
        const regex = tryReadJsRegexLiteral(source, i);
        if (regex) {
          out +=
            "/" +
            " ".repeat(Math.max(0, regex.closeSlashIdx - i - 1)) +
            source.slice(regex.closeSlashIdx, regex.endIdx + 1);
          i = regex.endIdx;
          prevTokenKind = "value";
          prevWasDot = false;
          continue;
        }
      }
      out += ch;
      prevTokenKind = "exprPrefix";
      prevWasDot = false;
      continue;
    }

    if (/[A-Za-z_$]/.test(ch)) {
      let j = i + 1;
      while (j < source.length && /[A-Za-z0-9_$]/.test(source[j])) j += 1;
      const ident = source.slice(i, j);
      out += ident;
      i = j - 1;
      prevTokenKind = !prevWasDot && JS_REGEX_PREFIX_KEYWORDS.has(ident) ? "exprPrefix" : "value";
      prevWasDot = false;
      continue;
    }

    if (/[0-9]/.test(ch)) {
      out += ch;
      prevTokenKind = "value";
      prevWasDot = false;
      continue;
    }

    if (ch === "=" && next === ">") {
      out += "=>";
      i += 1;
      prevTokenKind = "exprPrefix";
      prevWasDot = false;
      continue;
    }

    if ((ch === "+" && next === "+") || (ch === "-" && next === "-")) {
      out += ch + next;
      i += 1;
      prevTokenKind = "value";
      prevWasDot = false;
      continue;
    }

    out += ch;
    if (ch === ".") {
      prevWasDot = true;
      prevTokenKind = "value";
    } else if (ch === "}") {
      prevWasDot = false;
      prevTokenKind = "closeBrace";
    } else if (ch === ")" || ch === "]" || ch === "<" || ch === ">") {
      prevWasDot = false;
      prevTokenKind = "value";
    } else if ("([,{;:?!&|^~+-*%=".includes(ch)) {
      prevWasDot = false;
      prevTokenKind = "exprPrefix";
    } else {
      prevWasDot = false;
      prevTokenKind = "value";
    }
  }
  return out;
}

function lineNumberAt(source, index) {
  let line = 1;
  for (let i = 0; i < index; i += 1) {
    if (source[i] === "\n") line += 1;
  }
  return line;
}

function extractBalancedParenCalls(source, startRegex) {
  const results = [];
  const re = new RegExp(startRegex.source, startRegex.flags.includes("g") ? startRegex.flags : `${startRegex.flags}g`);
  let match;
  while ((match = re.exec(source)) !== null) {
    const openIdx = match.index + match[0].length - 1;
    let depth = 1;
    let i = openIdx + 1;
    let inSingle = false;
    let inDouble = false;
    let inTemplate = false;
    let escaped = false;
    while (i < source.length && depth > 0) {
      const ch = source[i];
      if (escaped) {
        escaped = false;
      } else if (inSingle) {
        if (ch === "\\") escaped = true;
        else if (ch === "'") inSingle = false;
      } else if (inDouble) {
        if (ch === "\\") escaped = true;
        else if (ch === '"') inDouble = false;
      } else if (inTemplate) {
        if (ch === "\\") escaped = true;
        else if (ch === "`") inTemplate = false;
      } else if (ch === "'") {
        inSingle = true;
      } else if (ch === '"') {
        inDouble = true;
      } else if (ch === "`") {
        inTemplate = true;
      } else if (ch === "(") {
        depth += 1;
      } else if (ch === ")") {
        depth -= 1;
      }
      i += 1;
    }
    const callText = source.slice(match.index, i);
    results.push({
      lineNumber: lineNumberAt(source, match.index),
      argsText: source.slice(openIdx + 1, Math.max(openIdx + 1, i - 1)),
      snippet: callText.replace(/\s+/g, " ").trim(),
    });
  }
  return results;
}

function snakeToCamel(name) {
  return name.replace(/_([a-z0-9])/g, (_, ch) => ch.toUpperCase());
}

function lowerFirst(name) {
  return name ? name[0].toLowerCase() + name.slice(1) : name;
}

function stripAllRustComments(source) {
  const lex = { blockCommentDepth: 0, inString: false, rawStringHashes: -1 };
  return source
    .split("\n")
    .map((line) => scanRustLine(line, lex).codeWithoutComments)
    .join("\n");
}

function parseSerdeRename(attrText) {
  const m = /\bserde\s*\([^)]*\brename\s*=\s*"([^"]+)"/.exec(attrText);
  return m ? m[1] : null;
}

function parseSerdeRenameAll(attrText) {
  const m = /\bserde\s*\([^)]*\brename_all\s*=\s*"([^"]+)"/.exec(attrText);
  return m ? m[1] : null;
}

function parseSerdeTag(attrText) {
  const m = /\bserde\s*\([^)]*\btag\s*=\s*"([^"]+)"/.exec(attrText);
  return m ? m[1] : null;
}

function isSerdeSkipped(attrText) {
  return /\bserde\s*\([^)]*\bskip(?:_serializing)?\b/.test(attrText);
}

function isSerdeOptional(attrText) {
  return /\bserde\s*\([^)]*\bskip_serializing_if\b/.test(attrText);
}

function applySerdeNaming(ident, renameAll, isVariant = false) {
  if (isVariant) {
    if (renameAll === "camelCase") return lowerFirst(ident);
    return ident;
  }
  if (renameAll === "snake_case") return ident;
  return snakeToCamel(ident);
}

function extractLeadingAttributesBefore(source, declIndex) {
  const beforeLines = source.slice(0, declIndex).split("\n");
  const attrs = [];
  let collecting = true;
  for (let i = beforeLines.length - 1; i >= 0 && collecting; i -= 1) {
    const trimmed = beforeLines[i].trim();
    if (!trimmed || trimmed.startsWith("//")) continue;
    if (trimmed.startsWith("#[") || trimmed.endsWith("]")) {
      attrs.unshift(trimmed);
      continue;
    }
    collecting = false;
  }
  return attrs.join("\n");
}

function extractBalancedBraceBody(source, openBraceIdx) {
  let depth = 1;
  let i = openBraceIdx + 1;
  let inString = false;
  let escaped = false;
  while (i < source.length && depth > 0) {
    const ch = source[i];
    if (escaped) {
      escaped = false;
    } else if (inString) {
      if (ch === "\\") escaped = true;
      else if (ch === '"') inString = false;
    } else if (ch === '"') {
      inString = true;
    } else if (ch === "{") {
      depth += 1;
    } else if (ch === "}") {
      depth -= 1;
    }
    i += 1;
  }
  return { body: source.slice(openBraceIdx + 1, Math.max(openBraceIdx + 1, i - 1)), endIdx: i };
}

function consumeBalancedBracket(source, startIdx, openCh, closeCh) {
  let depth = 0;
  let inString = false;
  let escaped = false;
  let i = startIdx;
  while (i < source.length) {
    const ch = source[i];
    if (escaped) {
      escaped = false;
    } else if (inString) {
      if (ch === "\\") escaped = true;
      else if (ch === '"') inString = false;
    } else if (ch === '"') {
      inString = true;
    } else if (ch === openCh) {
      depth += 1;
    } else if (ch === closeCh) {
      depth -= 1;
      if (depth === 0) return i + 1;
    }
    i += 1;
  }
  return i;
}

function parseRustFieldList(body, renameAll, requirePub) {
  const fields = [];
  let i = 0;
  let pendingAttrs = "";

  while (i < body.length) {
    while (i < body.length && /[\s,]/.test(body[i])) i += 1;
    if (i >= body.length) break;

    if (body[i] === "#" && body[i + 1] === "[") {
      const nextIdx = consumeBalancedBracket(body, i + 1, "[", "]");
      pendingAttrs += `${body.slice(i, nextIdx)}\n`;
      i = nextIdx;
      continue;
    }

    const rest = body.slice(i);
    const fieldRe = requirePub
      ? /^pub(?:\s*\([^)]*\))?\s+([a-zA-Z_][a-zA-Z0-9_]*)\s*:/
      : /^(?:pub(?:\s*\([^)]*\))?\s+)?([a-zA-Z_][a-zA-Z0-9_]*)\s*:/;
    const m = fieldRe.exec(rest);
    if (m) {
      const rawName = m[1];
      if (!isSerdeSkipped(pendingAttrs)) {
        const renamed = parseSerdeRename(pendingAttrs);
        const wireName = renamed ?? applySerdeNaming(rawName, renameAll, false);
        fields.push({ name: wireName, optional: isSerdeOptional(pendingAttrs) });
      }
      pendingAttrs = "";
      i += m[0].length;
      // Advance to the terminating comma at top nesting depth.
      let angleDepth = 0;
      let parenDepth = 0;
      let bracketDepth = 0;
      let braceDepth = 0;
      let inString = false;
      let escaped = false;
      while (i < body.length) {
        const ch = body[i];
        if (escaped) {
          escaped = false;
        } else if (inString) {
          if (ch === "\\") escaped = true;
          else if (ch === '"') inString = false;
        } else if (ch === '"') {
          inString = true;
        } else if (ch === "<") {
          angleDepth += 1;
        } else if (ch === ">" && angleDepth > 0) {
          angleDepth -= 1;
        } else if (ch === "(") {
          parenDepth += 1;
        } else if (ch === ")" && parenDepth > 0) {
          parenDepth -= 1;
        } else if (ch === "[") {
          bracketDepth += 1;
        } else if (ch === "]" && bracketDepth > 0) {
          bracketDepth -= 1;
        } else if (ch === "{") {
          braceDepth += 1;
        } else if (ch === "}" && braceDepth > 0) {
          braceDepth -= 1;
        } else if (
          ch === "," &&
          angleDepth === 0 &&
          parenDepth === 0 &&
          bracketDepth === 0 &&
          braceDepth === 0
        ) {
          i += 1;
          break;
        }
        i += 1;
      }
      continue;
    }

    pendingAttrs = "";
    i += 1;
  }
  return fields;
}

export function extractRustStructFields(rustSource, structName) {
  const clean = stripAllRustComments(rustSource);
  const headerRe = new RegExp(`\\bpub\\s+struct\\s+${structName}\\s*\\{`);
  const match = headerRe.exec(clean);
  if (!match) {
    throw new Error(`Could not find \`pub struct ${structName}\` in model.rs`);
  }
  const containerAttrs = extractLeadingAttributesBefore(clean, match.index);
  const containerRenameAll = parseSerdeRenameAll(containerAttrs);
  const { body } = extractBalancedBraceBody(clean, match.index + match[0].length - 1);
  return parseRustFieldList(body, containerRenameAll, true).map((f) => f.name);
}

export function extractRustTaggedEnumVariants(rustSource, enumName) {
  const clean = stripAllRustComments(rustSource);
  const headerRe = new RegExp(`\\bpub\\s+enum\\s+${enumName}\\s*\\{`);
  const match = headerRe.exec(clean);
  if (!match) {
    throw new Error(`Could not find \`pub enum ${enumName}\` in model.rs`);
  }
  const containerAttrs = extractLeadingAttributesBefore(clean, match.index);
  const tagField = parseSerdeTag(containerAttrs) ?? "type";
  const containerRenameAll = parseSerdeRenameAll(containerAttrs);
  const { body } = extractBalancedBraceBody(clean, match.index + match[0].length - 1);

  const variants = new Map();
  let i = 0;
  let pendingAttrs = "";
  while (i < body.length) {
    while (i < body.length && /[\s,]/.test(body[i])) i += 1;
    if (i >= body.length) break;

    if (body[i] === "#" && body[i + 1] === "[") {
      const nextIdx = consumeBalancedBracket(body, i + 1, "[", "]");
      pendingAttrs += `${body.slice(i, nextIdx)}\n`;
      i = nextIdx;
      continue;
    }

    const identMatch = /^([A-Za-z_][A-Za-z0-9_]*)/.exec(body.slice(i));
    if (!identMatch) {
      pendingAttrs = "";
      i += 1;
      continue;
    }
    const variantIdent = identMatch[1];
    const variantAttrs = pendingAttrs;
    pendingAttrs = "";
    i += variantIdent.length;
    while (i < body.length && /\s/.test(body[i])) i += 1;

    let parsedFields = [];
    if (body[i] === "{") {
      const variantRenameAll = parseSerdeRenameAll(variantAttrs) ?? containerRenameAll;
      const extracted = extractBalancedBraceBody(body, i);
      parsedFields = parseRustFieldList(extracted.body, variantRenameAll, false);
      i = extracted.endIdx;
    } else if (body[i] === "(") {
      i = consumeBalancedBracket(body, i, "(", ")");
    }

    if (!isSerdeSkipped(variantAttrs)) {
      const wireTag =
        parseSerdeRename(variantAttrs) ?? applySerdeNaming(variantIdent, containerRenameAll, true);
      const allFields = [tagField, ...parsedFields.map((f) => f.name)];
      const requiredFields = [tagField, ...parsedFields.filter((f) => !f.optional).map((f) => f.name)];
      variants.set(wireTag, { tagField, allFields, requiredFields });
    }
  }
  return variants;
}

function extractTsInterfaceFields(tsSource, interfaceName) {
  const clean = stripJsComments(tsSource);
  const headerRe = new RegExp(`\\bexport\\s+interface\\s+${interfaceName}\\s*\\{`);
  const match = headerRe.exec(clean);
  if (!match) return null;
  const { body } = extractBalancedBraceBody(clean, match.index + match[0].length - 1);
  const fields = [];
  for (const rawPart of body.split(/[;\n]/)) {
    const trimmed = rawPart.trim();
    if (!trimmed) continue;
    const m = /^(?:readonly\s+)?([a-zA-Z_][a-zA-Z0-9_]*)\??\s*:/.exec(trimmed);
    if (m) fields.push(m[1]);
  }
  return fields;
}

function extractTsTaggedUnionVariants(tsSource, typeName) {
  const clean = stripJsComments(tsSource);
  const headerRe = new RegExp(`\\bexport\\s+type\\s+${typeName}\\s*=`);
  const match = headerRe.exec(clean);
  if (!match) return null;
  let i = match.index + match[0].length;
  let depth = 0;
  const members = [];
  while (i < clean.length) {
    const ch = clean[i];
    if (ch === "{") {
      if (depth === 0) {
        const extracted = extractBalancedBraceBody(clean, i);
        members.push(extracted.body);
        i = extracted.endIdx;
        continue;
      }
      depth += 1;
    } else if (ch === "}") {
      depth = Math.max(0, depth - 1);
    } else if (ch === ";" && depth === 0) {
      break;
    }
    i += 1;
  }
  const variants = new Map();
  for (const body of members) {
    const tagMatch = /\btype\s*:\s*["']([^"']+)["']/.exec(body);
    if (!tagMatch) continue;
    const fields = [];
    for (const rawPart of body.split(/[;\n]/)) {
      const trimmed = rawPart.trim();
      if (!trimmed) continue;
      const m = /^(?:readonly\s+)?([a-zA-Z_][a-zA-Z0-9_]*)\??\s*:/.exec(trimmed);
      if (m) fields.push(m[1]);
    }
    variants.set(tagMatch[1], fields);
  }
  return variants;
}

export function checkNotificationBoundaries(repoRoot = REPO_ROOT) {
  const violations = [];

  const rustSrcDir = join(repoRoot, "src-tauri", "src");
  const cratesDir = join(repoRoot, "crates");
  const cargoTomlPath = join(repoRoot, "src-tauri", "Cargo.toml");
  const capabilitiesDir = join(repoRoot, "src-tauri", "capabilities");
  const uiSrcDir = join(repoRoot, "ui", "src");
  const notifyModelPath = join(repoRoot, "crates", "ferryx-notify", "src", "model.rs");
  const attentionTypesPath = join(repoRoot, "ui", "src", "lib", "attentionTypes.ts");
  const wireVectorsPath = join(repoRoot, "contracts", "notification-wire-vectors.json");

  // Rule 1 & Rule 2 (Rust src & crates): OS adapters stay inside `src-tauri/src/notification/`
  // or `crates/ferryx-desktop-notify/src/` (plus macOS permission queries in
  // `crates/ferryx-notify/src/permission.rs`), and `tauri-plugin-notification` must not appear
  // anywhere in production Rust code.
  const rustRule1Patterns = [
    { name: "UNUserNotificationCenter", re: /\bUNUserNotificationCenter\b/ },
    { name: "notify_rust", re: /\bnotify_rust\b/ },
    { name: "apply_dock_badge_label", re: /\bapply_dock_badge_label\b/ },
    { name: "NotificationAudioPlayer", re: /\bNotificationAudioPlayer\b/ },
  ];
  const pluginRe = /\btauri[-_]plugin[-_]notification\b/;

  const scanRustFile = (file, displayPrefix, allowOsNotification) => {
    const prodLines = rustProductionLinesWithNumbers(readFileSync(file, "utf8"));
    for (const { lineNumber, line, code } of prodLines) {
      const scanText = code.trim();
      if (!scanText) continue;
      const trimmed = line.trim();
      if (pluginRe.test(scanText)) {
        violations.push(
          `[Rule 2] ${displayPrefix}:${lineNumber}: forbidden tauri-plugin-notification reference: ${trimmed}`,
        );
      }
      if (!allowOsNotification) {
        for (const { name, re } of rustRule1Patterns) {
          if (re.test(scanText)) {
            violations.push(
              `[Rule 1] ${displayPrefix}:${lineNumber}: forbidden OS notification call \`${name}\` outside src-tauri/src/notification/ or crates/ferryx-desktop-notify/src/: ${trimmed}`,
            );
          }
        }
      }
    }
  };

  for (const file of walkFiles(rustSrcDir, (n) => n.endsWith(".rs"))) {
    const rel = relative(rustSrcDir, file).split("\\").join("/");
    if (isRustTestPath(rel)) continue;
    const inNotificationMod = rel === "notification.rs" || rel.startsWith("notification/");
    scanRustFile(file, `src-tauri/src/${rel}`, inNotificationMod);
  }

  for (const file of walkFiles(cratesDir, (n) => n.endsWith(".rs"))) {
    const rel = relative(cratesDir, file).split("\\").join("/");
    if (isRustTestPath(rel)) continue;
    const allowOsNotification =
      rel.startsWith("ferryx-desktop-notify/src/") || rel === "ferryx-notify/src/permission.rs";
    scanRustFile(file, `crates/${rel}`, allowOsNotification);
  }

  // Rule 2 (Cargo.toml & capabilities): no tauri-plugin-notification or notification:* capabilities.
  if (existsSync(cargoTomlPath)) {
    const lines = readFileSync(cargoTomlPath, "utf8").split("\n");
    lines.forEach((line, idx) => {
      const trimmed = line.trim();
      if (trimmed.startsWith("#")) return;
      if (pluginRe.test(trimmed)) {
        violations.push(
          `[Rule 2] src-tauri/Cargo.toml:${idx + 1}: forbidden tauri-plugin-notification dependency: ${trimmed}`,
        );
      }
    });
  }

  for (const file of walkFiles(capabilitiesDir, (n) => n.endsWith(".json"))) {
    const rel = relative(capabilitiesDir, file).split("\\").join("/");
    const text = readFileSync(file, "utf8");
    if (/"notification:[^"]*"/.test(text) || pluginRe.test(text)) {
      violations.push(
        `[Rule 2] src-tauri/capabilities/${rel}: forbidden tauri-plugin-notification capability permission`,
      );
    }
  }

  // Rule 3 & Rule 4 (UI): no cross-window attention/badge gossip and no raw OS dispatch.
  const uiChannelRe =
    /ferryx:\/\/(?:window-badge|window-sessions|window-attention|notification-forward)/g;
  const uiBroadcastArgRe = /(?:attention|badge|notification|window[-_]?(?:sessions|focus))/i;
  const uiLocalStorageKeyRe =
    /(?:(?:window[-_]?)?(?:badge|attention|window[-_]?sessions)|notification[-_]?leader)/i;
  const uiStorageEventTopicRe = /\b(?:attention|badge)\b/i;
  const uiLegacyIpcRe =
    /\b(?:cmd_notification_dispatch|cmd_notification_withdraw|cmd_notification_set_badge_count|cmd_notification_page_generation|cmd_notification_take_activations)\b|@tauri-apps\/plugin-notification/g;
  const uiRawBrowserNotifRe = /\bnew\s+(?:(?:window|globalThis|self)\s*\.\s*)?Notification\s*\(/g;

  for (const file of walkFiles(uiSrcDir, (n) => n.endsWith(".ts") || n.endsWith(".tsx"))) {
    const rel = relative(uiSrcDir, file).split("\\").join("/");
    if (isUiTestPath(rel)) continue;
    const stripped = stripJsComments(readFileSync(file, "utf8"));

    for (const match of stripped.matchAll(uiChannelRe)) {
      const lineNo = lineNumberAt(stripped, match.index ?? 0);
      violations.push(
        `[Rule 3] ui/src/${rel}:${lineNo}: forbidden legacy cross-window channel: ${match[0]}`,
      );
    }

    for (const call of extractBalancedParenCalls(
      stripped,
      /\bnew\s+(?:(?:window|globalThis|self)\s*\.\s*)?BroadcastChannel\s*\(/g,
    )) {
      if (uiBroadcastArgRe.test(call.argsText)) {
        violations.push(
          `[Rule 3] ui/src/${rel}:${call.lineNumber}: forbidden BroadcastChannel attention/badge sync: ${call.snippet}`,
        );
      }
    }

    for (const call of extractBalancedParenCalls(
      stripped,
      /\blocalStorage\.(?:setItem|getItem|removeItem)\s*\(/g,
    )) {
      if (uiLocalStorageKeyRe.test(call.argsText)) {
        violations.push(
          `[Rule 3] ui/src/${rel}:${call.lineNumber}: forbidden localStorage attention/badge sync: ${call.snippet}`,
        );
      }
    }

    for (const call of extractBalancedParenCalls(
      stripped,
      /\baddEventListener\s*\(\s*["']storage["']/g,
    )) {
      if (uiStorageEventTopicRe.test(call.argsText)) {
        violations.push(
          `[Rule 3] ui/src/${rel}:${call.lineNumber}: forbidden storage event attention/badge sync: ${call.snippet}`,
        );
      }
    }

    for (const match of stripped.matchAll(uiLegacyIpcRe)) {
      const lineNo = lineNumberAt(stripped, match.index ?? 0);
      violations.push(
        `[Rule 4] ui/src/${rel}:${lineNo}: forbidden legacy notification dispatch IPC: ${match[0]}`,
      );
    }

    if (!ALLOWED_WEB_NOTIFICATION_FILES.has(rel)) {
      for (const match of stripped.matchAll(uiRawBrowserNotifRe)) {
        const lineNo = lineNumberAt(stripped, match.index ?? 0);
        violations.push(
          `[Rule 4] ui/src/${rel}:${lineNo}: forbidden raw Notification API outside exempted web/mobile fallback: ${match[0]}`,
        );
      }
    }
  }

  // Rule 5 (Wire parity): NotificationSettings, AttentionItem, AttentionSnapshot,
  // AttentionCounts, NavigationTarget, and AttentionKey must match Rust/TS definitions
  // bidirectionally (no missing fields and no extra/stale fields in wire vectors).
  if (!existsSync(notifyModelPath)) {
    violations.push(`[Rule 5] missing crates/ferryx-notify/src/model.rs`);
  } else if (!existsSync(wireVectorsPath)) {
    violations.push(`[Rule 5] missing contracts/notification-wire-vectors.json`);
  } else {
    const modelSource = readFileSync(notifyModelPath, "utf8");
    const vectors = JSON.parse(readFileSync(wireVectorsPath, "utf8"));

    const validateStructFields = (obj, expectedFields, typeName, label) => {
      if (!obj || typeof obj !== "object" || Array.isArray(obj)) {
        violations.push(`[Rule 5] ${label} must be an object matching ${typeName}`);
        return;
      }
      const expectedSet = new Set(expectedFields);
      for (const field of expectedFields) {
        if (!Object.hasOwn(obj, field)) {
          violations.push(`[Rule 5] ${label} missing ${typeName} field \`${field}\``);
        }
      }
      for (const key of Object.keys(obj)) {
        if (!expectedSet.has(key)) {
          violations.push(`[Rule 5] ${label} has extra ${typeName} field \`${key}\``);
        }
      }
    };

    const validateTaggedUnionObject = (obj, variantsMap, typeName, label, requireAllFields) => {
      if (!obj || typeof obj !== "object" || Array.isArray(obj)) {
        violations.push(`[Rule 5] ${label} must be an object matching ${typeName}`);
        return;
      }
      const tagValue = obj.type;
      const variant = typeof tagValue === "string" ? variantsMap.get(tagValue) : undefined;
      if (!variant) {
        violations.push(
          `[Rule 5] ${label} has unknown ${typeName} variant \`${String(tagValue)}\``,
        );
        return;
      }
      const required = requireAllFields ? variant.allFields : variant.requiredFields;
      const allowedSet = new Set(variant.allFields);
      for (const field of required) {
        if (!Object.hasOwn(obj, field)) {
          violations.push(
            `[Rule 5] ${label} missing ${typeName}.${tagValue} field \`${field}\``,
          );
        }
      }
      for (const key of Object.keys(obj)) {
        if (!allowedSet.has(key)) {
          violations.push(
            `[Rule 5] ${label} has extra ${typeName}.${tagValue} field \`${key}\``,
          );
        }
      }
    };

    const settingsFields = extractRustStructFields(modelSource, "NotificationSettings");
    const itemFields = extractRustStructFields(modelSource, "AttentionItem");
    const snapshotFields = extractRustStructFields(modelSource, "AttentionSnapshot");
    const countsFields = extractRustStructFields(modelSource, "AttentionCounts");
    const navTargetVariants = extractRustTaggedEnumVariants(modelSource, "NavigationTarget");
    const attentionKeyVariants = extractRustTaggedEnumVariants(modelSource, "AttentionKey");

    validateStructFields(
      vectors?.notificationSettings,
      settingsFields,
      "NotificationSettings",
      "contracts/notification-wire-vectors.json",
    );

    const wireSnapshot = vectors?.attentionSnapshot;
    validateStructFields(
      wireSnapshot,
      snapshotFields,
      "AttentionSnapshot",
      "contracts/notification-wire-vectors.json attentionSnapshot",
    );
    validateStructFields(
      wireSnapshot?.counts,
      countsFields,
      "AttentionCounts",
      "contracts/notification-wire-vectors.json attentionSnapshot.counts",
    );

    const wireItems = Array.isArray(wireSnapshot?.items) ? wireSnapshot.items : [];
    if (wireItems.length === 0) {
      violations.push(
        `[Rule 5] contracts/notification-wire-vectors.json attentionSnapshot.items must not be empty`,
      );
    }

    const itemLists = [
      ["items", wireItems],
      ["stage", Array.isArray(wireSnapshot?.stage) ? wireSnapshot.stage : []],
      ["center", Array.isArray(wireSnapshot?.center) ? wireSnapshot.center : []],
    ];
    for (const [listName, list] of itemLists) {
      for (const [idx, item] of list.entries()) {
        const itemLabel = `contracts/notification-wire-vectors.json attentionSnapshot.${listName}[${idx}]`;
        validateStructFields(item, itemFields, "AttentionItem", itemLabel);
        if (item && typeof item === "object" && Object.hasOwn(item, "key")) {
          validateTaggedUnionObject(
            item.key,
            attentionKeyVariants,
            "AttentionKey",
            `${itemLabel}.key`,
            false,
          );
        }
        if (item && typeof item === "object" && item.target != null) {
          validateTaggedUnionObject(
            item.target,
            navTargetVariants,
            "NavigationTarget",
            `${itemLabel}.target`,
            false,
          );
        }
      }
    }

    const wireNavTargets = Array.isArray(vectors?.navigationTargets) ? vectors.navigationTargets : [];
    if (wireNavTargets.length === 0) {
      violations.push(
        `[Rule 5] contracts/notification-wire-vectors.json navigationTargets must not be empty`,
      );
    } else {
      const seenNavVariants = new Set();
      for (const [idx, target] of wireNavTargets.entries()) {
        if (target && typeof target === "object" && typeof target.type === "string") {
          seenNavVariants.add(target.type);
        }
        validateTaggedUnionObject(
          target,
          navTargetVariants,
          "NavigationTarget",
          `contracts/notification-wire-vectors.json navigationTargets[${idx}]`,
          true,
        );
      }
      for (const variantName of navTargetVariants.keys()) {
        if (!seenNavVariants.has(variantName)) {
          violations.push(
            `[Rule 5] contracts/notification-wire-vectors.json navigationTargets missing NavigationTarget variant \`${variantName}\``,
          );
        }
      }
    }

    if (Array.isArray(vectors?.attentionKeys)) {
      for (const [idx, keyObj] of vectors.attentionKeys.entries()) {
        validateTaggedUnionObject(
          keyObj,
          attentionKeyVariants,
          "AttentionKey",
          `contracts/notification-wire-vectors.json attentionKeys[${idx}]`,
          true,
        );
      }
    }

    if (existsSync(attentionTypesPath)) {
      const tsSource = readFileSync(attentionTypesPath, "utf8");
      const structPairs = [
        ["NotificationSettings", settingsFields],
        ["AttentionItem", itemFields],
        ["AttentionSnapshot", snapshotFields],
        ["AttentionCounts", countsFields],
      ];
      for (const [typeName, rustFields] of structPairs) {
        const tsFields = extractTsInterfaceFields(tsSource, typeName);
        if (!tsFields) {
          violations.push(
            `[Rule 5] ui/src/lib/attentionTypes.ts missing interface \`${typeName}\``,
          );
          continue;
        }
        const rustSet = new Set(rustFields);
        const tsSet = new Set(tsFields);
        for (const field of rustFields) {
          if (!tsSet.has(field)) {
            violations.push(
              `[Rule 5] ui/src/lib/attentionTypes.ts ${typeName} missing field \`${field}\``,
            );
          }
        }
        for (const field of tsFields) {
          if (!rustSet.has(field)) {
            violations.push(
              `[Rule 5] ui/src/lib/attentionTypes.ts ${typeName} has extra field \`${field}\``,
            );
          }
        }
      }

      const unionPairs = [
        ["NavigationTarget", navTargetVariants],
        ["AttentionKey", attentionKeyVariants],
      ];
      for (const [typeName, rustVariants] of unionPairs) {
        const tsVariants = extractTsTaggedUnionVariants(tsSource, typeName);
        if (!tsVariants) {
          violations.push(
            `[Rule 5] ui/src/lib/attentionTypes.ts missing union type \`${typeName}\``,
          );
          continue;
        }
        for (const [variantName, rustVariant] of rustVariants.entries()) {
          const tsFields = tsVariants.get(variantName);
          if (!tsFields) {
            violations.push(
              `[Rule 5] ui/src/lib/attentionTypes.ts ${typeName} missing variant \`${variantName}\``,
            );
            continue;
          }
          const rustSet = new Set(rustVariant.allFields);
          const tsSet = new Set(tsFields);
          for (const field of rustVariant.allFields) {
            if (!tsSet.has(field)) {
              violations.push(
                `[Rule 5] ui/src/lib/attentionTypes.ts ${typeName}.${variantName} missing field \`${field}\``,
              );
            }
          }
          for (const field of tsFields) {
            if (!rustSet.has(field)) {
              violations.push(
                `[Rule 5] ui/src/lib/attentionTypes.ts ${typeName}.${variantName} has extra field \`${field}\``,
              );
            }
          }
        }
        for (const variantName of tsVariants.keys()) {
          if (!rustVariants.has(variantName)) {
            violations.push(
              `[Rule 5] ui/src/lib/attentionTypes.ts ${typeName} has extra variant \`${variantName}\``,
            );
          }
        }
      }
    }
  }

  return violations.sort();
}

export function runCli(argv = process.argv.slice(2)) {
  const jsonMode = argv.includes("--json");
  const rootArg = argv.find((a) => !a.startsWith("--"));
  const root = rootArg ? resolve(rootArg) : REPO_ROOT;
  const violations = checkNotificationBoundaries(root);
  const valid = violations.length === 0;

  if (jsonMode) {
    console.log(JSON.stringify({ valid, violations }, null, 2));
  } else if (valid) {
    console.log("[notification-boundaries] PASS: all architectural boundary checks satisfied.");
  } else {
    console.error("[notification-boundaries] FAIL: architectural boundary violations detected:");
    for (const v of violations) console.error(`  - ${v}`);
  }
  return valid ? 0 : 1;
}

if (import.meta.main) {
  process.exit(runCli());
}
