//! `ferryx-cli api list | describe <group>`: a static, machine-readable catalogue of the
//! user-facing top-level command groups, so agents do not have to parse usage text.
//!
//! Each entry mirrors its group's real parser. A group that is invoked without a sub-verb
//! (`open`, `up`, `mcp`) has one subcommand with the empty name `""`. Multi-word sub-verbs
//! (`goal set`, `cron model`) are named with a single space between the words.
use serde_json::{json, Value};

/// Version of the `ferryx-cli` binary embedded at compile time.
pub const CLI_VERSION: &str = env!("FERRYX_APP_VERSION");

/// Schema version for `api list` and `api describe` JSON payloads.
pub const CATALOG_SCHEMA_VERSION: u32 = 2;

/// Every user-facing top-level group `ferryx-cli` dispatches on `args[1]`: the ones `ferryx` also
/// offers in `cli/dispatch.rs`, the rest in `bin/cli.rs`.
///
/// Deliberately excluded (not command groups): `--version`/`-V`/`version` (prints the
/// version line), `--help`/`-h`/`help` (prints usage), `--daemon` (headless daemon), the Windows
/// `--daemon-supervisor` watchdog, `rd-host`/`rd-bridge` internal modes, and the internal ssh
/// supervisor / askpass helper modes entered through environment.
pub const CLI_GROUPS: &[&str] = &[
    "agents",
    "supervisor",
    "hub",
    "core-tools",
    "mcp",
    "open",
    "up",
    "service",
    "daemon",
    "account",
    "vault",
    "browser",
    "pair",
    "direct-trust",
    "direct",
    "join",
    "remote",
    "session",
    "file",
    "exec",
    "tunnel",
    "ssh",
    "ssh-proxy",
    "ssh-config",
    "theme",
    "mail",
    "capabilities",
    "calendar",
    "secretary",
    "api",
    "ask",
    "why",
    "run",
    "cloud",
    "rd",
    "notify",
    "agent-accounts",
    "worktree",
];

/// A positional argument.
pub struct Arg {
    pub name: &'static str,
    pub kind: &'static str,
    pub required: bool,
}

/// A `--flag`; `takes_value` is false for a boolean switch.
pub struct Flag {
    pub name: &'static str,
    pub takes_value: bool,
    pub required: bool,
    pub enum_values: &'static [&'static str],
}

pub struct Subcommand {
    pub name: &'static str,
    pub args: &'static [Arg],
    pub flags: &'static [Flag],
}

pub struct Command {
    pub name: &'static str,
    pub summary: &'static str,
    /// What stdout carries on success.
    pub output: &'static str,
    pub subcommands: &'static [Subcommand],
    pub exit_codes: &'static [(&'static str, &'static str)],
}

macro_rules! arg {
    ($name:expr, $kind:expr) => {
        Arg {
            name: $name,
            kind: $kind,
            required: true,
        }
    };
}

macro_rules! opt_arg {
    ($name:expr, $kind:expr) => {
        Arg {
            name: $name,
            kind: $kind,
            required: false,
        }
    };
}

/// An optional flag that takes a value.
macro_rules! value {
    ($name:expr) => {
        Flag {
            name: $name,
            takes_value: true,
            required: false,
            enum_values: &[],
        }
    };
}

/// An optional flag whose value is constrained to a known set of enum strings.
macro_rules! enum_value {
    ($name:expr, $values:expr) => {
        Flag {
            name: $name,
            takes_value: true,
            required: false,
            enum_values: $values,
        }
    };
}

/// A required flag that takes a value.
macro_rules! required {
    ($name:expr) => {
        Flag {
            name: $name,
            takes_value: true,
            required: true,
            enum_values: &[],
        }
    };
}

/// A required flag whose value is constrained to a known set of enum strings.
macro_rules! req_enum_value {
    ($name:expr, $values:expr) => {
        Flag {
            name: $name,
            takes_value: true,
            required: true,
            enum_values: $values,
        }
    };
}

/// A boolean switch.
macro_rules! switch {
    ($name:expr) => {
        Flag {
            name: $name,
            takes_value: false,
            required: false,
            enum_values: &[],
        }
    };
}

macro_rules! sub {
    ($name:expr, $args:expr, $flags:expr $(,)?) => {
        Subcommand {
            name: $name,
            args: $args,
            flags: $flags,
        }
    };
}

const JSON: Flag = switch!("--json");
const BOT: Flag = value!("--bot");
const BOT_ID: Arg = arg!("id", "bot-id");
const HOST: Flag = value!("--host");
const REQUEST_ID: Flag = value!("--request-id");
const SESSION: Arg = arg!("session", "session-id");
const LANE: Arg = arg!("lane", "string");
const REVISION_ID: Arg = arg!("id", "integer");
const BROWSER_ID: Flag = required!("--browser-id");
const GENERATION: Flag = required!("--generation");
const REF: Flag = required!("--ref");
const CLOUD_NAME: Arg = arg!("name", "cloud-machine");

const DAEMON_JSON_EXIT_CODES: &[(&str, &str)] = &[
    ("0", "ok"),
    (
        "2",
        "invalid request (usage error, never contacts the daemon)",
    ),
    (
        "3",
        "not found (no daemon, unknown host, session or path, or target expired)",
    ),
    (
        "4",
        "refused (unauthorized, conflict, unsupported or an ambiguous host name)",
    ),
    ("5", "other failure (timeout, outcome unknown, internal)"),
];

const OK_OR_FAILURE: &[(&str, &str)] = &[("0", "ok"), ("1", "failure, including usage errors")];

pub const CATALOG: &[Command] = &[
    Command {
        name: "agents",
        summary: "List, read, drive, wait on and spawn agent panes on this machine or a paired host",
        output: "json",
        subcommands: &[
            sub!("list", &[], &[HOST, JSON]),
            sub!("read", &[SESSION], &[HOST, JSON]),
            sub!(
                "send",
                &[SESSION, arg!("text", "string")],
                &[REQUEST_ID, value!("--expect-conversation"), HOST, JSON]
            ),
            sub!(
                "deliver",
                &[SESSION, arg!("text", "string")],
                &[
                    value!("--observe-ms"),
                    REQUEST_ID,
                    value!("--expect-conversation"),
                    HOST,
                    JSON,
                ]
            ),
            sub!(
                "queue",
                &[SESSION, arg!("text", "string")],
                &[
                    enum_value!("--mode", &["after-turn", "interrupt", "next-wake", "at-ms"]),
                    value!("--at-ms"),
                    REQUEST_ID,
                    value!("--expect-conversation"),
                    HOST,
                    JSON,
                ]
            ),
            sub!(
                "answer",
                &[SESSION],
                &[
                    required!("--prompt"),
                    required!("--revision"),
                    value!("--option"),
                    value!("--options"),
                    value!("--text"),
                    REQUEST_ID,
                    HOST,
                    JSON,
                ],
            ),
            sub!("stop", &[SESSION], &[REQUEST_ID, HOST, JSON]),
            sub!(
                "wait",
                &[SESSION],
                &[
                    req_enum_value!("--until", &["working", "blocked", "idle", "prompt", "any"]),
                    value!("--instance"),
                    value!("--after"),
                    value!("--revision"),
                    value!("--timeout-ms"),
                    HOST,
                    JSON,
                ],
            ),
            sub!(
                "wait-any",
                &[SESSION],
                &[
                    enum_value!("--until", &["working", "blocked", "idle", "prompt", "any"]),
                    value!("--timeout-ms"),
                    HOST,
                    JSON,
                ],
            ),
            sub!(
                "wait-all",
                &[SESSION],
                &[
                    enum_value!("--until", &["working", "blocked", "idle", "prompt", "any"]),
                    value!("--timeout-ms"),
                    HOST,
                    JSON,
                ],
            ),
            sub!(
                "follow",
                &[SESSION, opt_arg!("text", "string")],
                &[
                    enum_value!("--until", &["working", "blocked", "idle", "prompt", "any"]),
                    value!("--observe-ms"),
                    value!("--timeout-ms"),
                    REQUEST_ID,
                    value!("--expect-conversation"),
                    HOST,
                    JSON,
                ],
            ),
            sub!("events", &[], &[value!("--instance"), value!("--after"), HOST, JSON]),
            sub!("ack", &[SESSION], &[HOST, JSON]),
            sub!(
                "spawn",
                &[],
                &[
                    required!("--agent"),
                    required!("--cwd"),
                    value!("--parent"),
                    value!("--workspace"),
                    value!("--name"),
                    value!("--prompt"),
                    value!("--command"),
                    value!("--arg"),
                    REQUEST_ID,
                    HOST,
                    JSON,
                ],
            ),
        ],
        exit_codes: DAEMON_JSON_EXIT_CODES,
    },
    Command {
        name: "supervisor",
        summary: "Manage supervisor goals, bots, project setup, work dispatch and the supervisor engine",
        output: "json",
        subcommands: &[
            sub!(
                "goal set",
                &[LANE],
                &[
                    BOT,
                    value!("--requirement"),
                    value!("--requirements-json"),
                    enum_value!("--mode", &["off", "supervised", "full"]),
                    value!("--turn-limit"),
                    JSON,
                ],
            ),
            sub!("goal show", &[LANE], &[BOT, JSON]),
            sub!("goal mode", &[LANE, arg!("mode", "off|supervised|full")], &[BOT, JSON]),
            sub!("goal approve", &[LANE], &[BOT, JSON]),
            sub!("goal discard", &[LANE], &[BOT, JSON]),
            sub!("goal accept-revision", &[REVISION_ID], &[BOT, JSON]),
            sub!("goal reject-revision", &[REVISION_ID], &[BOT, JSON]),
            sub!(
                "setup",
                &[],
                &[
                    BOT,
                    required!("--owner"),
                    required!("--project"),
                    required!("--repo-identity"),
                    required!("--host"),
                    required!("--git-common-dir"),
                    switch!("--remote"),
                    JSON,
                ],
            ),
            sub!("submit", &[], &[BOT, required!("--request-file"), HOST, value!("--session"), JSON]),
            sub!("dispatch status", &[], &[BOT, required!("--goal"), JSON]),
            sub!("request", &[], &[BOT, required!("--json")]),
            sub!("bots list", &[], &[JSON]),
            sub!("bots create", &[arg!("name", "string")], &[JSON]),
            sub!("bots rename", &[BOT_ID, arg!("name", "string")], &[JSON]),
            sub!("bots host", &[BOT_ID], &[JSON]),
            sub!("bots unhost", &[], &[JSON]),
            sub!("bots move", &[BOT_ID], &[required!("--to"), JSON]),
            sub!("bots delete", &[BOT_ID], &[JSON]),
            sub!("bots sync-group", &[arg!("group", "bot-id|none")], &[JSON]),
            sub!("engine status", &[], &[BOT, JSON]),
            sub!("engine assess", &[], &[BOT, value!("--prompt"), value!("--goal"), JSON]),
        ],
        exit_codes: DAEMON_JSON_EXIT_CODES,
    },
    Command {
        name: "hub",
        summary: "Control the agent hub: lifecycle, omo migration, env import and cron jobs",
        output: "text",
        subcommands: &[
            sub!(
                "migrate",
                &[],
                &[BOT, value!("--from-omo"), value!("--cwd"), value!("--imported-from"), switch!("--dry-run")],
            ),
            sub!("stop", &[], &[BOT]),
            sub!("start", &[], &[BOT]),
            sub!("status", &[], &[BOT, switch!("--check")]),
            sub!("env import", &[], &[BOT, value!("--from-plist")]),
            sub!("env keys", &[], &[BOT]),
            sub!("cron list", &[], &[BOT]),
            sub!("cron model", &[arg!("job-id", "string"), opt_arg!("model", "provider/model")], &[BOT, switch!("--clear")]),
            sub!("cron approve-rerun", &[arg!("problem-id", "integer")], &[BOT]),
        ],
        exit_codes: &[("0", "ok"), ("1", "failure or unhealthy status"), ("2", "usage error")],
    },
    Command {
        name: "core-tools",
        summary: "Expose the active supervisor core turn's tools over stdio MCP or plain subcommands",
        output: "json or mcp-stdio",
        subcommands: &[
            sub!("list", &[], &[]),
            sub!(
                "call",
                &[arg!("tool", "string"), arg!("args", "json|-")],
                &[],
            ),
            sub!("mcp", &[], &[]),
        ],
        exit_codes: &[
            ("0", "ok"),
            ("1", "missing credential or tool execution failure"),
            ("2", "usage error or invalid JSON arguments"),
        ],
    },
    Command {
        name: "mcp",
        summary: "Serve the Ferryx MCP server over stdio, or register/unregister ferryx-browser and ferryx-vault together for coding agents",
        output: "mcp-stdio, or text/json (--json) for status|register|unregister",
        subcommands: &[
            sub!("", &[], &[BOT]),
            sub!("status", &[], &[JSON]),
            sub!(
                "register",
                &[opt_arg!("agent", "claude|codex|opencode|mhc")],
                &[switch!("--all"), JSON],
            ),
            sub!(
                "unregister",
                &[opt_arg!("agent", "claude|codex|opencode|mhc")],
                &[switch!("--all"), JSON],
            ),
        ],
        exit_codes: &[
            ("0", "ok / server exited"),
            ("1", "startup failure"),
            ("2", "usage or registration error"),
        ],
    },
    Command {
        name: "open",
        summary: "Open a file in the running Ferryx desktop app",
        output: "text",
        subcommands: &[sub!("", &[arg!("target", "path[:line[:col]]")], &[])],
        exit_codes: &[("0", "ok"), ("2", "failure (json error on stderr)")],
    },
    Command {
        name: "up",
        summary: "Enroll this machine with the Ferryx account and install the background service",
        output: "text or json (--json)",
        subcommands: &[sub!(
            "",
            &[],
            &[
                switch!("--key-stdin"),
                switch!("--key-env"),
                value!("--email"),
                value!("--origin"),
                value!("--name"),
                switch!("--no-service"),
                JSON,
                switch!("--help"),
            ],
        )],
        exit_codes: &[
            ("0", "ok"),
            ("1", "other failure (including service not installed)"),
            ("2", "usage error"),
            ("3", "install key or enroll code rejected"),
            ("4", "machine request denied"),
            ("5", "approval request expired"),
            ("6", "plan limit reached or remote suspended"),
        ],
    },
    Command {
        name: "service",
        summary: "Install, inspect or remove the OS background service for the daemon",
        output: "text or json (--json)",
        subcommands: &[sub!("install", &[], &[JSON]), sub!("status", &[], &[JSON]), sub!("restart", &[], &[JSON]), sub!("uninstall", &[], &[JSON])],
        exit_codes: &[("0", "ok"), ("1", "failure (including install not completed)"), ("2", "usage error")],
    },
    Command {
        name: "daemon",
        summary: "Collect daemon crash evidence: the newest .ips, the dSYM carrying its UUID, and the daemon log",
        output: "text, or json (--json)",
        subcommands: &[sub!(
            "crash-report",
            &[],
            &[value!("--ips"), value!("--dsym"), value!("--out"), JSON],
        )],
        exit_codes: &[
            ("0", "ok (a bundle is written even when no dSYM matched)"),
            ("1", "failure: no data dir, unreadable crash report, unwritable output"),
            ("2", "usage error"),
        ],
    },
    Command {
        name: "account",
        summary: "Enroll with a code, log in, or show the account plan",
        output: "text or json (plan --json)",
        subcommands: &[
            sub!("enroll", &[], &[required!("--code"), value!("--origin")]),
            sub!("login", &[], &[value!("--email"), value!("--origin")]),
            sub!("plan", &[], &[JSON, value!("--origin")]),
        ],
        exit_codes: &[("0", "ok"), ("1", "failure, including usage errors"), ("3", "plan blocked")],
    },
    Command {
        name: "vault",
        summary: "Manage Ferryx Vault secrets, leases, policies, audits, and MCP server registration",
        output: "text, json (--json), or mcp-stdio (vault mcp)",
        subcommands: &[
            sub!("mcp", &[], &[JSON]),
            sub!("mcp list", &[], &[JSON]),
            sub!("mcp install", &[arg!("agent", "claude|codex|opencode|mhc")], &[JSON]),
            sub!(
                "mcp uninstall",
                &[opt_arg!("agent", "claude|codex|opencode|mhc")],
                &[switch!("--all"), JSON],
            ),
            sub!("list", &[], &[switch!("--agent"), JSON]),
            sub!("http", &[], &[required!("--item"), JSON]),
            sub!("exec", &[], &[required!("--item"), JSON]),
            sub!("fill", &[], &[required!("--item"), required!("--tab"), JSON]),
            sub!("need", &[arg!("title", "string")], &[JSON]),
            sub!("whoami", &[], &[JSON]),
            sub!("status", &[], &[JSON]),
            sub!("request", &[], &[JSON]),
            sub!("leases", &[opt_arg!("lease_id", "string")], &[JSON]),
            sub!("init", &[], &[JSON]),
            sub!("add", &[arg!("kind", "string")], &[switch!("--stdin"), JSON]),
            sub!("edit", &[arg!("id", "string")], &[JSON]),
            sub!("rm", &[arg!("id", "string")], &[JSON]),
            sub!("set", &[arg!("id", "string")], &[JSON]),
            sub!(
                "provider",
                &[arg!("action", "list|connect|disconnect|unlock|lock")],
                &[JSON],
            ),
            sub!("grant", &[arg!("action", "list|create|revoke")], &[JSON]),
            sub!("reveal", &[arg!("id", "string")], &[JSON]),
            sub!("approvals", &[], &[switch!("--watch"), JSON]),
            sub!("approve", &[arg!("id", "string")], &[JSON]),
            sub!("reject", &[arg!("id", "string")], &[JSON]),
            sub!(
                "revoke",
                &[],
                &[
                    value!("--lease"),
                    value!("--principal"),
                    value!("--item"),
                    switch!("--all"),
                    JSON,
                ],
            ),
            sub!("policy", &[arg!("action", "show|apply|check")], &[JSON]),
            sub!("audit", &[arg!("action", "tail|verify|stats")], &[JSON]),
            sub!("import", &[arg!("format", "kdbx|bitwarden")], &[JSON]),
            sub!("import-env", &[opt_arg!("file", "path")], &[JSON]),
            sub!("devices", &[], &[JSON]),
            sub!(
                "holder",
                &[opt_arg!("action", "show|use|local"), opt_arg!("host", "host-id")],
                &[JSON],
            ),
            sub!(
                "approver",
                &[
                    opt_arg!("action", "list|requests|accept|dismiss|remove"),
                    opt_arg!("id", "string"),
                ],
                &[JSON],
            ),
            sub!("join", &[arg!("action", "begin|confirm|status|cancel")], &[JSON]),
            sub!("polkit-policy", &[], &[]),
        ],
        exit_codes: &[
            ("0", "ok"),
            ("1", "vault operation failed"),
            ("2", "usage error or invalid vault command"),
            ("4", "vault runtime initialization failed or refused"),
        ],
    },
    Command {
        name: "browser",
        summary: "Drive Ferryx browser panes: navigation, DOM actions, queries, tabs, state and human-approved vault fills",
        output: "json",
        subcommands: &[
            sub!("list", &[], &[]),
            sub!("open", &[], &[required!("--url"), value!("--workspace"), value!("--worktree-path")]),
            sub!("navigate", &[], &[BROWSER_ID, required!("--url")]),
            sub!("goto", &[], &[BROWSER_ID, required!("--url")]),
            sub!("back", &[], &[BROWSER_ID]),
            sub!("forward", &[], &[BROWSER_ID]),
            sub!("reload", &[], &[BROWSER_ID]),
            sub!("close", &[], &[BROWSER_ID]),
            sub!("identify", &[], &[]),
            sub!("url", &[], &[BROWSER_ID]),
            sub!("title", &[], &[BROWSER_ID]),
            sub!("snapshot", &[], &[BROWSER_ID, value!("--mode"), value!("--max-chars")]),
            sub!("read", &[], &[BROWSER_ID, value!("--format"), value!("--max-chars")]),
            sub!("vault list-for-page", &[], &[BROWSER_ID, value!("--controller")]),
            sub!("vault request-use", &[], &[BROWSER_ID, required!("--handle"), value!("--controller")]),
            sub!("vault fill", &[], &[BROWSER_ID, required!("--handle"), required!("--grant"), value!("--controller")]),
            sub!("vault totp", &[], &[BROWSER_ID, required!("--handle"), required!("--grant"), value!("--controller")]),
            sub!("click", &[], &[BROWSER_ID, GENERATION, REF]),
            sub!("dblclick", &[], &[BROWSER_ID, GENERATION, REF]),
            sub!("hover", &[], &[BROWSER_ID, GENERATION, REF]),
            sub!("check", &[], &[BROWSER_ID, GENERATION, REF]),
            sub!("uncheck", &[], &[BROWSER_ID, GENERATION, REF]),
            sub!("scroll-into-view", &[], &[BROWSER_ID, GENERATION, REF]),
            sub!("select", &[], &[BROWSER_ID, GENERATION, REF, required!("--value")]),
            sub!("type", &[], &[BROWSER_ID, GENERATION, value!("--ref"), required!("--text")]),
            sub!("scroll", &[], &[BROWSER_ID, GENERATION, value!("--ref"), value!("--x"), value!("--y")]),
            sub!("fill", &[], &[BROWSER_ID, GENERATION, REF, required!("--value")]),
            sub!("keypress", &[], &[BROWSER_ID, GENERATION, required!("--key")]),
            sub!("eval", &[], &[BROWSER_ID, required!("--script")]),
            sub!(
                "wait",
                &[],
                &[
                    BROWSER_ID,
                    value!("--timeout-ms"),
                    value!("--selector"),
                    value!("--text"),
                    value!("--url-contains"),
                    value!("--load-state"),
                    value!("--function"),
                ],
            ),
            sub!("screenshot", &[], &[BROWSER_ID, required!("--out")]),
            sub!("highlight", &[], &[BROWSER_ID, required!("--selector"), value!("--duration-ms")]),
            sub!("drop-files", &[], &[BROWSER_ID, required!("--path"), required!("--x"), required!("--y")]),
            sub!(
                "drag",
                &[],
                &[
                    BROWSER_ID,
                    GENERATION,
                    value!("--from-ref"),
                    value!("--from-x"),
                    value!("--from-y"),
                    value!("--to-ref"),
                    value!("--to-x"),
                    value!("--to-y"),
                ],
            ),
            sub!("network", &[], &[BROWSER_ID, value!("--limit"), switch!("--clear")]),
            sub!("network-body", &[], &[BROWSER_ID, required!("--request-id"), value!("--max-bytes")]),
            sub!(
                "viewport",
                &[],
                &[
                    BROWSER_ID,
                    switch!("--reset"),
                    value!("--width"),
                    value!("--height"),
                    value!("--scale"),
                    switch!("--mobile"),
                    switch!("--touch"),
                    value!("--user-agent"),
                ],
            ),
            sub!("console", &[], &[BROWSER_ID, switch!("--errors"), switch!("--clear")]),
            sub!("errors", &[], &[BROWSER_ID, switch!("--clear")]),
            sub!("focus", &[], &[BROWSER_ID, value!("--generation"), value!("--ref")]),
            sub!(
                "cookies",
                &[arg!("action", "get|set|clear"), opt_arg!("name", "string"), opt_arg!("value", "string")],
                &[BROWSER_ID, value!("--domain"), value!("--path")],
            ),
            sub!(
                "storage",
                &[
                    arg!("kind", "local|session"),
                    arg!("action", "get|set|clear"),
                    opt_arg!("key", "string"),
                    opt_arg!("value", "string"),
                ],
                &[BROWSER_ID, value!("--key"), value!("--value"), value!("--url"), value!("--domain"), switch!("--all")],
            ),
            sub!(
                "get",
                &[
                    arg!("what", "title|url|text|html|value|attr|count|box|styles"),
                    opt_arg!("selector", "css-selector"),
                    opt_arg!("attr", "string"),
                ],
                &[BROWSER_ID, value!("--selector"), value!("--attr"), value!("--name")],
            ),
            sub!(
                "is",
                &[arg!("state", "visible|enabled|checked"), opt_arg!("selector", "css-selector")],
                &[BROWSER_ID, value!("--selector")],
            ),
            sub!(
                "find",
                &[
                    arg!("by", "role|text|label|placeholder|alt|title|testid|first|last|nth"),
                    opt_arg!("value", "string"),
                    opt_arg!("index", "integer"),
                ],
                &[
                    BROWSER_ID,
                    value!("--selector"),
                    value!("--role"),
                    value!("--text"),
                    value!("--label"),
                    value!("--placeholder"),
                    value!("--alt"),
                    value!("--title"),
                    value!("--testid"),
                    value!("--id"),
                    value!("--value"),
                    value!("--index"),
                    value!("--nth"),
                ],
            ),
            sub!(
                "dialog",
                &[arg!("action", "accept|dismiss|list|policy"), opt_arg!("policy", "auto-dismiss|auto-accept")],
                &[BROWSER_ID, value!("--prompt-text"), value!("--value")],
            ),
            sub!(
                "download",
                &[opt_arg!("action", "list|cancel")],
                &[value!("--browser-id"), value!("--url"), value!("--path"), value!("--id")],
            ),
            sub!(
                "tab",
                &[arg!("action", "list|new|switch|close"), opt_arg!("target", "string")],
                &[
                    value!("--url"),
                    value!("--workspace"),
                    value!("--worktree-path"),
                    value!("--browser-id"),
                    value!("--index"),
                    value!("--target"),
                ],
            ),
            sub!(
                "state",
                &[arg!("action", "save|load"), opt_arg!("path", "path")],
                &[BROWSER_ID, value!("--out"), value!("--in"), value!("--file")],
            ),
            sub!(
                "sync",
                &[
                    arg!("action", "status|enable|recover|now|disable"),
                    opt_arg!("secret", "recovery-secret"),
                ],
                &[
                    value!("--device-name"),
                    switch!("--show-secret"),
                    switch!("--replace-account"),
                    switch!("--delete-server-data"),
                    JSON,
                ],
            ),
            sub!(
                "controllers",
                &[arg!("action", "pair|list|grant|revoke")],
                &[
                    value!("--name"),
                    value!("--origin"),
                    value!("--scopes"),
                    value!("--tool"),
                    value!("--path"),
                    value!("--controller"),
                ],
            ),
            sub!("pipe", &[], &[HOST, value!("--controller")]),
            sub!("repl", &[], &[HOST, value!("--controller")]),
            sub!(
                "mcp",
                &[
                    opt_arg!("action", "status|register|unregister"),
                    opt_arg!("agent", "claude|codex|opencode|mhc"),
                ],
                &[HOST, value!("--controller"), switch!("--all"), JSON],
            ),
            sub!(
                "driver",
                &[arg!("action", "claim|heartbeat|release")],
                &[BROWSER_ID, HOST],
            ),
        ],
        exit_codes: &[("0", "ok"), ("2", "invalid request or browser unavailable (json error on stderr)")],
    },
    Command {
        name: "pair",
        summary: "List the devices paired with this machine",
        output: "text",
        subcommands: &[sub!("list", &[], &[])],
        exit_codes: &[("0", "ok"), ("1", "failure, including usage errors")],
    },
    Command {
        name: "direct-trust",
        summary: "Show this machine's direct-connection identity or pin/revoke a peer key",
        output: "text",
        subcommands: &[
            sub!("identity", &[], &[]),
            sub!(
                "provision",
                &[arg!("machineId", "string"), arg!("publicKeyBase64", "base64")],
                &[switch!("--replace")],
            ),
            sub!("revoke", &[arg!("machineId", "string")], &[]),
        ],
        exit_codes: OK_OR_FAILURE,
    },
    Command {
        name: "direct",
        summary: "Show direct-path telemetry, probe request latency over one pinned route, or classify this machine's NAT",
        output: "json",
        subcommands: &[
            sub!("status", &[], &[JSON]),
            sub!(
                "probe",
                &[],
                &[
                    required!("--machine"),
                    req_enum_value!("--route", &["relay", "direct"]),
                    value!("--samples"),
                ],
            ),
            sub!("nat", &[], &[JSON]),
        ],
        exit_codes: &[
            ("0", "ok"),
            ("2", "usage error"),
            ("3", "the named route is unavailable (reason json; a probe never falls back)"),
            ("4", "daemon too old to report direct-path status"),
            ("5", "daemon unavailable, no STUN server resolved, or other failure"),
        ],
    },
    Command {
        name: "join",
        summary: "Join this machine to an account from one link, or mint that link as the owner",
        output: "text or json (--json)",
        subcommands: &[
            sub!(
                "",
                &[arg!("link", "string")],
                &[value!("--name"), JSON],
            ),
            sub!(
                "--create",
                &[],
                &[value!("--label"), value!("--ttl"), value!("--origin"), JSON],
            ),
        ],
        exit_codes: &[
            ("0", "ok"),
            ("1", "failure (malformed link, account unreachable, or service not installed)"),
            ("2", "usage error or invalid account origin"),
            ("3", "the link's install key was rejected (used, expired or revoked)"),
            ("4", "machine request denied"),
            ("5", "approval request expired"),
            ("6", "plan limit reached or remote suspended"),
        ],
    },
    Command {
        name: "remote",
        summary: "Show remote access status, list or manage paired machines, or issue an SSH grant",
        output: "text or json (--json)",
        subcommands: &[
            sub!("status", &[], &[JSON]),
            sub!("pair list", &[], &[]),
            sub!("hosts", &[], &[JSON]),
            sub!("repair", &[], &[JSON]),
            sub!("forget", &[arg!("host", "host-id-or-machine-id")], &[]),
            sub!("ssh-grant", &[], &[]),
        ],
        exit_codes: OK_OR_FAILURE,
    },
    Command {
        name: "session",
        summary: "List live daemon terminal sessions or send input to a session",
        output: "text or json (--json)",
        subcommands: &[
            sub!("list", &[], &[JSON]),
            sub!("send", &[arg!("text", "string")], &[required!("--id"), JSON]),
        ],
        exit_codes: &[
            ("0", "ok"),
            ("1", "other failure"),
            ("2", "invalid request, daemon unavailable, or session not found"),
        ],
    },
    Command {
        name: "file",
        summary: "Copy one file to or from a paired host over the relay",
        output: "json",
        subcommands: &[sub!("cp", &[arg!("src", "path"), arg!("dst", "path")], &[JSON])],
        exit_codes: DAEMON_JSON_EXIT_CODES,
    },
    Command {
        name: "exec",
        summary: "Run a non-interactive command or manage detached async jobs on a paired host over the relay",
        output: "streamed stdout/stderr or json (--json)",
        subcommands: &[
            sub!(
                "",
                &[arg!("command", "string")],
                &[value!("--host"), value!("--cwd"), value!("--workspace"), switch!("--no-stdin"), JSON]
            ),
            sub!(
                "start",
                &[arg!("command", "string")],
                &[value!("--host"), value!("--cwd"), value!("--workspace"), value!("--env"), JSON]
            ),
            sub!(
                "status",
                &[arg!("job_id", "string")],
                &[value!("--host"), JSON]
            ),
            sub!(
                "logs",
                &[arg!("job_id", "string")],
                &[value!("--host"), value!("--offset"), value!("--limit"), switch!("--follow"), value!("--poll-ms"), JSON]
            ),
            sub!(
                "signal",
                &[arg!("job_id", "string"), arg!("signal", "INT|TERM|KILL|HUP|QUIT")],
                &[
                    value!("--host"),
                    enum_value!("--signal", &["INT", "TERM", "KILL", "HUP", "QUIT"]),
                    JSON,
                ]
            ),
            sub!(
                "delete",
                &[arg!("job_id", "string")],
                &[value!("--host"), JSON]
            ),
        ],
        exit_codes: &[
            ("0", "ok"),
            ("1", "a local or remote error before the command ran"),
            ("2", "usage error"),
            ("3", "the daemon, host, or job was not found"),
            ("4", "the host refused, lacks execV1/execJobsV1, or the host name is ambiguous"),
            ("130", "interrupted by a second Ctrl-C before the command exited"),
            ("255", "the connection was lost before the command exited"),
        ],
    },
    Command {
        name: "tunnel",
        summary: "Forward local TCP ports to endpoints on a paired host over the relay",
        output: "ready notice or json (--json)",
        subcommands: &[sub!(
            "",
            &[],
            &[value!("--host"), value!("-L"), JSON]
        )],
        exit_codes: &[
            ("0", "ok"),
            ("1", "bind or transport error"),
            ("2", "usage error"),
            ("3", "the daemon or host was not found"),
            ("4", "the host refused, lacks tcp_forward_v1, or the host name is ambiguous"),
        ],
    },
    Command {
        name: "ssh",
        summary: "Open an OpenSSH session to a paired host's built-in SSH server (ssh_v1); extra ssh args go after --",
        output: "the ssh session",
        subcommands: &[sub!(
            "",
            &[arg!("[user@]host", "host-id"), opt_arg!("ssh-args", "string")],
            &[value!("--host")]
        )],
        exit_codes: &[
            ("0", "ok; otherwise ssh's own exit code once the session started"),
            ("1", "ssh could not be started"),
            ("2", "usage error"),
            ("3", "the daemon or host was not found"),
            ("4", "the host refused, is not machine-scope, or the host name is ambiguous"),
        ],
    },
    Command {
        name: "ssh-proxy",
        summary: "OpenSSH ProxyCommand: relay stdin/stdout to a paired host's built-in SSH server",
        output: "the raw SSH byte stream; errors on stderr",
        subcommands: &[sub!("", &[], &[required!("--host")])],
        exit_codes: &[
            ("0", "ok"),
            ("1", "transport error"),
            ("2", "usage error"),
            ("3", "the daemon or host was not found"),
            ("4", "the host refused, lacks ssh_v1, or the host name is ambiguous"),
        ],
    },
    Command {
        name: "ssh-config",
        summary: "Write ~/.ferryx/ssh_config for every machine-scope paired host; --install adds its Include to ~/.ssh/config",
        output: "text or json (--json)",
        subcommands: &[sub!("", &[], &[switch!("--install"), JSON])],
        exit_codes: &[
            ("0", "ok"),
            ("1", "file error"),
            ("2", "usage error"),
            ("3", "the daemon was not found"),
        ],
    },
    Command {
        name: "theme",
        summary: "Publish, select, clear, or inspect environment themes",
        output: "text or json (--json)",
        subcommands: &[
            sub!("show", &[], &[JSON]),
            sub!("set", &[opt_arg!("target", "theme-id-or-file")], &[value!("--appearance"), JSON]),
            sub!("clear", &[], &[JSON]),
            sub!("guide", &[], &[]),
        ],
        exit_codes: &[("0", "ok"), ("1", "theme error"), ("2", "usage error")],
    },
    Command {
        name: "mail",
        summary: "Read the owner's mail (accounts kept from the assistant are skipped) and send through the cancellable agent queue",
        output: "json on stdout; a failure is {ok:false,code,message,details} on stderr",
        subcommands: &[
            sub!("list", &[], &[value!("--limit"), value!("--offset")]),
            sub!("search", &[arg!("query", "string")], &[value!("--account"), value!("--limit")]),
            sub!("read", &[arg!("email-id", "string")], &[]),
            sub!(
                "send",
                &[],
                &[
                    required!("--account"),
                    required!("--to"),
                    required!("--subject"),
                    value!("--body"),
                    value!("--body-file"),
                    value!("--cc"),
                    value!("--bcc"),
                    value!("--in-reply-to"),
                    value!("--delay"),
                ],
            ),
            sub!("queue", &[], &[]),
            sub!("cancel", &[arg!("id", "string")], &[]),
            sub!("import-maho", &[], &[value!("--from")]),
        ],
        exit_codes: &[
            ("0", "ok (a send is queued, not yet delivered)"),
            ("2", "invalid request (usage error or rejected argument); nothing was sent"),
            ("3", "not found (no daemon, unknown message or no Maho store)"),
            ("4", "refused (account kept from the assistant, owner-only method, or missing tool)"),
            ("5", "other failure (backend error, timeout, internal)"),
        ],
    },
    Command {
        name: "capabilities",
        summary: "Read what a paired host advertises it can do",
        output: "json",
        subcommands: &[sub!("", &[], &[value!("--host")])],
        exit_codes: &[
            ("0", "ok"),
            ("3", "the daemon or host was not found"),
            ("4", "the host refused, the target is unsupported, or the host name is ambiguous"),
        ],
    },
    Command {
        name: "calendar",
        summary: "Connect, list or disconnect the owner's calendars (Google, Outlook, CalDAV, ICS, macOS)",
        output: "text",
        subcommands: &[
            sub!(
                "connect",
                &[arg!("provider", "google|outlook|icloud|fastmail|nextcloud|caldav|ics|macos")],
                &[value!("--url"), value!("--user"), value!("--label"), value!("--calendar")]
            ),
            sub!("list", &[], &[]),
            sub!("disconnect", &[arg!("id", "connection-id")], &[]),
        ],
        exit_codes: &[("0", "ok"), ("1", "calendar error"), ("2", "usage error")],
    },
    Command {
        name: "secretary",
        summary: "Owner reminders, watches, scheduled jobs and calendar proposals; brief settings",
        output: "text",
        subcommands: &[
            sub!(
                "settings",
                &[],
                &[
                    BOT,
                    value!("--enabled"),
                    value!("--brief"),
                    value!("--brief-time"),
                    value!("--away"),
                    value!("--away-hours"),
                    value!("--target"),
                    value!("--phrase")
                ]
            ),
            sub!("jobs", &[], &[BOT, switch!("--all")]),
            sub!("cancel", &[arg!("id", "job-id")], &[BOT]),
            sub!("approve", &[arg!("id", "proposal-id")], &[BOT]),
            sub!("decline", &[arg!("id", "proposal-id")], &[BOT]),
        ],
        exit_codes: &[("0", "ok"), ("1", "secretary error"), ("2", "usage error")],
    },
    Command {
        name: "api",
        summary: "Describe the ferryx-cli command groups as JSON",
        output: "json",
        subcommands: &[sub!("list", &[], &[]), sub!("describe", &[arg!("name", "command-group")], &[])],
        exit_codes: &[("0", "ok"), ("2", "unknown command group or usage error")],
    },
    Command {
        name: "ask",
        summary: "Ask the person a question, or for a secret, from inside a Ferryx pane",
        output: "the answer as text, or json (--json)",
        subcommands: &[sub!(
            "",
            &[opt_arg!("question", "string")],
            &[
                value!("--option"),
                switch!("--no-wait"),
                value!("--key"),
                value!("--timeout"),
                value!("--secret"),
                value!("--reason"),
                switch!("--raw"),
                JSON,
            ]
        )],
        exit_codes: DAEMON_JSON_EXIT_CODES,
    },
    Command {
        name: "why",
        summary: "Name the Ferryx session that most likely wrote a commit",
        output: "text or json (--json)",
        subcommands: &[sub!("", &[arg!("sha", "commit")], &[value!("--repo"), JSON])],
        exit_codes: &[
            ("0", "ok, possibly with no candidate"),
            ("1", "git or state failure"),
            ("2", "invalid request"),
            ("3", "unknown commit"),
        ],
    },
    Command {
        name: "run",
        summary: "Run one command inside a heavy or quiet workload window",
        output: "the command's own stdio",
        subcommands: &[sub!(
            "",
            &[arg!("command", "argv after --")],
            &[req_enum_value!("--window", &["heavy", "quiet"]), value!("--timeout")]
        )],
        exit_codes: &[
            ("0", "the command exited 0; any other command exit code is passed through"),
            ("2", "usage error"),
            ("69", "the window service refused or is unreachable"),
            ("75", "no window was granted before the timeout"),
            ("126", "the command could not be executed"),
            ("127", "the command was not found"),
        ],
    },
    Command {
        name: "cloud",
        summary: "Create, drive and delete cloud sandbox machines, and run one command on one",
        output: "text or json (--json); exec and mhc pass the remote command's output through",
        subcommands: &[
            sub!(
                "acquire",
                &[],
                &[value!("--provider"), value!("--ttl"), value!("--owner-pid"), value!("--task-id"), JSON],
            ),
            sub!(
                "release",
                &[CLOUD_NAME],
                &[value!("--lease"), switch!("--delete"), switch!("--force")],
            ),
            sub!("sync-in", &[CLOUD_NAME], &[required!("--local-cwd"), required!("--task-id"), JSON]),
            sub!(
                "sync-out",
                &[CLOUD_NAME],
                &[required!("--task-id"), required!("--patch-out"), switch!("--cleanup"), JSON],
            ),
            sub!(
                "run",
                &[],
                &[
                    value!("--provider"),
                    value!("--name"),
                    value!("--ttl"),
                    value!("--cwd"),
                    value!("--model"),
                    switch!("--keep"),
                    JSON,
                    value!("--prompt"),
                    value!("--timeout"),
                    value!("--sync"),
                    value!("--patch-out"),
                    value!("--secret"),
                    value!("--inject"),
                    value!("--inject-cmd"),
                    switch!("--base-url"),
                ],
            ),
            sub!("providers", &[], &[JSON]),
            sub!("create", &[], &[required!("--provider"), required!("--name"), value!("--profile"), value!("--ttl"), JSON]),
            sub!("list", &[], &[JSON]),
            sub!("stop", &[CLOUD_NAME], &[]),
            sub!("resume", &[CLOUD_NAME], &[]),
            sub!("delete", &[CLOUD_NAME], &[]),
            sub!("socket", &[CLOUD_NAME], &[]),
            sub!("mhc", &[CLOUD_NAME, arg!("args", "argv after --")], &[]),
            sub!(
                "exec",
                &[CLOUD_NAME, arg!("command", "argv after --")],
                &[
                    value!("--timeout"),
                    value!("--cwd"),
                    value!("--secret"),
                    value!("--inject"),
                    value!("--inject-cmd"),
                    switch!("--base-url"),
                ],
            ),
            sub!(
                "proxy",
                &[CLOUD_NAME],
                &[value!("--secret"), value!("--inject"), value!("--inject-cmd"), switch!("--base-url")],
            ),
            sub!("reconcile", &[], &[]),
        ],
        exit_codes: &[
            ("0", "ok; exec and mhc pass the remote command's exit code through"),
            ("1", "failure"),
            ("2", "usage error, or a provider this build does not have or has no key for"),
            ("3", "no cloud machine of that name is in the catalog"),
            ("4", "refused: the verb is unavailable in this dispatch mode, or every relay slot is leased"),
        ],
    },
    Command {
        name: "rd",
        summary: "Inspect and drive a local or paired host's remote desktop (screenshots, mouse, keyboard, clipboard, displays, driver leases, human handoff, and stdio MCP)",
        output: "json",
        subcommands: &[
            sub!("status", &[], &[HOST, JSON]),
            sub!("info", &[], &[HOST, JSON]),
            sub!(
                "screenshot",
                &[],
                &[
                    enum_value!("--format", &["png", "jpeg"]),
                    value!("--quality"),
                    value!("--max-edge"),
                    value!("--crop"),
                    switch!("--normalized"),
                    switch!("--cursor"),
                    switch!("--no-cursor"),
                    value!("--out"),
                    switch!("--base64"),
                    HOST,
                    JSON,
                ],
            ),
            sub!(
                "wait-change",
                &[],
                &[value!("--last-frame-id"), value!("--timeout-ms"), HOST, JSON],
            ),
            sub!(
                "display switch",
                &[arg!("index", "integer")],
                &[value!("--lease"), HOST, JSON],
            ),
            sub!(
                "click",
                &[],
                &[
                    required!("--x"),
                    required!("--y"),
                    enum_value!("--button", &["left", "right", "middle"]),
                    value!("--count"),
                    switch!("--normalized"),
                    value!("--lease"),
                    HOST,
                    JSON,
                ],
            ),
            sub!(
                "move",
                &[],
                &[
                    required!("--x"),
                    required!("--y"),
                    switch!("--normalized"),
                    value!("--lease"),
                    HOST,
                    JSON,
                ],
            ),
            sub!(
                "mouse-down",
                &[],
                &[
                    enum_value!("--button", &["left", "right", "middle"]),
                    value!("--lease"),
                    HOST,
                    JSON,
                ],
            ),
            sub!(
                "mouse-up",
                &[],
                &[
                    enum_value!("--button", &["left", "right", "middle"]),
                    value!("--lease"),
                    HOST,
                    JSON,
                ],
            ),
            sub!(
                "drag",
                &[],
                &[
                    required!("--start-x"),
                    required!("--start-y"),
                    required!("--end-x"),
                    required!("--end-y"),
                    enum_value!("--button", &["left", "right", "middle"]),
                    value!("--steps"),
                    value!("--duration-ms"),
                    switch!("--normalized"),
                    value!("--lease"),
                    HOST,
                    JSON,
                ],
            ),
            sub!(
                "scroll",
                &[],
                &[
                    value!("--dx"),
                    value!("--dy"),
                    value!("--x"),
                    value!("--y"),
                    switch!("--normalized"),
                    value!("--lease"),
                    HOST,
                    JSON,
                ],
            ),
            sub!(
                "key",
                &[arg!("key", "string")],
                &[value!("--hold-ms"), value!("--lease"), HOST, JSON],
            ),
            sub!(
                "key-down",
                &[arg!("key", "string")],
                &[value!("--lease"), HOST, JSON],
            ),
            sub!(
                "key-up",
                &[arg!("key", "string")],
                &[value!("--lease"), HOST, JSON],
            ),
            sub!(
                "hotkey",
                &[arg!("keys", "string")],
                &[value!("--lease"), HOST, JSON],
            ),
            sub!(
                "type",
                &[arg!("text", "string")],
                &[
                    value!("--delay-ms"),
                    switch!("--paste"),
                    value!("--lease"),
                    HOST,
                    JSON,
                ],
            ),
            sub!("release-all", &[], &[value!("--lease"), HOST, JSON]),
            sub!("clipboard read", &[], &[HOST, JSON]),
            sub!(
                "clipboard write",
                &[opt_arg!("text", "string")],
                &[switch!("--stdin"), value!("--lease"), HOST, JSON],
            ),
            sub!("driver claim", &[], &[value!("--ttl-secs"), HOST, JSON]),
            sub!("driver heartbeat", &[], &[value!("--lease"), HOST, JSON]),
            sub!("driver release", &[], &[value!("--lease"), HOST, JSON]),
            sub!(
                "handoff request",
                &[],
                &[required!("--reason"), value!("--lease"), HOST, JSON],
            ),
            sub!("handoff status", &[], &[HOST, JSON]),
            sub!(
                "handoff done",
                &[],
                &[enum_value!("--outcome", &["completed", "cancelled"]), HOST, JSON],
            ),
            sub!(
                "share issue",
                &[],
                &[
                    req_enum_value!("--scope", &["watch", "control"]),
                    required!("--ttl"),
                    value!("--label"),
                    HOST,
                    JSON,
                ],
            ),
            sub!("share list", &[], &[HOST, JSON]),
            sub!(
                "share revoke",
                &[arg!("share-id", "string")],
                &[HOST, JSON],
            ),
            sub!(
                "share join",
                &[arg!("link-or-ticket", "string")],
                &[switch!("--open"), HOST, JSON],
            ),
            sub!(
                "share open",
                &[arg!("share-id", "string")],
                &[HOST, JSON],
            ),
            sub!("disconnect", &[], &[HOST, JSON]),
            sub!("mcp", &[], &[HOST]),
            sub!("mcp status", &[], &[JSON]),
            sub!(
                "mcp register",
                &[opt_arg!("agent", "claude|codex|opencode|mhc")],
                &[switch!("--all"), JSON],
            ),
            sub!(
                "mcp unregister",
                &[opt_arg!("agent", "claude|codex|opencode|mhc")],
                &[switch!("--all"), JSON],
            ),
        ],
        exit_codes: DAEMON_JSON_EXIT_CODES,
    },
    Command {
        name: "notify",
        summary: "Inspect desktop notification permissions, bundle/AUMID identity, settings, presence, and recent lifecycle events",
        output: "text or json (--json)",
        subcommands: &[sub!("diag", &[], &[JSON])],
        exit_codes: &[
            ("0", "ok"),
            ("1", "failure reading notification diagnostics or settings"),
            ("2", "usage error"),
        ],
    },
    Command {
        name: "agent-accounts",
        summary: "Inspect remaining Claude and Codex account quotas on this host or a paired remote host",
        output: "text or json (--json)",
        subcommands: &[sub!(
            "quota",
            &[],
            &[
                value!("--host"),
                enum_value!("--provider", &["claude", "codex"]),
                JSON,
            ],
        )],
        exit_codes: &[
            ("0", "ok"),
            ("1", "failure reading local or remote account quotas"),
            ("2", "usage error"),
            ("3", "paired host not found"),
            ("4", "refused or unauthorized"),
        ],
    },
    Command {
        name: "worktree",
        summary: "Create, list, safely restore, and delete anchored Git worktree checkpoints",
        output: "text or json (--json)",
        subcommands: &[
            sub!(
                "checkpoint create",
                &[opt_arg!("label", "string")],
                &[value!("--label"), value!("--path"), value!("--worktree-path"), JSON],
            ),
            sub!(
                "checkpoint list",
                &[],
                &[value!("--path"), value!("--worktree-path"), JSON],
            ),
            sub!(
                "checkpoint restore",
                &[arg!("ref-or-id", "checkpoint ref or id")],
                &[value!("--ref"), value!("--path"), value!("--worktree-path"), JSON],
            ),
            sub!(
                "checkpoint delete",
                &[arg!("ref-or-id", "checkpoint ref or id")],
                &[value!("--ref"), value!("--path"), value!("--worktree-path"), JSON],
            ),
        ],
        exit_codes: &[
            ("0", "ok"),
            ("1", "git or filesystem failure"),
            ("2", "invalid request, path, or checkpoint ref"),
        ],
    },
];

const API_USAGE: &str = "usage: ferryx-cli api list | ferryx-cli api describe <command>";

fn subcommand_description(group: &str, sub: &str, group_summary: &str) -> String {
    let specific = match (group, sub) {
        ("agents", "list") => "List live agent sessions on this host or a paired remote host",
        ("agents", "read") => {
            "Read the current status, metadata, and recent output of an agent session"
        }
        ("agents", "send") => {
            "Send text immediately to an agent session with optional conversation guard"
        }
        ("agents", "deliver") => {
            "Deliver text to an agent session and observe turn start confirmation"
        }
        ("agents", "queue") => "Schedule a message for delivery according to the selected mode",
        ("agents", "answer") => "Answer an active prompt card on an agent session",
        ("agents", "stop") => "Request interruption or stop of an active agent session",
        ("agents", "wait") => "Wait until a single agent session reaches the target state",
        ("agents", "wait-any") => "Wait until any listed agent session reaches the target state",
        ("agents", "wait-all") => "Wait until all listed agent sessions reach the target state",
        ("agents", "follow") => {
            "Optionally send a message, wait for the target state, and return nextAction hints"
        }
        ("agents", "events") => {
            "Stream or read agent lifecycle events from an optional sequence cursor"
        }
        ("agents", "ack") => "Acknowledge pending state updates for an agent session",
        ("agents", "spawn") => "Spawn a new agent session in the specified working directory",
        ("agent-accounts", "quota") => {
            "Show remaining Claude and Codex account quotas without leaking credentials or paths"
        }
        ("exec", "") => {
            "Run a one-shot non-interactive command over the relay with streamed output"
        }
        ("exec", "start") => "Start a detached async remote command job that survives disconnects",
        ("exec", "status") => {
            "Inspect status, exit code, elapsed time, and output cursor for a remote job"
        }
        ("exec", "logs") => {
            "Read incremental stdout/stderr output for a remote job from a byte offset"
        }
        ("exec", "signal") => "Send INT, TERM, KILL, HUP, or QUIT to a running remote job",
        ("exec", "delete") => {
            "Terminate a running remote job (if active) and reclaim its resources"
        }
        ("ask", "") => {
            "Ask the user a structured question with optional choices, or request a sealed secret"
        }
        ("vault", "mcp") => "Run the Ferryx Vault stdio JSON-RPC MCP server",
        ("vault", "mcp list") => "List Ferryx Vault MCP registration state for supported agents",
        ("vault", "mcp install") => "Register the Ferryx Vault MCP server for a supported agent",
        ("vault", "mcp uninstall") => {
            "Remove Ferryx-owned Vault MCP registrations for one or all agents"
        }
        ("vault", "list") => "List vault item names and IDs",
        ("vault", "http") => "Send one HTTP request with an authorized vault header",
        ("vault", "exec") => "Run a command with an authorized vault secret injected via env var",
        ("vault", "fill") => "Fill a browser tab login form using an authorized vault item",
        ("vault", "need") => "Ask the owner to register a missing secret and print its item ID",
        ("vault", "whoami") => "Print the bound vault agent principal",
        ("vault", "status") => "Show vault broker readiness and writer epoch",
        ("vault", "request") => "Request a scoped vault lease",
        ("vault", "leases") => "Inspect active vault leases for this principal",
        ("vault", "init") => "Check daemon vault broker status and device ID",
        ("vault", "add") => "Add an encrypted item to the vault",
        ("vault", "edit") => "Update an existing vault item's metadata or secret",
        ("vault", "rm") => "Delete a vault item",
        ("vault", "set") => {
            "Configure allowed hosts/header or external provider link for a vault item"
        }
        ("vault", "provider") => "Manage connected 1Password or Bitwarden vault providers",
        ("vault", "grant") => "Manage pre-approved bounded-use vault grants",
        ("vault", "reveal") => "Reveal a vault secret after OS user-presence confirmation",
        ("vault", "approvals") => "List or watch pending vault approval requests",
        ("vault", "approve") => "Approve a pending vault request after OS user presence",
        ("vault", "reject") => "Reject a pending vault request",
        ("vault", "revoke") => "Revoke active vault leases by lease, principal, item, or all",
        ("vault", "policy") => "Inspect, check, or apply signed vault policy",
        ("vault", "audit") => "Inspect or verify the signed vault audit chain",
        ("vault", "import") => "Import an external KDBX or Bitwarden vault export",
        ("vault", "import-env") => {
            "Migrate cloud provider keys from a plaintext env file into the vault"
        }
        ("vault", "devices") => "List enrolled vault devices",
        ("vault", "holder") => "Inspect or select which paired machine holds the active vault",
        ("vault", "approver") => "Manage mobile devices authorized to approve vault requests",
        ("vault", "join") => "Enroll this device with a vault host",
        ("vault", "polkit-policy") => {
            "Print the Linux polkit policy required for vault approval prompts"
        }
        ("core-tools", "list") => "List available supervisor core tools for the active turn",
        ("core-tools", "call") => {
            "Invoke one supervisor core tool with JSON arguments or stdin (`-`)"
        }
        ("core-tools", "mcp") => "Serve the active turn's supervisor core tools over stdio MCP",
        ("api", "list") => "List all CLI command groups with binary and catalog schema versions",
        ("api", "describe") => {
            "Describe one CLI command group including flags, enums, examples, and outputSchema"
        }
        ("direct", "status") => "Show direct-path telemetry across paired routes",
        ("direct", "probe") => "Probe request latency over one pinned relay or direct route",
        ("direct", "nat") => "Classify this machine's NAT type",
        ("run", "") => "Run a command inside a heavy or quiet workload window",
        ("notify", "diag") => {
            "Inspect desktop notification permissions, identity, settings, and events"
        }
        ("worktree", "checkpoint create") => {
            "Capture the current worktree state into an anchored, GC-safe checkpoint without touching .git/index"
        }
        ("worktree", "checkpoint list") => {
            "List checkpoints anchored for this worktree checkout, newest first"
        }
        ("worktree", "checkpoint restore") => {
            "Restore a worktree checkpoint after automatically saving an auto-pre-restore safety snapshot"
        }
        ("worktree", "checkpoint delete") => {
            "Delete a checkpoint ref owned by this worktree checkout"
        }
        _ => "",
    };
    if !specific.is_empty() {
        return specific.to_owned();
    }
    if sub.is_empty() {
        group_summary.to_owned()
    } else {
        format!("Run `{group} {sub}`")
    }
}

fn command_examples(group: &str) -> &'static [&'static str] {
    match group {
        "agents" => &[
            "ferryx-cli agents list --json",
            "ferryx-cli agents follow s-1 \"run tests\" --until idle --expect-conversation conv-1 --json",
            "ferryx-cli agents wait-any s-1 s-2 --until idle --timeout-ms 60000 --json",
        ],
        "agent-accounts" => &[
            "ferryx-cli agent-accounts quota --json",
            "ferryx-cli agent-accounts quota --host air --provider claude --json",
        ],
        "exec" => &[
            "ferryx-cli exec --host air -- uname -a",
            "ferryx-cli exec start --host air --json -- cargo test --workspace",
            "ferryx-cli exec logs job-123 --host air --offset 0 --follow --json",
            "ferryx-cli exec signal job-123 TERM --host air --json",
        ],
        "ask" => &[
            "ferryx-cli ask \"Deploy now?\" --option \"Yes\" --option \"Hold\" --json",
            "ferryx-cli ask --secret OPENAI_API_KEY --reason \"run eval\" --raw",
        ],
        "vault" => &[
            "ferryx-cli vault status --json",
            "ferryx-cli vault list --agent --json",
            "ferryx-cli vault mcp list --json",
        ],
        "core-tools" => &[
            "ferryx-cli core-tools list",
            "ferryx-cli core-tools call <tool> '{\"key\":\"value\"}'",
        ],
        "api" => &[
            "ferryx-cli api list",
            "ferryx-cli api describe agents",
        ],
        "supervisor" => &[
            "ferryx-cli supervisor bots list --json",
            "ferryx-cli supervisor goal show main --json",
        ],
        "direct" => &[
            "ferryx-cli direct status --json",
            "ferryx-cli direct probe --machine m-1 --route direct --samples 5",
        ],
        "run" => &["ferryx-cli run --window heavy --timeout 120 -- cargo check"],
        "notify" => &["ferryx-cli notify diag --json"],
        "worktree" => &[
            "ferryx-cli worktree checkpoint create --label \"before refactor\" --json",
            "ferryx-cli worktree checkpoint list --json",
            "ferryx-cli worktree checkpoint restore <checkpoint-id> --json",
            "ferryx-cli worktree checkpoint delete <checkpoint-id> --json",
        ],
        _ => &[],
    }
}

fn command_output_schema(command: &Command) -> Value {
    match command.name {
        "api" => json!({
            "type": "object",
            "required": ["cliVersion", "catalogSchemaVersion"],
            "properties": {
                "cliVersion": { "type": "string" },
                "catalogSchemaVersion": { "type": "integer", "const": CATALOG_SCHEMA_VERSION },
                "commands": { "type": "array" },
                "name": { "type": "string" },
                "summary": { "type": "string" },
                "output": { "type": "string" },
                "subcommands": { "type": "array" },
                "examples": { "type": "array", "items": { "type": "string" } },
                "outputSchema": { "type": "object" },
                "exitCodes": { "type": "object" }
            }
        }),
        "agents" => json!({
            "type": "object",
            "required": ["ok"],
            "properties": {
                "ok": { "type": "boolean" },
                "sessions": { "type": "array" },
                "state": { "type": "string" },
                "outcome": { "type": "object" },
                "nextAction": {
                    "type": "object",
                    "properties": {
                        "action": { "type": "string" },
                        "reason": { "type": "string" },
                        "suggestedCommand": { "type": "string" }
                    }
                },
                "code": { "type": "string" },
                "message": { "type": "string" }
            }
        }),
        "agent-accounts" => json!({
            "type": "object",
            "required": ["host", "accounts"],
            "properties": {
                "host": { "type": "string" },
                "accounts": {
                    "type": "array",
                    "items": {
                        "type": "object",
                        "properties": {
                            "provider": { "type": "string", "enum": ["claude", "codex"] },
                            "fiveHourRemainingPct": { "type": ["number", "null"] },
                            "weeklyRemainingPct": { "type": ["number", "null"] },
                            "status": {
                                "type": "object",
                                "required": ["state"],
                                "properties": {
                                    "state": { "type": "string" }
                                }
                            }
                        }
                    }
                }
            }
        }),
        "exec" => json!({
            "type": "object",
            "properties": {
                "jobId": { "type": "string" },
                "status": { "type": "string" },
                "exitCode": { "type": ["integer", "null"] },
                "elapsedMs": { "type": "integer" },
                "nextOffset": { "type": "integer" },
                "output": { "type": "string" },
                "ok": { "type": "boolean" },
                "code": { "type": "string" },
                "message": { "type": "string" }
            }
        }),
        "ask" => json!({
            "type": "object",
            "properties": {
                "ok": { "type": "boolean" },
                "answer": { "type": "string" },
                "selectedOptionId": { "type": "string" },
                "label": { "type": "string" },
                "code": { "type": "string" },
                "message": { "type": "string" }
            }
        }),
        _ => {
            if command.output.contains("json") {
                json!({
                    "type": "object",
                    "properties": {
                        "ok": { "type": "boolean" },
                        "code": { "type": "string" },
                        "message": { "type": "string" }
                    },
                    "additionalProperties": true
                })
            } else {
                json!({
                    "type": "string",
                    "description": command.output
                })
            }
        }
    }
}

fn edit_distance(a: &str, b: &str) -> usize {
    let b_chars: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=b_chars.len()).collect();
    let mut curr = vec![0; b_chars.len() + 1];
    for (i, ca) in a.chars().enumerate() {
        curr[0] = i + 1;
        for (j, &cb) in b_chars.iter().enumerate() {
            let cost = usize::from(ca != cb);
            curr[j + 1] = (prev[j + 1] + 1).min(curr[j] + 1).min(prev[j] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[b_chars.len()]
}

fn suggest_groups(name: &str) -> Vec<&'static str> {
    let query = name.trim().to_ascii_lowercase();
    let mut scored: Vec<(usize, &'static str)> = CLI_GROUPS
        .iter()
        .copied()
        .filter_map(|group| {
            if !query.is_empty() && (group.contains(&query) || query.contains(group)) {
                return Some((0, group));
            }
            let dist = edit_distance(&query, group);
            if dist <= 3 {
                Some((dist + 1, group))
            } else {
                None
            }
        })
        .collect();
    scored.sort_by_key(|(score, group)| (*score, *group));
    let mut suggestions: Vec<&'static str> = scored.into_iter().take(5).map(|(_, g)| g).collect();
    if suggestions.is_empty() {
        suggestions = ["agents", "agent-accounts", "exec", "vault", "api"]
            .into_iter()
            .filter(|g| CLI_GROUPS.contains(g))
            .collect();
    }
    suggestions
}

/// Structured error JSON for an unknown command group passed to `api describe`.
pub fn describe_error_json(name: &str) -> Value {
    let suggestions = suggest_groups(name);
    json!({
        "ok": false,
        "code": "UNKNOWN_COMMAND",
        "message": format!("unknown command `{name}`; valid groups: {}", CLI_GROUPS.join(", ")),
        "details": {
            "requested": name,
            "suggestions": suggestions,
            "knownGroups": CLI_GROUPS,
        }
    })
}

/// `{"cliVersion", "catalogSchemaVersion": 2, "commands":[{"name","summary","subcommandCount"}]}`.
pub fn list_json() -> Value {
    let commands: Vec<Value> = CATALOG
        .iter()
        .map(|command| {
            json!({
                "name": command.name,
                "summary": command.summary,
                "subcommandCount": command.subcommands.len(),
            })
        })
        .collect();
    json!({
        "cliVersion": CLI_VERSION,
        "catalogSchemaVersion": CATALOG_SCHEMA_VERSION,
        "commands": commands,
    })
}

/// The full v2 entry for one group, or a structured error JSON string naming valid groups and suggestions.
pub fn describe_json(name: &str) -> Result<Value, String> {
    let command = CATALOG
        .iter()
        .find(|command| command.name == name)
        .ok_or_else(|| describe_error_json(name).to_string())?;
    let subcommands: Vec<Value> = command
        .subcommands
        .iter()
        .map(|sub| {
            let args: Vec<Value> = sub
                .args
                .iter()
                .map(|arg| json!({ "name": arg.name, "type": arg.kind, "required": arg.required }))
                .collect();
            let flags: Vec<Value> = sub
                .flags
                .iter()
                .map(|flag| {
                    let mut obj = json!({
                        "name": flag.name,
                        "takesValue": flag.takes_value,
                        "required": flag.required,
                    });
                    if !flag.enum_values.is_empty() {
                        obj["enumValues"] = json!(flag.enum_values);
                    }
                    obj
                })
                .collect();
            json!({
                "name": sub.name,
                "description": subcommand_description(command.name, sub.name, command.summary),
                "args": args,
                "flags": flags,
            })
        })
        .collect();
    let examples = command_examples(command.name);
    let fallback_example;
    let examples_json = if examples.is_empty() {
        let first_sub = command.subcommands.first().map(|s| s.name).unwrap_or("");
        fallback_example = if first_sub.is_empty() {
            format!("ferryx-cli {}", command.name)
        } else {
            format!("ferryx-cli {} {}", command.name, first_sub)
        };
        json!([fallback_example])
    } else {
        json!(examples)
    };
    let exit_codes: serde_json::Map<String, Value> = command
        .exit_codes
        .iter()
        .map(|(code, meaning)| ((*code).to_owned(), Value::from(*meaning)))
        .collect();
    Ok(json!({
        "cliVersion": CLI_VERSION,
        "catalogSchemaVersion": CATALOG_SCHEMA_VERSION,
        "name": command.name,
        "summary": command.summary,
        "output": command.output,
        "subcommands": subcommands,
        "examples": examples_json,
        "outputSchema": command_output_schema(command),
        "exitCodes": exit_codes,
    }))
}

/// Entry for `ferryx-cli api ...`; returns the process exit code.
pub fn run_api_cli(args: &[String]) -> i32 {
    let words: Vec<&str> = args.iter().skip(2).map(String::as_str).collect();
    match words.as_slice() {
        ["list"] => {
            println!("{}", list_json());
            0
        }
        ["describe", name] => match describe_json(name) {
            Ok(entry) => {
                println!("{entry}");
                0
            }
            Err(error_json) => {
                eprintln!("{error_json}");
                2
            }
        },
        _ => {
            eprintln!(
                "{}",
                json!({
                    "ok": false,
                    "code": "INVALID_USAGE",
                    "message": API_USAGE,
                })
            );
            2
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    fn argv(words: &[&str]) -> Vec<String> {
        words.iter().map(|word| (*word).to_owned()).collect()
    }

    fn extract_quoted_after(source: &str, needle: &str) -> Vec<String> {
        let mut out = Vec::new();
        let mut rest = source;
        while let Some(idx) = rest.find(needle) {
            rest = &rest[idx + needle.len()..];
            if let Some(end) = rest.find('"') {
                out.push(rest[..end].to_owned());
                rest = &rest[end + 1..];
            } else {
                break;
            }
        }
        out
    }

    fn extract_shared_dispatch_groups(dispatch_src: &str) -> Vec<String> {
        let mut out = Vec::new();
        let marker = "match args.get(1)?.as_str() {";
        let Some(start) = dispatch_src.find(marker) else {
            return out;
        };
        let block = &dispatch_src[start + marker.len()..];
        let end = block.find("};\n").unwrap_or(block.len());
        for line in block[..end].lines() {
            let trimmed = line.trim();
            if let Some(after_quote) = trimmed.strip_prefix('"') {
                if let Some(close) = after_quote.find('"') {
                    let name = &after_quote[..close];
                    if !name.is_empty() && trimmed.contains("=>") {
                        out.push(name.to_owned());
                    }
                }
            }
        }
        out
    }

    #[test]
    fn every_cli_group_is_described() {
        for group in CLI_GROUPS {
            let entry = describe_json(group).unwrap_or_else(|error| panic!("{group}: {error}"));
            assert_eq!(entry["name"], *group);
            assert_eq!(entry["cliVersion"], CLI_VERSION);
            assert_eq!(entry["catalogSchemaVersion"], 2);
            let subs = entry["subcommands"]
                .as_array()
                .unwrap_or_else(|| panic!("{group} has no subcommands array"));
            assert!(!subs.is_empty(), "{group} has no subcommands");
            for sub in subs {
                assert!(
                    sub["description"].as_str().is_some_and(|d| !d.is_empty()),
                    "{group} subcommand `{}` missing description",
                    sub["name"]
                );
            }
            assert!(
                entry["examples"].as_array().is_some_and(|ex| !ex.is_empty()
                    && ex.iter().all(|v| v.as_str().is_some_and(|s| !s.is_empty()))),
                "{group} missing workflow examples"
            );
            assert!(
                entry["outputSchema"]["type"]
                    .as_str()
                    .is_some_and(|t| !t.is_empty()),
                "{group} missing outputSchema.type"
            );
            assert!(
                entry["exitCodes"]["0"].is_string(),
                "{group} documents no success exit code"
            );
        }
        for command in CATALOG {
            assert!(
                CLI_GROUPS.contains(&command.name),
                "{} is catalogued but not a CLI group",
                command.name
            );
        }

        // Parity against actual dispatch sites in bin_entry.rs and cli/dispatch.rs.
        let bin_entry_src = include_str!("../bin_entry.rs");
        let dispatch_src = include_str!("dispatch.rs");
        let mut dispatched = BTreeSet::new();
        for name in extract_quoted_after(bin_entry_src, "group == Some(\"") {
            dispatched.insert(name);
        }
        for name in
            extract_quoted_after(bin_entry_src, "args.get(1).map(String::as_str) == Some(\"")
        {
            dispatched.insert(name);
        }
        for name in extract_shared_dispatch_groups(dispatch_src) {
            dispatched.insert(name);
        }
        assert!(dispatched.contains("vault"), "parity scan must find vault");
        assert!(
            dispatched.contains("core-tools"),
            "parity scan must find core-tools"
        );
        for group in dispatched {
            assert!(
                CLI_GROUPS.contains(&group.as_str()),
                "top-level dispatched group `{group}` is missing from CLI_GROUPS"
            );
        }
    }

    #[test]
    fn api_list_has_one_parsable_entry_per_group() {
        let parsed: Value = serde_json::from_str(&list_json().to_string()).unwrap();
        assert_eq!(parsed["cliVersion"], CLI_VERSION);
        assert_eq!(parsed["catalogSchemaVersion"], 2);
        let commands = parsed["commands"].as_array().unwrap();
        assert_eq!(commands.len(), CLI_GROUPS.len());
        for (command, group) in commands.iter().zip(CLI_GROUPS) {
            assert_eq!(command["name"], *group);
            assert!(command["summary"]
                .as_str()
                .is_some_and(|summary| !summary.is_empty()));
        }
        assert!(CLI_GROUPS.contains(&"vault"));
        assert!(CLI_GROUPS.contains(&"core-tools"));
        assert!(CLI_GROUPS.contains(&"agent-accounts"));
        assert!(CLI_GROUPS.contains(&"exec"));
    }

    #[test]
    fn describe_agents_carries_args_flags_and_exit_codes() {
        let entry = describe_json("agents").unwrap();
        assert_eq!(entry["cliVersion"], CLI_VERSION);
        assert_eq!(entry["catalogSchemaVersion"], 2);
        let subcommand = |name: &str| {
            entry["subcommands"]
                .as_array()
                .unwrap()
                .iter()
                .find(|sub| sub["name"] == name)
                .unwrap()
                .clone()
        };
        let wait = subcommand("wait");
        assert_eq!(
            wait["args"][0],
            json!({ "name": "session", "type": "session-id", "required": true })
        );
        assert!(wait["flags"].as_array().unwrap().contains(&json!({
            "name": "--until",
            "takesValue": true,
            "required": true,
            "enumValues": ["working", "blocked", "idle", "prompt", "any"],
        })));
        let queue = subcommand("queue");
        assert!(queue["flags"].as_array().unwrap().contains(&json!({
            "name": "--mode",
            "takesValue": true,
            "required": false,
            "enumValues": ["after-turn", "interrupt", "next-wake", "at-ms"],
        })));
        let epoch = json!({ "name": "--instance", "takesValue": true, "required": false });
        assert!(
            wait["flags"].as_array().unwrap().contains(&epoch),
            "wait must accept --instance: {wait}"
        );
        let events = subcommand("events");
        assert!(
            events["flags"].as_array().unwrap().contains(&epoch),
            "events must accept --instance: {events}"
        );
        assert_eq!(entry["exitCodes"].as_object().unwrap().len(), 5);
    }

    #[test]
    fn run_documents_every_exit_code_the_runner_returns() {
        use crate::cli::run_window::{
            EXIT_NOT_EXECUTABLE, EXIT_NOT_FOUND, EXIT_USAGE, EXIT_WINDOW_BUSY,
            EXIT_WINDOW_UNAVAILABLE,
        };
        let entry = describe_json("run").unwrap();
        for code in [
            EXIT_USAGE,
            EXIT_WINDOW_UNAVAILABLE,
            EXIT_WINDOW_BUSY,
            EXIT_NOT_EXECUTABLE,
            EXIT_NOT_FOUND,
        ] {
            assert!(
                entry["exitCodes"][code.to_string()].is_string(),
                "run exit code {code}"
            );
        }
        let ask = describe_json("ask").unwrap();
        for code in [
            crate::agent_control::EXIT_INVALID,
            crate::agent_control::EXIT_NOT_FOUND,
            crate::agent_control::EXIT_REFUSED,
            crate::agent_control::EXIT_OTHER,
        ] {
            assert!(
                ask["exitCodes"][code.to_string()].is_string(),
                "ask exit code {code}"
            );
        }
    }

    #[test]
    fn describe_mail_lists_the_agent_command_set() {
        let entry = describe_json("mail").unwrap();
        let names: Vec<&str> = entry["subcommands"]
            .as_array()
            .unwrap()
            .iter()
            .map(|sub| sub["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            names,
            [
                "list",
                "search",
                "read",
                "send",
                "queue",
                "cancel",
                "import-maho"
            ]
        );
        assert_eq!(entry["exitCodes"].as_object().unwrap().len(), 5);
    }

    #[test]
    fn direct_group_is_catalogued() {
        use crate::cli::direct::{
            EXIT_DAEMON_TOO_OLD, EXIT_OK, EXIT_OTHER, EXIT_ROUTE_UNAVAILABLE, EXIT_USAGE,
        };
        assert!(CLI_GROUPS.contains(&"direct"));
        let entry = describe_json("direct").unwrap();
        let names: Vec<&str> = entry["subcommands"]
            .as_array()
            .unwrap()
            .iter()
            .map(|sub| sub["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["status", "probe", "nat"]);
        for code in [
            EXIT_OK,
            EXIT_USAGE,
            EXIT_ROUTE_UNAVAILABLE,
            EXIT_DAEMON_TOO_OLD,
            EXIT_OTHER,
        ] {
            assert!(
                entry["exitCodes"][code.to_string()].is_string(),
                "direct exit code {code}"
            );
        }
        let probe = &entry["subcommands"][1]["flags"];
        assert!(probe.as_array().unwrap().contains(&json!({
            "name": "--route",
            "takesValue": true,
            "required": true,
            "enumValues": ["relay", "direct"],
        })));
    }

    #[cfg(feature = "cloud-host")]
    #[test]
    fn cloud_documents_every_exit_code_it_returns() {
        use crate::cloud_host::cli as cloud;
        let entry = describe_json("cloud").unwrap();
        for code in [
            cloud::EXIT_OK,
            cloud::EXIT_FAILURE,
            cloud::EXIT_USAGE,
            cloud::EXIT_NOT_FOUND,
            cloud::EXIT_REFUSED,
            cloud::EXIT_NO_RELAY_SLOT,
        ] {
            assert!(
                entry["exitCodes"][code.to_string()].is_string(),
                "cloud exit code {code}"
            );
        }
    }

    #[test]
    fn join_documents_every_exit_code_a_redeem_returns() {
        use crate::cli::{
            UP_EXIT_APPROVAL_EXPIRED, UP_EXIT_DENIED, UP_EXIT_KEY_REJECTED, UP_EXIT_OTHER,
            UP_EXIT_PLAN_LIMIT, UP_EXIT_USAGE,
        };
        let entry = describe_json("join").unwrap();
        for code in [
            UP_EXIT_OTHER,
            UP_EXIT_USAGE,
            UP_EXIT_KEY_REJECTED,
            UP_EXIT_DENIED,
            UP_EXIT_APPROVAL_EXPIRED,
            UP_EXIT_PLAN_LIMIT,
        ] {
            assert!(
                entry["exitCodes"][code.to_string()].is_string(),
                "join exit code {code}"
            );
        }
    }

    #[test]
    fn describe_unknown_is_an_error_with_exit_2() {
        let err = describe_json("nonexistent-group").expect_err("unknown group must error");
        let parsed: Value = serde_json::from_str(&err).expect("error must be structured JSON");
        assert_eq!(parsed["ok"], false);
        assert_eq!(parsed["code"], "UNKNOWN_COMMAND");
        assert!(parsed["details"]["suggestions"]
            .as_array()
            .is_some_and(|s| !s.is_empty()));
        assert!(parsed["details"]["knownGroups"]
            .as_array()
            .is_some_and(|k| k.len() == CLI_GROUPS.len()));
        assert_eq!(
            run_api_cli(&argv(&["ferryx-cli", "api", "describe", "nope"])),
            2
        );
        assert_eq!(run_api_cli(&argv(&["ferryx-cli", "api"])), 2);
        assert_eq!(run_api_cli(&argv(&["ferryx-cli", "api", "list"])), 0);
    }

    #[test]
    fn exec_and_agent_accounts_have_v2_enum_metadata() {
        let exec = describe_json("exec").unwrap();
        let signal_sub = exec["subcommands"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["name"] == "signal")
            .unwrap();
        assert!(signal_sub["flags"].as_array().unwrap().contains(&json!({
            "name": "--signal",
            "takesValue": true,
            "required": false,
            "enumValues": ["INT", "TERM", "KILL", "HUP", "QUIT"],
        })));

        let accounts = describe_json("agent-accounts").unwrap();
        let quota = accounts["subcommands"]
            .as_array()
            .unwrap()
            .iter()
            .find(|s| s["name"] == "quota")
            .unwrap();
        assert!(quota["flags"].as_array().unwrap().contains(&json!({
            "name": "--provider",
            "takesValue": true,
            "required": false,
            "enumValues": ["claude", "codex"],
        })));
    }

    #[test]
    fn multi_wait_follow_cli_catalog_and_dispatch_parity() {
        let agents = describe_json("agents").expect("agents group must exist in api catalog");
        let subcommands: Vec<&str> = agents["subcommands"]
            .as_array()
            .expect("subcommands array")
            .iter()
            .filter_map(|entry| entry["name"].as_str())
            .collect();
        for expected in ["wait", "deliver", "queue", "wait-any", "wait-all", "follow"] {
            assert!(
                subcommands.contains(&expected),
                "agents catalog missing subcommand `{expected}`: {subcommands:?}"
            );
        }

        // Single-session wait syntax and new multi-session/follow CLI commands all parse cleanly.
        assert!(ferryx_agent_control::parse_agents_cli(&argv(&[
            "ferryx-cli",
            "agents",
            "wait",
            "s-1",
            "--until",
            "idle",
        ]))
        .is_ok());
        assert!(ferryx_agent_control::parse_agents_cli(&argv(&[
            "ferryx-cli",
            "agents",
            "wait-any",
            "s-1",
            "s-2",
            "--until",
            "idle",
        ]))
        .is_ok());
        assert!(ferryx_agent_control::parse_agents_cli(&argv(&[
            "ferryx-cli",
            "agents",
            "wait-all",
            "s-1",
            "s-2",
            "--until",
            "idle",
        ]))
        .is_ok());
        assert!(ferryx_agent_control::parse_agents_cli(&argv(&[
            "ferryx-cli",
            "agents",
            "deliver",
            "s-1",
            "hello",
            "--expect-conversation",
            "conv-A",
        ]))
        .is_ok());
        assert!(ferryx_agent_control::parse_agents_cli(&argv(&[
            "ferryx-cli",
            "agents",
            "queue",
            "s-1",
            "queued",
            "--mode",
            "after-turn",
            "--expect-conversation",
            "conv-A",
        ]))
        .is_ok());
        assert!(ferryx_agent_control::parse_agents_command(&argv(&[
            "ferryx-cli",
            "agents",
            "follow",
            "s-1",
            "do work",
            "--until",
            "idle",
            "--expect-conversation",
            "conv-A",
        ]))
        .is_ok());
    }
}
