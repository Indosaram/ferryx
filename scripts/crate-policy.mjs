#!/usr/bin/env bun
// Which crates the fleet tests, derived from the tree, and the dependency edges that must not exist.
//   bun scripts/crate-policy.mjs      fails on an untested crate or a forbidden edge
import { existsSync, readFileSync } from "node:fs";
import { dirname, join, relative, resolve } from "node:path";

// Crates with tests that cannot run on Linux: manifest -> why. None today.
export const NOT_ON_LINUX = {};

const WINDOW = ["wgpu", "winit", "raw-window-handle", "tauri"];
// [crate directory under the repository, package names it must never reach, why]
export const FORBIDDEN = [
  ["crates/ferryx-terminal", ["ferryx-native-terminal"], "the terminal backend and the renderer share only ferryx-terminal-types"],
  ["crates/ferryx-native-terminal", ["ferryx-terminal"], "the terminal backend and the renderer share only ferryx-terminal-types"],
  ["crates/ferryx-native-vt", [...WINDOW, "ferryx-native-terminal"], "the VT engine is GPU and window free"],
  ["crates/ferryx-browser", ["tauri"], "the browser core is engine independent"],
  ["crates/ferryx-ptykeeper", ["ferryx", "tauri"], "the keeper binary never links the app"],
  ["crates/ferryx-account", ["ferryx", "tauri", "ferryx-daemon-client", "ferryx-terminal", "ferryx-native-vt"], "the account server never pulls the app, UI, daemon client, or terminal stack"],
  ["crates/ferryx-relay", ["ferryx", "tauri", "ferryx-daemon-client", "ferryx-terminal", "ferryx-native-vt"], "the relay server never pulls the app, UI, daemon client, or terminal stack"],
  ["crates/ferryx-push", ["ferryx", "tauri", "ferryx-account", "ferryx-relay"], "the push transports are shared by the app and the relay and depend on neither"],
  ["crates/ferryx-relay", ["ferryx-mail-seal", "ferryx-mail-watch"], "the relay forwards sealed mail passwords and must not be able to open them"],
  ["crates/ferryx-mail-watch", ["ferryx", "tauri", "ferryx-account", "ferryx-relay"], "the mail watcher holds passwords on its own host and links neither the app nor the relay"],
  ["crates/ferryx-mail-seal", ["ferryx", "tauri", "ferryx-account", "ferryx-relay"], "the phone and the watcher share only the envelope"],
  ["crates/ferryx-cli", [...WINDOW, "ferryx-account", "ferryx-relay", "ferryx-native-terminal", "ferryx-browser-desktop"], "the CLI crate stays headless and free of GUI or server crates"],
  ["src-tauri", ["ferryx-account", "ferryx-relay"], "production src-tauri shares contracts via ferryx-remote-core; server crates are dev-dependencies only"],
  ["crates/ferryx-hub-core", ["ferryx-hub-work", "ferryx-hub-policy", "ferryx-hub-lanes", "ferryx-hub-supervisor", "ferryx-hub-chat", "ferryx-hub-ops", "ferryx-hub-voice", "ferryx-hub-sync", "ferryx-hub-engine", "ferryx-hub-checkpoint", "ferryx-hub-agent", "ferryx-hub-http", "ferryx-hub"], "ferryx-hub-core is the hub foundation layer"],
  ["crates/ferryx-hub-work", ["ferryx-hub-policy", "ferryx-hub-lanes", "ferryx-hub-supervisor", "ferryx-hub-chat", "ferryx-hub-ops", "ferryx-hub-voice", "ferryx-hub-sync", "ferryx-hub-engine", "ferryx-hub-checkpoint", "ferryx-hub-agent", "ferryx-hub-http", "ferryx-hub"], "ferryx-hub-work sits between ferryx-hub-core and ferryx-hub-policy"],
  ["crates/ferryx-hub-voice", ["ferryx-hub-policy", "ferryx-hub-lanes", "ferryx-hub-supervisor", "ferryx-hub-chat", "ferryx-hub-ops", "ferryx-hub-sync", "ferryx-hub-engine", "ferryx-hub-checkpoint", "ferryx-hub-agent", "ferryx-hub-http", "ferryx-hub"], "ferryx-hub-voice sits below engine, sync, checkpoint, agent, and http"],
  ["crates/ferryx-hub-sync", ["ferryx-hub-policy", "ferryx-hub-lanes", "ferryx-hub-supervisor", "ferryx-hub-chat", "ferryx-hub-ops", "ferryx-hub-voice", "ferryx-hub-engine", "ferryx-hub-checkpoint", "ferryx-hub-agent", "ferryx-hub-http", "ferryx-hub"], "ferryx-hub-sync sits below engine, voice, checkpoint, agent, and http"],
  ["crates/ferryx-hub-policy", ["ferryx-hub-voice", "ferryx-hub-lanes", "ferryx-hub-supervisor", "ferryx-hub-chat", "ferryx-hub-ops", "ferryx-hub-engine", "ferryx-hub-sync", "ferryx-hub-checkpoint", "ferryx-hub-agent", "ferryx-hub-http", "ferryx-hub"], "ferryx-hub-policy sits on ferryx-hub-core and reaches the layers above through its ports"],
  ["crates/ferryx-hub-lanes", ["ferryx-hub-voice", "ferryx-hub-supervisor", "ferryx-hub-chat", "ferryx-hub-ops", "ferryx-hub-engine", "ferryx-hub-sync", "ferryx-hub-checkpoint", "ferryx-hub-agent", "ferryx-hub-http", "ferryx-hub"], "ferryx-hub-lanes sits on ferryx-hub-policy and reaches the layers above through its ports"],
  ["crates/ferryx-hub-supervisor", ["ferryx-hub-voice", "ferryx-hub-chat", "ferryx-hub-ops", "ferryx-hub-engine", "ferryx-hub-sync", "ferryx-hub-checkpoint", "ferryx-hub-agent", "ferryx-hub-http", "ferryx-hub"], "ferryx-hub-supervisor sits below the messengers and the scheduled jobs"],
  ["crates/ferryx-hub-chat", ["ferryx-hub-ops", "ferryx-hub-engine", "ferryx-hub-sync", "ferryx-hub-checkpoint", "ferryx-hub-agent", "ferryx-hub-http", "ferryx-hub"], "ferryx-hub-chat and ferryx-hub-ops are siblings that compile in parallel"],
  ["crates/ferryx-hub-ops", ["ferryx-hub-voice", "ferryx-hub-chat", "ferryx-hub-engine", "ferryx-hub-sync", "ferryx-hub-checkpoint", "ferryx-hub-agent", "ferryx-hub-http", "ferryx-hub"], "ferryx-hub-chat and ferryx-hub-ops are siblings that compile in parallel"],
  ["crates/ferryx-hub-engine", ["ferryx-hub-sync", "ferryx-hub-checkpoint", "ferryx-hub-agent", "ferryx-hub-http", "ferryx-hub"], "ferryx-hub-engine sits below checkpoint, agent, http, and the hub facade"],
  ["crates/ferryx-hub-checkpoint", ["ferryx-hub-agent", "ferryx-hub-http", "ferryx-hub"], "ferryx-hub-checkpoint sits below http and independent of agent"],
  ["crates/ferryx-hub-agent", ["ferryx-hub-checkpoint", "ferryx-hub-http", "ferryx-hub"], "ferryx-hub-agent sits below http and independent of checkpoint"],
  ["crates/ferryx-hub-http", ["ferryx-hub"], "ferryx-hub-http sits below the thin ferryx-hub facade"],
];

const TEST = /#\[(tokio::)?test\b/;

// Every crates/<name> holding a Rust test, as manifest paths.
export function testedCrates(files, read) {
  const roots = new Set(files.filter(f => /^crates\/[^/]+\/Cargo\.toml$/.test(f)).map(dirname));
  const tested = new Set();
  for (const f of files) {
    const root = f.split("/").slice(0, 2).join("/");
    if (f.endsWith(".rs") && roots.has(root) && !tested.has(root) && TEST.test(read(f))) tested.add(root);
  }
  return [...tested].sort().map(d => `${d}/Cargo.toml`);
}

// The names a crate reaches through normal and build dependencies, following path dependencies.
export function reached(dir, seen = new Set(), names = new Set()) {
  const file = join(dir, "Cargo.toml");
  if (seen.has(resolve(dir)) || !existsSync(file)) return names;
  seen.add(resolve(dir));
  const toml = Bun.TOML.parse(readFileSync(file, "utf8"));
  for (const table of [toml, ...Object.values(toml.target ?? {})]) {
    for (const deps of [table.dependencies, table["build-dependencies"]]) {
      for (const [key, spec] of Object.entries(deps ?? {})) {
        names.add(spec.package ?? key);
        if (spec.path) reached(join(dir, spec.path), seen, names);
      }
    }
  }
  return names;
}

export function forbiddenEdges(root, rules = FORBIDDEN) {
  return rules.flatMap(([dir, banned, why]) => {
    const names = reached(join(root, dir));
    return banned.filter(n => names.has(n)).map(n => `${dir} must not depend on ${n}: ${why}`);
  });
}

// Crates absorbed into Ferryx are their own source: none names another repository as its source,
// the field tools read as the place a crate comes from (decision 10, B2-6).
export const FERRYX_REPOSITORY = "https://github.com/Indosaram/ferryx";
export function outsideSources(root, files) {
  return files
    .filter(f => /^crates\/[^/]+\/Cargo\.toml$/.test(f))
    .flatMap(f => {
      const repository = Bun.TOML.parse(readFileSync(join(root, f), "utf8")).package?.repository;
      return repository && repository !== FERRYX_REPOSITORY ? [`${f} names ${repository} as its source`] : [];
    });
}

const WORK_STATE_TABLES = [
  "supervisor_goals",
  "supervisor_dispatches",
  "supervisor_goal_runs",
  "supervisor_waits",
  "work_blocks",
  "work_outbox",
];

// The work-state SQL allowed outside crates/ferryx-hub-work: path -> why, and each "table.column"
// it writes, as spelled in the statement. Every other match is refused.
export const WORK_STATE_SQL_EXCEPTIONS = {
  "crates/ferryx-hub-checkpoint/src/checkpoint.rs": {
    reason: "rewrites host_id columns in the exported copy",
    columns: ["{table}.host_id"],
  },
  "crates/ferryx-hub-checkpoint/src/checkpoint_import.rs": {
    reason: "rewrites host_id columns on imported tables",
    columns: ["{table}.host_id"],
  },
  "crates/ferryx-hub-core/src/outbound_redact.rs": {
    reason: "masks secrets in stored text columns",
    columns: ["{table}.{column}"],
  },
  "crates/ferryx-hub-http/src/import.rs": {
    reason: "copies the legacy gateway's tables and lanes, whose status moves only without a goal",
    columns: ["lanes.status", "{table}.{list}", "{table}.{set}"],
  },
  "crates/ferryx-hub-lanes/src/lanes/state.rs": {
    reason: "moves lanes.status only for lanes without a goal",
    columns: ["lanes.claim_retries", "lanes.status", "lanes.updated_at"],
  },
  "crates/ferryx-hub-lanes/src/supervisor/store/identity.rs": {
    reason: "rewrites owner_principal when the owner identity changes",
    columns: ["{}.owner_principal"],
  },
  "crates/ferryx-hub-supervisor/src/supervisor/completion.rs": {
    reason: "writes the text shown to the owner",
    columns: ["supervisor_goals.state_detail"],
  },
  "crates/ferryx-hub-supervisor/src/supervisor/dispatcher.rs": {
    reason: "writes a time shown to the owner only",
    columns: ["supervisor_dispatches.accepted_at"],
  },
  "crates/ferryx-hub-supervisor/src/supervisor/request.rs": {
    reason: "writes the text shown to the owner and the checker's retry backoff",
    columns: ["supervisor_goals.state_detail", "supervisor_goals.verify_judge_failures", "supervisor_goals.verify_judge_retry_at_ms", "supervisor_goals.verify_judge_first_failed_at_ms", "supervisor_goals.verify_judge_alerted_at_ms"],
  },
  "crates/ferryx-hub-supervisor/src/supervisor/run_queue.rs": {
    reason: "writes run columns no decision reads",
    columns: ["supervisor_goal_runs.queued_reason", "supervisor_goal_runs.pane_conversation"],
  },
  "crates/ferryx-hub-supervisor/src/supervisor/wakes.rs": {
    reason: "writes the wake judge's retry backoff",
    columns: ["supervisor_goals.wake_judge_retry_at_ms", "supervisor_goals.wake_judge_failures"],
  },
};

const WORK_SQL_PATTERNS = [
  new RegExp(
    `\\b(?:INSERT\\s+(?:OR\\s+\\w+\\s+)?INTO|REPLACE\\s+INTO|UPDATE(?:\\s+OR\\s+\\w+)?|DELETE\\s+FROM)\\s+(?:${WORK_STATE_TABLES.join("|")})\\b`,
    "gi",
  ),
  /\bUPDATE(?:\s+OR\s+\w+)?\s+lanes\s+SET\b(?:(?!\bWHERE\b)[^;])*?\bstatus\s*=/gi,
  /\b(?:INSERT\s+(?:OR\s+\w+\s+)?|REPLACE\s+)INTO\s+lanes\b/gi,
  // A table named at run time, the verb possibly too. Upper case only: `Event::Update {` is Rust.
  /(?:\bUPDATE(?:\s+OR\s+\w+)?|"\{\w+\})\s+\{\w*\}\s+SET\b/g,
  /\b(?:INSERT(?:\s+OR\s+\w+)?|REPLACE)\s+INTO\s+\{\w*\}/g,
];

function isWorkSqlCheckedFile(file) {
  if (!file.endsWith(".rs")) return false;
  if (!file.startsWith("crates/") && !file.startsWith("src-tauri/")) return false;
  if (file.startsWith("crates/ferryx-hub-work/")) return false;
  if (/(^|\/)(?:migrations|tests)\//.test(file)) return false;
  if (/(^|\/)(?:tests|[^/]+_tests)\.rs$/.test(file)) return false;
  return true;
}

// Blank out // comments and #[cfg(test)] items while keeping every newline in place.
function stripCommentsAndCfgTest(source) {
  const out = Array.from(source);
  const len = source.length;
  const blank = (from, to) => {
    for (let k = from; k < to; k++) if (out[k] !== "\n") out[k] = " ";
  };
  let i = 0;
  let skippingCfgTest = false;
  let braceDepth = 0;
  let enteredBlock = false;

  while (i < len) {
    const ch = source[i];
    // Raw string literal: r"..." or r#"..."#
    if (ch === "r" && (source[i + 1] === '"' || source[i + 1] === "#")) {
      let hashes = 0;
      let j = i + 1;
      while (j < len && source[j] === "#") {
        hashes++;
        j++;
      }
      if (source[j] === '"') {
        const endSeq = `"${"#".repeat(hashes)}`;
        const end = source.indexOf(endSeq, j + 1);
        const stop = end === -1 ? len : end + endSeq.length;
        if (skippingCfgTest) blank(i, stop);
        i = stop;
        continue;
      }
    }
    // Normal string literal
    if (ch === '"') {
      let j = i + 1;
      while (j < len) {
        if (source[j] === "\\") {
          j += 2;
          continue;
        }
        if (source[j] === '"') {
          j++;
          break;
        }
        j++;
      }
      if (skippingCfgTest) blank(i, j);
      i = j;
      continue;
    }
    // Line comment
    if (ch === "/" && source[i + 1] === "/") {
      const nl = source.indexOf("\n", i);
      const stop = nl === -1 ? len : nl;
      blank(i, stop);
      i = stop;
      continue;
    }
    // Block comment
    if (ch === "/" && source[i + 1] === "*") {
      let depth = 1;
      let j = i + 2;
      while (j < len && depth > 0) {
        if (source[j] === "/" && source[j + 1] === "*") {
          depth++;
          j += 2;
        } else if (source[j] === "*" && source[j + 1] === "/") {
          depth--;
          j += 2;
        } else {
          j++;
        }
      }
      blank(i, j);
      i = j;
      continue;
    }
    // Detect #[cfg(test)]
    if (!skippingCfgTest && ch === "#" && source.slice(i, i + 12) === "#[cfg(test)]") {
      skippingCfgTest = true;
      braceDepth = 0;
      enteredBlock = false;
      blank(i, i + 12);
      i += 12;
      continue;
    }
    if (skippingCfgTest) {
      if (ch === "{") {
        braceDepth++;
        enteredBlock = true;
      } else if (ch === "}") {
        braceDepth--;
        if (enteredBlock && braceDepth <= 0) {
          blank(i, i + 1);
          skippingCfgTest = false;
          i++;
          continue;
        }
      } else if (ch === ";" && !enteredBlock) {
        blank(i, i + 1);
        skippingCfgTest = false;
        i++;
        continue;
      }
      blank(i, i + 1);
    }
    i++;
  }
  return out.join("");
}

function normalizeSqlLines(source) {
  return source
    .replace(/\\(\r?\n)/g, " $1")
    .replace(/"[\s,]*"/g, m => m.replace(/[^\n]/g, " "));
}

// The comma-separated parts of a SET or column list: up to WHERE, the end of the string literal
// or the parenthesis that closes the list.
function listItems(text) {
  const items = [""];
  let depth = 0;
  let quoted = false;
  for (let i = 0; i < text.length; i++) {
    const ch = text[i];
    if (ch === "'") quoted = !quoted;
    else if (!quoted) {
      if (ch === '"' || (depth === 0 && (ch === ")" || /^\sWHERE\b/i.test(text.slice(i, i + 7))))) break;
      if (ch === "(") depth++;
      else if (ch === ")") depth--;
      else if (ch === "," && depth === 0) {
        items.push("");
        continue;
      }
    }
    items[items.length - 1] += ch;
  }
  return items.map(item => item.split("=")[0].trim()).filter(Boolean);
}

// The "table.column" names a matched statement writes; "table.*" when it names none.
function writtenColumns(match, rest) {
  const words = match.trim().split(/\s+/);
  const set = /\bSET\b/i.exec(match + rest);
  let table;
  let columns = [];
  if (/^(?:INSERT|REPLACE)\b/i.test(match)) {
    table = words.at(-1);
    const list = /^\s*\(/.exec(rest);
    if (list) columns = listItems(rest.slice(list[0].length));
    const upsert = /^[^"]*?\bDO\s+UPDATE\s+SET\b/i.exec(rest);
    if (upsert) columns.push(...listItems(rest.slice(upsert[0].length)));
  } else if (/^DELETE\b/i.test(match)) {
    table = words.at(-1);
  } else {
    table = /([\w{}]+)\s+SET\b/i.exec(match + rest)?.[1] ?? words.at(-1);
    if (set) columns = listItems((match + rest).slice(set.index + set[0].length));
  }
  return (columns.length ? columns : ["*"]).map(column => `${table}.${column}`);
}

export function workStateSqlViolations(
  files,
  read,
  exceptions = WORK_STATE_SQL_EXCEPTIONS,
) {
  const problems = [];
  const used = new Set();

  for (const file of files) {
    if (!isWorkSqlCheckedFile(file)) continue;
    const text = normalizeSqlLines(stripCommentsAndCfgTest(read(file)));
    const allowed = exceptions[file]?.columns ?? [];
    for (const pattern of WORK_SQL_PATTERNS) {
      pattern.lastIndex = 0;
      let match;
      while ((match = pattern.exec(text)) !== null) {
        let written = writtenColumns(match[0], text.slice(match.index + match[0].length));
        // A lane row is no work state by itself; its status is.
        if (/INTO\s+lanes$/i.test(match[0])) written = written.filter(column => ["lanes.status", "lanes.*"].includes(column));
        const refused = written.filter(column => !allowed.includes(column));
        for (const column of written) used.add(`${file} ${column}`);
        if (refused.length === 0) continue;
        const line = text.slice(0, match.index).split("\n").length;
        const snippet = match[0].replace(/\s+/g, " ").trim();
        problems.push(`${file}:${line}: forbidden work-state SQL (${snippet}) writes ${refused.join(", ")}`);
      }
    }
  }

  for (const [file, { columns }] of Object.entries(exceptions)) {
    for (const column of columns) {
      if (!used.has(`${file} ${column}`)) problems.push(`${file}:1: stale work-state SQL exception (${column})`);
    }
  }
  return problems;
}

export function treeFiles(root, paths = ["crates"]) {
  const p = Bun.spawnSync(["git", "ls-files", ...paths], { cwd: root });
  if (p.exitCode) throw new Error(p.stderr.toString());
  return p.stdout.toString().split("\n").filter(Boolean);
}

if (import.meta.main) {
  const root = resolve(import.meta.dir, "..");
  const { jobList } = await import("./test-fleet/fleet.mjs");
  const files = treeFiles(root);
  const allRsScope = treeFiles(root, ["crates", "src-tauri"]);
  const read = f => readFileSync(join(root, f), "utf8");
  const crates = testedCrates(files, read);
  const run = jobList({ os: "linux", shards: 1, gha: true, crates }).map(j => j.cmd ?? "").join("\n");
  const problems = [
    ...crates.filter(m => !NOT_ON_LINUX[m] && !run.includes(`--manifest-path ${relative(".", m)} `)).map(m => `${m} has tests and no fleet job`),
    ...forbiddenEdges(root),
    ...outsideSources(root, files),
    ...workStateSqlViolations(allRsScope, read),
  ];
  for (const p of problems) console.log(`crate-policy: ${p}`);
  console.log(`crate-policy: ${crates.length} crates with tests, ${problems.length} problem(s)`);
  process.exit(problems.length ? 1 : 0);
}
