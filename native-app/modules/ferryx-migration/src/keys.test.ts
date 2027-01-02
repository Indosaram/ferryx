import { existsSync, readFileSync, statSync } from "node:fs";
import { dirname, join, relative } from "node:path";
import ts from "typescript";

const REPOSITORY = join(__dirname, "../../../..");
const UI = join(REPOSITORY, "ui/src");
const KEYS = join(REPOSITORY, "crates/ferryx-mobile-ffi/src/upgrade_store/keys.json");

type KeyList = { exported: { key?: string; prefix?: string }[]; excluded: Record<string, string[]> };
const list = JSON.parse(readFileSync(KEYS, "utf8")) as KeyList;

/** Names that look like storage keys and are events, database names, classes or key fragments. */
const NOT_STORAGE = new Set([
  "ferryx:voice-settings-changed",
  "ferryx:terminal-dictation-paste",
  "ferryx:toggle-chat-dictation",
  "ferryx:browser-design-element-picked",
  "ferryx:external-chrome-auth-wall",
  "orca:terminal-settings",
  "rorca.",
  "orca.",
  "maho-*",
  "ferryx.mail.*",
  "ferryx:browser-history",
  "ferryx:browser-settings",
  "ferryx:supervisor-setup-dismissed",
  "ferryx:account-session",
  "ferryx:browser-shortcut",
  "ferryx:browser-tab-shortcut",
  "ferryx:browser-shortcut-requested",
  "ferryx:inbound-url",
  "ferryx:browser-sign-in-handoff",
  "ferryx.browser.registry.v1\0",
  "ferryx.account",
  "ferryx.account.attachKey",
  "ferryx.themeBackgrounds",
  "ferryx:theme-backgrounds",
  "ferryx:appearance-settings",
  "ferryx-pane-chat-preferences",
  "ferryx_remote_direct_candidates",
  "ferryx:mail-open-settings",
  "maho-rbc-wrap",
  "maho-translation-config-changed",
  "maho-toolbar-config-changed",
  "maho-saved-searches-changed",
  "ferryx.*",
  "ferryx.lanes.holder-retry",
  "ferryx:session-interacted",
  "orca-lite",
  "ferryx:general-settings",
  "ferryx:sidebar-show-worktrees",
  "ferryx.lanes.order-flush",
  "ferryx:shortcut-overrides",
  "ferryx:shortcut-preset",
  "ferryx:notifications:settings-changed",
  "ferryx.s.",
  "ferryx.m.",
  "ferryx.ba.",
  "ferryx.bp.",
  "ferryx.sc.",
  "ferryx.sg.",
  "ferryx.sys.",
  "ferryx:mail-compose-mailto",
  "ferryx:mail-select-email",
  "maho-adjust-tone",
  "maho-email-link",
  "maho-mail-popout",
  "maho-suspicious-link",
  "ferryx.mail.alert-owner",
  "ferryx:open-settings",
  "ferryx:open-browser-url",
  "ferryx:browser-engine-changed",
  "ferryx:live-voice-event",
  "ferryx:open-file-preview",
  "ferryx:terminal-file-link-actions",
  "ferryx:terminal-link-actions",
  "ferryx:window-focused",
  "ferryx:preview-ticket-needed",
  "ferryx:agent-accounts-changed",
  "ferryx:agent-accounts",
  "ferryx:open-pane",
  "ferryx:native-open-url",
  "ferryx:screen-capture-changed",
  "ferryx://menu-action",
  "ferryx://cite/",
]);

function resolveImport(from: string, specifier: string): string | null {
  const base = specifier.startsWith(".") ? join(dirname(from), specifier)
    : specifier.startsWith("@/") ? join(UI, specifier.slice(2))
      : specifier.startsWith("@ferryx/remote-core/") ? join(REPOSITORY, "packages/remote-core/src", specifier.slice(20))
        : null;
  if (!base) return null;
  return [base, `${base}.ts`, `${base}.tsx`, join(base, "index.ts"), join(base, "index.tsx")]
    .find((file) => /\.tsx?$/.test(file) && existsSync(file) && statSync(file).isFile()) ?? null;
}

/** Every text in the phone app's source that starts like a storage key, with the files it is in. */
function keyLikeTexts(): Map<string, Set<string>> {
  const texts = new Map<string, Set<string>>();
  const waiting = [join(UI, "remote/RemoteApp.tsx")];
  const seen = new Set(waiting);
  for (let file = waiting.pop(); file; file = waiting.pop()) {
    const path = file;
    const source = ts.createSourceFile(path, readFileSync(path, "utf8"), ts.ScriptTarget.Latest, true,
      path.endsWith("x") ? ts.ScriptKind.TSX : ts.ScriptKind.TS);
    const visit = (node: ts.Node): void => {
      const text = ts.isStringLiteralLike(node) || ts.isTemplateHead(node) ? node.text : null;
      const parent = node.parent;
      const isImport = text !== null && parent
        && (ts.isImportDeclaration(parent) || ts.isExportDeclaration(parent)
          || (ts.isCallExpression(parent) && parent.expression.kind === ts.SyntaxKind.ImportKeyword));
      if (isImport) {
        const target = resolveImport(path, text);
        if (target && !seen.has(target)) {
          seen.add(target);
          waiting.push(target);
        }
      } else if (text !== null && /^(?:(?:ferryx|rorca|orca)[._:]|maho-)\S*$/.test(text)) {
        texts.set(text, (texts.get(text) ?? new Set()).add(relative(REPOSITORY, path)));
      }
      ts.forEachChild(node, visit);
    };
    visit(source);
  }
  expect(seen.size).toBeGreaterThan(300);
  return texts;
}

const exported = list.exported.map(({ key, prefix }) => key ?? `${prefix}*`);
const excluded = Object.values(list.excluded).flat();
const covers = (rule: string, text: string): boolean =>
  rule.endsWith("*") ? text.startsWith(rule.slice(0, -1)) : text === rule;

describe("the list of keys that move to the new app", () => {
  const texts = keyLikeTexts();

  it("decides about every key the phone app's source names", () => {
    const undecided = [...texts]
      .filter(([text]) => !NOT_STORAGE.has(text) && ![...exported, ...excluded].some((rule) => covers(rule, text)))
      .map(([text, files]) => `${text} (${[...files].join(", ")})`);
    // Add a new key to keys.json: to "exported" when the user would miss it, else to "excluded".
    expect(undecided).toEqual([]);
  });

  it("names no key twice", () => {
    expect(new Set(exported).size).toBe(exported.length);
    expect(excluded.filter((rule) => exported.includes(rule))).toEqual([]);
  });

  it("exports only keys the source still names", () => {
    // Composed in the source: `${SUPERVISOR_BOT_KEY}.last`, `${TOKEN_KEY}_${hostId}` and the database records.
    const composed = new Set(["ferryx_remote_token_account", "ferryx.supervisor.bot.last"]);
    const gone = exported.filter((rule) => !composed.has(rule) && !rule.startsWith("idb:")
      && ![...texts.keys()].some((text) => covers(rule, text)));
    expect(gone).toEqual([]);
  });
});
