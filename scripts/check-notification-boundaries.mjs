#!/usr/bin/env bun
/**
 * scripts/check-notification-boundaries.mjs
 *
 * CI architectural boundary gate for the Ferryx Notification & Attention subsystem:
 *   1. No Rust file outside `src-tauri/src/notification/`, `crates/ferryx-desktop-notify/src/`,
 *      or `crates/ferryx-notify/src/permission.rs` calls `UNUserNotificationCenter`,
 *      `notify_rust::Notification`, `apply_dock_badge_label`, or `NotificationAudioPlayer::play`.
 *   2. `tauri-plugin-notification` does not appear in `src-tauri/Cargo.toml`, `src-tauri/src/`,
 *      or `src-tauri/capabilities/`.
 *   3. No file in `ui/src/` uses `BroadcastChannel` or `localStorage` for cross-window
 *      attention/badge sync, or declares `ferryx://window-badge`, `ferryx://window-sessions`,
 *      `ferryx://window-attention`, or `ferryx://notification-forward`.
 *   4. No React/UI module invokes raw OS notification dispatch (`cmd_notification_dispatch`, etc.
 *      or browser `new Notification(...)`), except `ui/src/mail/app/hooks/useNotifications.ts`
 *      (explicitly exempted non-desktop web/mobile fallback).
 *   5. Every field in `NotificationSettings` and `AttentionItem` (`crates/ferryx-notify/src/model.rs`)
 *      is verified present in `contracts/notification-wire-vectors.json`.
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

function rustProductionLinesWithNumbers(source) {
  const lines = source.split("\n");
  const out = [];
  let pendingCfgTest = false;
  let skippingBlock = false;
  let braceDepth = 0;

  const updateDepth = (line) => {
    let inString = false;
    let escaped = false;
    for (let i = 0; i < line.length; i += 1) {
      const ch = line[i];
      if (escaped) {
        escaped = false;
        continue;
      }
      if (inString) {
        if (ch === "\\") escaped = true;
        else if (ch === '"') inString = false;
        continue;
      }
      if (ch === "/" && line[i + 1] === "/") break;
      if (ch === '"') {
        inString = true;
        continue;
      }
      if (ch === "'") {
        if (line[i + 1] === "\\" && line[i + 3] === "'") {
          i += 3;
          continue;
        }
        if (line[i + 2] === "'" && line[i + 1] !== "'") {
          i += 2;
          continue;
        }
      }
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
      let inString = false;
      let escaped = false;
      let endIdx = -1;
      for (let i = m[0].length - 1; i < s.length; i += 1) {
        const ch = s[i];
        if (escaped) {
          escaped = false;
          continue;
        }
        if (inString) {
          if (ch === "\\") escaped = true;
          else if (ch === '"') inString = false;
          continue;
        }
        if (ch === '"') {
          inString = true;
          continue;
        }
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

  const stripTrailingLineComment = (text) => {
    let inString = false;
    let escaped = false;
    for (let i = 0; i < text.length; i += 1) {
      const ch = text[i];
      if (escaped) {
        escaped = false;
        continue;
      }
      if (inString) {
        if (ch === "\\") escaped = true;
        else if (ch === '"') inString = false;
        continue;
      }
      if (ch === '"') {
        inString = true;
        continue;
      }
      if (ch === "/" && text[i + 1] === "/") {
        return text.slice(0, i).trim();
      }
    }
    return text.trim();
  };

  const consumeCfgTestItem = (rest) => {
    const code = stripTrailingLineComment(rest);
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
    const trimmed = line.trim();

    if (skippingBlock) {
      updateDepth(line);
      if (braceDepth <= 0) {
        skippingBlock = false;
        braceDepth = 0;
      }
      continue;
    }

    if (pendingCfgTest) {
      if (!trimmed || trimmed.startsWith("//")) {
        continue;
      }
      const rest = stripLeadingAttributes(trimmed);
      if (!rest) {
        continue;
      }
      consumeCfgTestItem(rest);
      continue;
    }

    if (/^#\s*\[\s*cfg\s*\(\s*(?:test|all\s*\(\s*test\b)/.test(trimmed)) {
      const rest = stripLeadingAttributes(trimmed);
      consumeCfgTestItem(rest);
      continue;
    }

    out.push({ lineNumber: idx + 1, line });
  }
  return out;
}

function stripJsComments(source) {
  let out = "";
  let inSingle = false;
  let inDouble = false;
  let inTemplate = false;
  let inLineComment = false;
  let inBlockComment = false;
  let escaped = false;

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
      else if (inSingle && ch === "'") inSingle = false;
      else if (inDouble && ch === '"') inDouble = false;
      else if (inTemplate && ch === "`") inTemplate = false;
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
    if (ch === "'") inSingle = true;
    else if (ch === '"') inDouble = true;
    else if (ch === "`") inTemplate = true;
    out += ch;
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

export function extractRustStructFields(rustSource, structName) {
  const headerRe = new RegExp(`pub\\s+struct\\s+${structName}\\s*\\{`);
  const match = headerRe.exec(rustSource);
  if (!match) {
    throw new Error(`Could not find \`pub struct ${structName}\` in model.rs`);
  }
  let depth = 1;
  let i = match.index + match[0].length;
  let body = "";
  while (i < rustSource.length && depth > 0) {
    const ch = rustSource[i];
    if (ch === "{") depth += 1;
    else if (ch === "}") depth -= 1;
    if (depth > 0) body += ch;
    i += 1;
  }
  const fields = [];
  for (const line of body.split("\n")) {
    const trimmed = line.trim();
    if (!trimmed || trimmed.startsWith("//") || trimmed.startsWith("#[")) continue;
    const fieldMatch = /^pub\s+([a-zA-Z_][a-zA-Z0-9_]*)\s*:/.exec(trimmed);
    if (fieldMatch) {
      fields.push(snakeToCamel(fieldMatch[1]));
    }
  }
  return fields;
}

export function checkNotificationBoundaries(repoRoot = REPO_ROOT) {
  const violations = [];

  const rustSrcDir = join(repoRoot, "src-tauri", "src");
  const cratesDir = join(repoRoot, "crates");
  const cargoTomlPath = join(repoRoot, "src-tauri", "Cargo.toml");
  const capabilitiesDir = join(repoRoot, "src-tauri", "capabilities");
  const uiSrcDir = join(repoRoot, "ui", "src");
  const notifyModelPath = join(repoRoot, "crates", "ferryx-notify", "src", "model.rs");
  const wireVectorsPath = join(repoRoot, "contracts", "notification-wire-vectors.json");

  // Rule 1 & Rule 2 (Rust src & crates): OS adapters stay inside `src-tauri/src/notification/`
  // or `crates/ferryx-desktop-notify/src/` (plus macOS permission queries in
  // `crates/ferryx-notify/src/permission.rs`), and `tauri-plugin-notification` must not appear
  // anywhere in production Rust code.
  const rustRule1Patterns = [
    { name: "UNUserNotificationCenter", re: /\bUNUserNotificationCenter\b/ },
    { name: "notify_rust", re: /\bnotify_rust\b/ },
    { name: "apply_dock_badge_label", re: /\bapply_dock_badge_label\b/ },
    { name: "NotificationAudioPlayer::play", re: /\bNotificationAudioPlayer::play\b/ },
  ];
  const pluginRe = /\btauri[-_]plugin[-_]notification\b/;

  const scanRustFile = (file, displayPrefix, allowOsNotification) => {
    const prodLines = rustProductionLinesWithNumbers(readFileSync(file, "utf8"));
    for (const { lineNumber, line } of prodLines) {
      const trimmed = line.trim();
      if (trimmed.startsWith("//")) continue;
      if (pluginRe.test(trimmed)) {
        violations.push(
          `[Rule 2] ${displayPrefix}:${lineNumber}: forbidden tauri-plugin-notification reference: ${trimmed}`,
        );
      }
      if (!allowOsNotification) {
        for (const { name, re } of rustRule1Patterns) {
          if (re.test(trimmed)) {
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

  // Rule 5 (Wire parity): every field in NotificationSettings & AttentionItem must exist in
  // contracts/notification-wire-vectors.json.
  if (!existsSync(notifyModelPath)) {
    violations.push(`[Rule 5] missing crates/ferryx-notify/src/model.rs`);
  } else if (!existsSync(wireVectorsPath)) {
    violations.push(`[Rule 5] missing contracts/notification-wire-vectors.json`);
  } else {
    const modelSource = readFileSync(notifyModelPath, "utf8");
    const vectors = JSON.parse(readFileSync(wireVectorsPath, "utf8"));

    const settingsFields = extractRustStructFields(modelSource, "NotificationSettings");
    const wireSettings = vectors?.notificationSettings ?? {};
    for (const field of settingsFields) {
      if (!Object.hasOwn(wireSettings, field)) {
        violations.push(
          `[Rule 5] contracts/notification-wire-vectors.json missing NotificationSettings field \`${field}\``,
        );
      }
    }

    const itemFields = extractRustStructFields(modelSource, "AttentionItem");
    const wireItems = Array.isArray(vectors?.attentionSnapshot?.items)
      ? vectors.attentionSnapshot.items
      : [];
    if (wireItems.length === 0) {
      violations.push(
        `[Rule 5] contracts/notification-wire-vectors.json attentionSnapshot.items must not be empty`,
      );
    } else {
      for (const [idx, item] of wireItems.entries()) {
        for (const field of itemFields) {
          if (!Object.hasOwn(item, field)) {
            violations.push(
              `[Rule 5] contracts/notification-wire-vectors.json attentionSnapshot.items[${idx}] missing AttentionItem field \`${field}\``,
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
