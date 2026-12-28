//! `ferryx-cli api list | describe <group>`: a static, machine-readable catalogue of the
//! user-facing top-level command groups, so agents do not have to parse usage text.
//!
//! Each entry mirrors its group's real parser. A group that is invoked without a sub-verb
//! (`open`, `up`, `mcp`) has one subcommand with the empty name `""`. Multi-word sub-verbs
//! (`goal set`, `cron model`) are named with a single space between the words.
use serde_json::{json, Value};

/// Every user-facing top-level group `ferryx-cli` dispatches on `args[1]`: the ones `ferryx` also
/// offers in `cli/dispatch.rs`, the rest in `bin/cli.rs`.
///
/// Deliberately excluded (not command groups): `--version`/`-V`/`version` (prints the
/// version line), `--daemon` (headless daemon), the Windows `--daemon-supervisor` watchdog,
/// and the internal ssh supervisor / askpass helper modes entered through environment.
pub const CLI_GROUPS: &[&str] = &[
    "agents",
    "supervisor",
    "hub",
    "mcp",
    "open",
    "up",
    "service",
    "daemon",
    "account",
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
    "notify",
    "agent-accounts",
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
                    value!("--mode"),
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
                    required!("--until"),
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
                &[value!("--until"), value!("--timeout-ms"), HOST, JSON],
            ),
            sub!(
                "wait-all",
                &[SESSION],
                &[value!("--until"), value!("--timeout-ms"), HOST, JSON],
            ),
            sub!(
                "follow",
                &[SESSION],
                &[
                    value!("--until"),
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
                &[BOT, value!("--requirement"), value!("--requirements-json"), value!("--mode"), value!("--turn-limit"), JSON],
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
        name: "mcp",
        summary: "Serve the Ferryx MCP server over stdio",
        output: "mcp-stdio",
        subcommands: &[sub!("", &[], &[BOT])],
        exit_codes: &[("0", "server exited"), ("1", "startup failure")],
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
            sub!("snapshot", &[], &[BROWSER_ID]),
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
                &[required!("--machine"), required!("--route"), value!("--samples")],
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
        summary: "Show remote access status or list paired devices",
        output: "text or json (status --json)",
        subcommands: &[
            sub!("status", &[], &[JSON]),
            sub!("pair list", &[], &[]),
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
                &[arg!("job_id", "string"), arg!("signal", "string")],
                &[value!("--host"), value!("--signal"), JSON]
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
            &[required!("--window"), value!("--timeout")]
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
            &[value!("--host"), value!("--provider"), JSON],
        )],
        exit_codes: &[
            ("0", "ok"),
            ("1", "failure reading local or remote account quotas"),
            ("2", "usage error"),
            ("3", "paired host not found"),
            ("4", "refused or unauthorized"),
        ],
    },
];

const API_USAGE: &str = "usage: ferryx-cli api list | ferryx-cli api describe <command>";

/// `{"commands":[{"name","summary"}]}`.
pub fn list_json() -> Value {
    let commands: Vec<Value> = CATALOG
        .iter()
        .map(|command| json!({ "name": command.name, "summary": command.summary }))
        .collect();
    json!({ "commands": commands })
}

/// The full entry for one group, or an error message naming the known groups.
pub fn describe_json(name: &str) -> Result<Value, String> {
    let command = CATALOG
        .iter()
        .find(|command| command.name == name)
        .ok_or_else(|| format!("unknown command `{name}`; known: {}", CLI_GROUPS.join(", ")))?;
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
                .map(|flag| json!({ "name": flag.name, "takesValue": flag.takes_value, "required": flag.required }))
                .collect();
            json!({ "name": sub.name, "args": args, "flags": flags })
        })
        .collect();
    let exit_codes: serde_json::Map<String, Value> = command
        .exit_codes
        .iter()
        .map(|(code, meaning)| ((*code).to_owned(), Value::from(*meaning)))
        .collect();
    Ok(json!({
        "name": command.name,
        "summary": command.summary,
        "output": command.output,
        "subcommands": subcommands,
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
            Err(message) => {
                eprintln!("{message}");
                2
            }
        },
        _ => {
            eprintln!("{API_USAGE}");
            2
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(words: &[&str]) -> Vec<String> {
        words.iter().map(|word| (*word).to_owned()).collect()
    }

    #[test]
    fn every_cli_group_is_described() {
        for group in CLI_GROUPS {
            let entry = describe_json(group).unwrap_or_else(|error| panic!("{group}: {error}"));
            assert_eq!(entry["name"], *group);
            assert!(
                entry["subcommands"]
                    .as_array()
                    .is_some_and(|subs| !subs.is_empty()),
                "{group} has no subcommands"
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
    }

    #[test]
    fn api_list_has_one_parsable_entry_per_group() {
        let parsed: Value = serde_json::from_str(&list_json().to_string()).unwrap();
        let commands = parsed["commands"].as_array().unwrap();
        assert_eq!(commands.len(), CLI_GROUPS.len());
        for (command, group) in commands.iter().zip(CLI_GROUPS) {
            assert_eq!(command["name"], *group);
            assert!(command["summary"]
                .as_str()
                .is_some_and(|summary| !summary.is_empty()));
        }
    }

    #[test]
    fn describe_agents_carries_args_flags_and_exit_codes() {
        let entry = describe_json("agents").unwrap();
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
        assert!(wait["flags"]
            .as_array()
            .unwrap()
            .contains(&json!({ "name": "--until", "takesValue": true, "required": true })));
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
        assert!(probe
            .as_array()
            .unwrap()
            .contains(&json!({ "name": "--route", "takesValue": true, "required": true })));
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
        assert!(describe_json("nope").is_err());
        assert_eq!(
            run_api_cli(&argv(&["ferryx-cli", "api", "describe", "nope"])),
            2
        );
        assert_eq!(run_api_cli(&argv(&["ferryx-cli", "api"])), 2);
        assert_eq!(run_api_cli(&argv(&["ferryx-cli", "api", "list"])), 0);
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
        for expected in [
            "wait",
            "deliver",
            "queue",
            "wait-any",
            "wait-all",
            "follow",
        ] {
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
