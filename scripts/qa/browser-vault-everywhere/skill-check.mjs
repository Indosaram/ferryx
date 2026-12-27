// IS-14 verification helpers:
//   1. Extract EVERY `ferryx-cli ...` command from `src-tauri/resources/agent-skills/ferryx/SKILL.md`
//      (both fenced code blocks and inline backtick snippets).
//   2. Normalize placeholder tokens (`<host>`, `<id>`, `<url>`, `<agent>`, `[--flag]`, `a|b`) into
//      concrete probe argv arrays so each documented command can be verified against the real
//      `ferryx-cli` binary (confirming NONE answers unknown command / falls through to headless usage).
//   3. Validate the `ferryx-cli browser mcp` `tools/list` schema contract:
//      - EVERY advertised tool has an optional `host` string property in `inputSchema.properties`
//        (never in `inputSchema.required`).
//      - `browser_list` documents `"all"` in its `host` schema description.

import { readFileSync } from 'node:fs';
import path from 'node:path';

/** Patterns indicating a command was NOT recognized by `ferryx-cli`. */
export const UNKNOWN_COMMAND_PATTERNS = Object.freeze([
  /Ferryx CLI is running in headless mode/i,
  /\bunknown (?:command|subcommand|option|argument)\b/i,
  /\bunrecognized (?:subcommand|option|argument)\b/i,
  /\bunexpected argument\b/i,
  /\bnot a known command\b/i,
]);

/** Shell-like tokenizer keeping quoted strings together and stripping trailing `# comments`. */
export function tokenizeCommandLine(line) {
  const tokens = [];
  let current = '';
  let quote = null;
  for (let i = 0; i < line.length; i += 1) {
    const ch = line[i];
    if (quote) {
      if (ch === quote) quote = null;
      else current += ch;
      continue;
    }
    if (ch === '#') break;
    if (ch === '"' || ch === "'") {
      quote = ch;
      continue;
    }
    if (/\s/.test(ch)) {
      if (current.length > 0) {
        tokens.push(current);
        current = '';
      }
      continue;
    }
    current += ch;
  }
  if (current.length > 0) tokens.push(current);
  return tokens;
}

/**
 * Extracts every `ferryx-cli ...` command template from markdown text (fenced blocks + inline
 * backtick code spans). Preserves line numbers and deduplicates identical normalized templates.
 */
export function extractSkillCliCommands(markdown) {
  const lines = String(markdown ?? '').split(/\r?\n/);
  const found = [];
  const seen = new Set();
  let inFence = false;

  const pushCommand = (raw, lineNumber, source) => {
    const trimmed = raw.trim().replace(/[.,;:]+$/, '');
    if (!trimmed.startsWith('ferryx-cli ')) return;
    // Strip trailing prose inside inline code like `ferryx-cli browser ...` ellipsis examples.
    const tokens = tokenizeCommandLine(trimmed);
    if (tokens.length < 2) return;
    const key = tokens.join(' ');
    if (seen.has(key)) return;
    seen.add(key);
    found.push({ line: lineNumber, source, raw: trimmed, tokens });
  };

  for (let idx = 0; idx < lines.length; idx += 1) {
    const line = lines[idx];
    const lineNumber = idx + 1;
    if (/^\s*```/.test(line)) {
      inFence = !inFence;
      continue;
    }
    if (inFence) {
      if (/^\s*ferryx-cli\s+/.test(line)) {
        pushCommand(line, lineNumber, 'fence');
      }
      continue;
    }
    // Inline code spans outside fences
    const regex = /`([^`]+)`/g;
    let match;
    while ((match = regex.exec(line)) !== null) {
      const span = match[1].trim();
      if (span.startsWith('ferryx-cli ')) {
        pushCommand(span, lineNumber, 'inline');
      }
    }
  }

  return found;
}

/**
 * Expands a single documented command template into one or more concrete probe argv arrays
 * (without the leading `ferryx-cli` executable name).
 *
 * Handles:
 * - pipe-separated subcommand alternatives like `status|register|unregister`
 * - optional bracketed arguments `[--json]`, `[--host <id>]` (dropped for base command probe)
 * - parenthesized choice groups `(--option <n> | --text <t>)` (picks first branch)
 * - placeholder tokens (`<host>`, `<id>`, `<url>`, `<agent>`, etc.)
 * - ellipsis templates (`ferryx-cli browser ...` -> `['browser', '--help']` / `['browser', 'list']`)
 */
export function expandSkillCommandToProbes(tokens) {
  if (!Array.isArray(tokens) || tokens[0] !== 'ferryx-cli') return [];
  const rest = tokens.slice(1);
  if (rest.length === 0) return [];

  // Special-case multi-verb shorthand lines with differing arities in SKILL.md:
  // e.g. `ferryx-cli browser mcp status|register|unregister <agent|--all>`
  // and `ferryx-cli vault mcp list|install <agent>|uninstall <agent|--all>`
  const joinedRest = rest.join(' ');
  if (joinedRest.startsWith('browser mcp status|register|unregister')) {
    return [
      ['browser', 'mcp', 'status'],
      ['browser', 'mcp', 'register', 'claude'],
      ['browser', 'mcp', 'unregister', 'claude'],
    ];
  }
  if (joinedRest.startsWith('vault mcp list|install')) {
    return [
      ['vault', 'mcp', 'list'],
      ['vault', 'mcp', 'install', 'claude'],
      ['vault', 'mcp', 'uninstall', 'claude'],
    ];
  }

  // Handle wildcard ellipsis examples like `ferryx-cli browser ...`
  if (rest.includes('...')) {
    const prefix = rest.slice(0, rest.indexOf('...'));
    if (prefix.length === 0) return [['--help']];
    if (prefix[0] === 'browser') return [['browser', 'list']];
    return [[...prefix, '--help']];
  }

  // Strip optional `[...]` segments (supporting nested brackets like `[--command <cmd> [--arg <a>]...]`)
  // and pick first branch of `(...)` choice groups.
  const cleaned = [];
  let bracketDepth = 0;
  let parenDepth = 0;
  let skipUntilParenClose = false;
  for (let i = 0; i < rest.length; i += 1) {
    let tok = rest[i];
    const opens = (tok.match(/\[/g) ?? []).length;
    const closes = (tok.match(/\]/g) ?? []).length;

    if (bracketDepth === 0 && tok.startsWith('[')) {
      bracketDepth = Math.max(0, opens - closes);
      continue;
    }
    if (bracketDepth > 0) {
      bracketDepth = Math.max(0, bracketDepth + opens - closes);
      continue;
    }
    // Strip inline optional suffixes glued to a required token, e.g. `read,interact[,eval]` or `<a>[,<b>]`.
    if (opens > 0 && closes > 0) {
      tok = tok.replace(/\[[^\]]*\]/g, '');
      if (!tok) continue;
    }
    if (tok.startsWith('(')) {
      parenDepth += 1;
      skipUntilParenClose = false;
      tok = tok.slice(1);
      if (!tok) continue;
    }
    if (parenDepth > 0) {
      if (tok === '|') {
        skipUntilParenClose = true;
        continue;
      }
      if (tok.endsWith(')')) {
        const inner = tok.slice(0, -1);
        if (!skipUntilParenClose && inner) cleaned.push(inner);
        parenDepth = Math.max(0, parenDepth - 1);
        skipUntilParenClose = false;
        continue;
      }
      if (skipUntilParenClose) continue;
    }
    cleaned.push(tok);
  }

  // Expand pipe-separated verb tokens such as `status|register|unregister` or `list|install`
  let variants = [[]];
  for (const tok of cleaned) {
    if (tok.includes('|') && !tok.startsWith('<') && !tok.startsWith('--')) {
      const choices = tok.split('|').filter(Boolean);
      const next = [];
      for (const base of variants) {
        for (const choice of choices) {
          next.push([...base, choice]);
        }
      }
      variants = next;
    } else {
      for (const base of variants) base.push(tok);
    }
  }

  // Substitute angle-bracket placeholders with safe synthetic arguments.
  const substitute = (tok, index, arr) => {
    const prev = arr[index - 1] ?? '';
    if (tok === '<host>:<path>') return 'qa-probe-host:/tmp/qa-probe-src';
    if (tok === '<host>') return 'qa-probe-host';
    if (tok === '<group>') return 'capabilities';
    if (tok === '<command>') return 'browser';
    if (tok === '<session>') return 'qa-probe-session';
    if (tok === '<text>' || tok === '<label>' || tok === '<name>' || tok === '<query>' || tok === '<s>') {
      return 'qa-probe';
    }
    if (tok === '<id>' || tok === '<email-id>' || tok === '<queued-send-id>' || tok === '<handle>' || tok === '<grant>') {
      return 'qa-probe-id';
    }
    if (tok === '<n>' || tok === '<rev>' || tok === '<g>' || tok === '<index|browser-id>') {
      return '1';
    }
    if (tok === '<url>') return 'http://127.0.0.1:1/probe';
    if (tok === '<dir>' || tok === '<path>' || tok === '<file>') return '/tmp/qa-probe';
    if (tok === '<ref>') return 'e1';
    if (tok === '<key>') return 'Enter';
    if (tok === '<secret>') return 'FXS1-AAAAA-BBBBB-CCCCC-DDDDD-EEEEE-FFFFF-GGGGG-HHHH';
    if (tok === '<purpose>') return 'browser:http://127.0.0.1:1';
    if (tok === '<VAR>') return 'QA_PROBE_VAR';
    if (tok === '<METHOD>') return 'GET';
    if (tok === '<browser.tool>') return 'browser.screenshot';
    if (tok === '<p>') return 'daytona';
    if (tok === '<a>' || tok === '<a>[,<b>]') return 'qa-probe@example.invalid';
    if (tok === '<cmd...>') return 'true';
    if (tok.startsWith('<') && tok.endsWith('>')) {
      const inner = tok.slice(1, -1);
      if (inner.includes('|')) {
        const first = inner.split('|')[0];
        return first === '--all' ? 'claude' : first;
      }
      if (prev === '--until') return 'idle';
      return 'qa-probe';
    }
    return tok;
  };

  return variants.map((variant) => variant.map(substitute));
}

/**
 * Checks whether a CLI probe output indicates an unrecognized/unknown command rather than a
 * valid command that was parsed and then refused due to runtime state (no daemon, unknown host,
 * missing pairing, etc.).
 */
export function isUnknownCommandOutput(probeResult) {
  const combined = `${probeResult?.stdout ?? ''}\n${probeResult?.stderr ?? ''}`;
  for (const pattern of UNKNOWN_COMMAND_PATTERNS) {
    if (pattern.test(combined)) return true;
  }
  return false;
}

/**
 * Validates the MCP `tools/list` response from `ferryx-cli browser mcp`:
 * - Every tool has `inputSchema.type === 'object'`
 * - Every tool defines optional `inputSchema.properties.host` of type `'string'` (NOT in `required`)
 * - `browser_list` exists and its `host` description documents `"all"`
 */
export function validateBrowserMcpToolsSchema(tools) {
  const errors = [];
  if (!Array.isArray(tools) || tools.length === 0) {
    return { ok: false, toolCount: 0, errors: ['tools/list returned no tools'] };
  }

  let hasBrowserList = false;
  let browserListDocumentsAll = false;

  for (const tool of tools) {
    const name = String(tool?.name ?? '(unnamed)');
    const schema = tool?.inputSchema;
    if (!schema || schema.type !== 'object') {
      errors.push(`${name}: inputSchema.type is not "object"`);
      continue;
    }
    const props = schema.properties;
    if (!props || typeof props !== 'object') {
      errors.push(`${name}: missing inputSchema.properties`);
      continue;
    }
    const hostProp = props.host;
    if (!hostProp || hostProp.type !== 'string') {
      errors.push(`${name}: missing string inputSchema.properties.host`);
      continue;
    }
    const required = Array.isArray(schema.required) ? schema.required : [];
    if (required.includes('host')) {
      errors.push(`${name}: host must be optional, not required`);
    }
    if (name === 'browser_list') {
      hasBrowserList = true;
      if (/\ball\b/i.test(String(hostProp.description ?? ''))) {
        browserListDocumentsAll = true;
      } else {
        errors.push('browser_list: host property description does not document "all"');
      }
    }
  }

  if (!hasBrowserList) {
    errors.push('tools/list is missing browser_list');
  }

  return {
    ok: errors.length === 0,
    toolCount: tools.length,
    hasBrowserList,
    browserListDocumentsAll,
    errors,
  };
}

/** Loads `src-tauri/resources/agent-skills/ferryx/SKILL.md` from `repoRoot`. */
export function readSkillMarkdown(repoRoot) {
  const skillPath = path.join(repoRoot, 'src-tauri', 'resources', 'agent-skills', 'ferryx', 'SKILL.md');
  return { skillPath, text: readFileSync(skillPath, 'utf8') };
}
