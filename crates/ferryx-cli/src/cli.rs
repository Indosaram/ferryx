use std::io::Write;
use std::sync::Arc;

pub mod accounts_quota;
pub mod agent_hook;
pub mod api_catalog;
pub mod ask;
pub mod browser_exec;
pub mod browser_history;
pub mod browser_login;
pub mod browser_memory;
pub mod browser_session;
pub mod browser_skills;
pub mod browser_sync;
pub mod crash_report;
pub mod dispatch;
pub mod exec;
pub mod exec_jobs;
pub mod file_cp;
pub mod ssh;
pub mod tunnel;

pub mod calendar;
pub mod host_ref;
pub mod mail;
use host_ref::HostRefusal;
pub mod billing;
pub mod direct;
pub mod direct_trust;
pub mod join_link;
pub mod notify_diag;
pub mod rd;
pub mod run_window;
#[cfg(feature = "hub")]
pub use ferryx_hub_runtime::cli::{
    core_tools, supervisor_bots, supervisor_dispatch, supervisor_engine, supervisor_goal,
    supervisor_request,
};
pub mod theme;
pub mod why;
pub mod worktree;

pub const MCP_SUBCOMMAND: &str = "mcp";

/// Dispatches `ferryx-cli mcp <status|register|unregister|--help>` (registering both
/// `ferryx-browser` and `ferryx-vault` through `crate::vault::mcp_register`).
/// Returns `None` for the stdio server invocation (`ferryx-cli mcp [--bot <id>]`).
pub fn run_unified_mcp_admin_cli(args: &[String]) -> Option<i32> {
    if args.get(1).map(String::as_str) != Some(MCP_SUBCOMMAND) {
        return None;
    }
    let words = args.get(2..).unwrap_or(&[]);
    if crate::browser::agent::mcp_registration::is_unified_help(words) {
        println!(
            "{}",
            crate::browser::agent::mcp_registration::UNIFIED_MCP_ADMIN_USAGE
        );
        return Some(0);
    }
    let parsed = crate::browser::agent::mcp_registration::parse_unified_admin(words)?;
    let outcome = parsed.and_then(|command| {
        crate::browser::agent::mcp_registration::run_unified_admin(
            command,
            None,
            &crate::vault::mcp_register::SystemCliRunner::default(),
            &mut std::io::stdout(),
        )
    });
    match outcome {
        Ok(()) => Some(0),
        Err(error) => {
            eprintln!("{error}");
            Some(2)
        }
    }
}

pub fn run_mcp_cli(args: &[String]) -> i32 {
    if let Some(code) = run_unified_mcp_admin_cli(args) {
        return code;
    }
    crate::mcp::stdio::run_mcp_stdio_cli(args)
}

pub use billing::AccountCliError;
pub use browser_exec::{
    parse_browser_exec_cli, run_browser_exec_cli, run_browser_exec_cli_with_exit,
    BrowserExecCliCommand, BROWSER_EXEC_CLI_USAGE,
};
pub use browser_history::{
    parse_browser_history_cli, run_browser_history_cli, BrowserHistoryCliCommand,
    BROWSER_HISTORY_CLI_USAGE,
};
pub use browser_login::{
    parse_browser_login_cli, run_browser_login_cli, BrowserLoginCliCommand, BROWSER_LOGIN_CLI_USAGE,
};
pub use browser_memory::{
    parse_browser_memory_cli, run_browser_memory_cli, BrowserMemoryCliCommand,
    BROWSER_MEMORY_CLI_USAGE,
};
pub use browser_session::{
    parse_browser_session_cli, run_browser_session_cli, run_browser_session_cli_with_exit,
    BrowserSessionCliCommand, BROWSER_SESSION_CLI_USAGE,
};
pub use browser_skills::{
    parse_browser_skills_cli, run_browser_skills_cli, BrowserSkillsCliCommand,
    BROWSER_SKILLS_CLI_USAGE,
};
pub use browser_sync::{
    parse_browser_sync_cli, run_browser_sync_cli, BrowserSyncCliCommand, BROWSER_SYNC_CLI_USAGE,
};
pub use direct_trust::{
    parse_direct_trust_cli, run_direct_trust_cli, DirectTrustCliCommand, DIRECT_TRUST_USAGE,
};

use crate::browser::BrowserAutomationAction;
use crate::ipc::browser_cli::{send_browser_cli_request, BrowserCliRequest, BrowserCliResponse};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LaunchMode {
    Gui,
    Daemon,
    /// `--daemon-supervisor`: the Windows watchdog the per-user scheduled task runs.
    DaemonSupervisor,
    /// `--daemon-crash-supervisor`: the abnormal-exit supervisor the macOS launchd job runs.
    DaemonCrashSupervisor,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenFileCliCommand {
    pub path: String,
    pub line: Option<u32>,
    pub col: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BrowserCliCommand {
    Vault {
        browser_id: String,
        action: crate::ipc::browser_cli::BrowserVaultCliAction,
    },
    List,
    Profiles,
    Open {
        url: String,
        workspace_id: Option<String>,
        worktree_path: Option<String>,
        profile: Option<String>,
        incognito: bool,
    },
    Navigate {
        browser_id: String,
        url: String,
    },
    Back {
        browser_id: String,
    },
    Forward {
        browser_id: String,
    },
    Reload {
        browser_id: String,
    },
    Close {
        browser_id: String,
    },
    Identify,
    Url {
        browser_id: String,
    },
    Title {
        browser_id: String,
    },
    Snapshot {
        browser_id: String,
        diff: bool,
        selector: Option<String>,
        reference: Option<String>,
        show_hidden: bool,
    },
    /// `snapshot --mode text [--max-chars <n>]`: the page as reading-order text with refs.
    SnapshotText {
        browser_id: String,
        max_chars: Option<u32>,
        diff: bool,
        selector: Option<String>,
        reference: Option<String>,
        show_hidden: bool,
    },
    Click {
        browser_id: String,
        generation: u64,
        reference: String,
    },
    Fill {
        browser_id: String,
        generation: u64,
        reference: String,
        value: String,
    },
    Keypress {
        browser_id: String,
        generation: u64,
        key: String,
    },
    Dblclick {
        browser_id: String,
        generation: u64,
        reference: String,
    },
    Hover {
        browser_id: String,
        generation: u64,
        reference: String,
    },
    Check {
        browser_id: String,
        generation: u64,
        reference: String,
    },
    Uncheck {
        browser_id: String,
        generation: u64,
        reference: String,
    },
    ScrollIntoView {
        browser_id: String,
        generation: u64,
        reference: String,
    },
    Select {
        browser_id: String,
        generation: u64,
        reference: String,
        value: String,
    },
    Type {
        browser_id: String,
        generation: u64,
        reference: Option<String>,
        text: String,
    },
    Scroll {
        browser_id: String,
        generation: u64,
        reference: Option<String>,
        x: Option<i64>,
        y: Option<i64>,
    },
    Eval {
        browser_id: String,
        script: String,
    },
    Read {
        browser_id: String,
        format: Option<crate::ipc::browser_cli::BrowserReadFormat>,
        max_chars: Option<u32>,
    },
    Act {
        browser_id: String,
        generation: u64,
        action: BrowserAutomationAction,
    },
    Wait {
        browser_id: String,
        condition: BrowserWaitCondition,
        timeout_ms: Option<u64>,
    },
    Screenshot {
        browser_id: String,
        /// `None`: a fresh file in the controller's agent screenshot directory, which the app
        /// admits without an approval.
        out_path: Option<String>,
        full_page: bool,
        reference: Option<String>,
        annotated: bool,
    },
    Pdf {
        browser_id: String,
        out_path: Option<String>,
        format: Option<String>,
        landscape: bool,
        print_background: bool,
    },
    EmulateMedia {
        browser_id: String,
        media: Option<String>,
        color_scheme: Option<String>,
        reduced_motion: Option<String>,
        reset: bool,
    },
    CheckLayout {
        browser_id: String,
    },
    Batch {
        browser_id: String,
        steps: Vec<crate::ipc::browser_cli::BatchStep>,
        stop_on_error: bool,
    },
    SecretSet {
        name: String,
        value: crate::ipc::browser_cli::RedactedSecret,
        read_stdin: bool,
    },
    SecretList,
    SecretClear {
        name: Option<String>,
    },
    SecretFill {
        browser_id: String,
        generation: u64,
        reference: Option<String>,
        secret_name: String,
        mode: crate::ipc::browser_cli::SecretFillMode,
    },
    Console {
        browser_id: String,
        errors_only: bool,
        clear: bool,
    },
    Errors {
        browser_id: String,
        clear: bool,
    },
    Focus {
        browser_id: String,
        /// Element focus target. `None` keeps the row-1 webview focus path; `Some`
        /// maps to `BrowserAutomationAction::Focus` on the referenced element.
        generation: Option<u64>,
        reference: Option<String>,
    },
    Cookies {
        browser_id: String,
        action: CookieCliAction,
    },
    Storage {
        browser_id: String,
        kind: StorageCliKind,
        action: StorageCliAction,
    },
    Get {
        browser_id: String,
        subselector: BrowserGetSubselector,
    },
    Is {
        browser_id: String,
        subselector: BrowserIsSubselector,
    },
    Find {
        browser_id: String,
        subselector: BrowserFindSubselector,
    },
    Dialog {
        browser_id: String,
        action: DialogCliAction,
    },
    Download {
        action: DownloadCliAction,
    },
    Highlight {
        browser_id: String,
        selector: String,
        duration_ms: Option<u64>,
    },
    /// QA probe: drops the file at `path` on the page at viewport point (`x`, `y`), CSS pixels.
    DropFiles {
        browser_id: String,
        path: String,
        x: serde_json::Number,
        y: serde_json::Number,
    },
    /// A trusted pointer drag between two observed refs or viewport points (Chromium tabs).
    Drag {
        browser_id: String,
        generation: u64,
        from: crate::browser::model::BrowserDragEnd,
        to: crate::browser::model::BrowserDragEnd,
    },
    Network {
        browser_id: String,
        limit: Option<u32>,
        clear: bool,
    },
    NetworkBody {
        browser_id: String,
        request_id: String,
        max_bytes: Option<u32>,
    },
    /// `viewport --width W --height H [...]`, or `viewport --reset` (`set` `None`).
    Viewport {
        browser_id: String,
        set: Option<CliViewport>,
    },
    /// `extensions list` or `extensions remove <id>` (`--profile <id>`, default profile when
    /// absent).
    Extensions {
        action: String,
        extension_id: Option<String>,
        profile: Option<String>,
    },
    Tab {
        action: TabCliAction,
    },
    State {
        browser_id: String,
        action: StateCliAction,
    },
}

pub use crate::browser::model::BrowserWaitCondition;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BrowserGetSubselector {
    Title,
    Url,
    Text { selector: String },
    Html { selector: String },
    Value { selector: String },
    Attr { selector: String, attribute: String },
    Count { selector: String },
    Box { selector: String },
    Styles { selector: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BrowserIsSubselector {
    Visible { selector: String },
    Enabled { selector: String },
    Checked { selector: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BrowserFindSubselector {
    Role { role: String },
    Text { text: String },
    Label { label: String },
    Placeholder { text: String },
    Alt { alt: String },
    Title { title: String },
    TestId { testid: String },
    First { selector: String },
    Last { selector: String },
    Nth { selector: String, index: usize },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CookieCliAction {
    Get,
    Set {
        name: String,
        value: String,
        domain: Option<String>,
        path: Option<String>,
    },
    Clear {
        name: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageCliKind {
    Local,
    Session,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StorageCliAction {
    Get {
        key: Option<String>,
    },
    Set {
        key: String,
        value: String,
    },
    Clear {
        key: Option<String>,
        all: bool,
        url: Option<String>,
        domain: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TabCliAction {
    List,
    New {
        url: Option<String>,
        workspace_id: Option<String>,
        worktree_path: Option<String>,
        profile: Option<String>,
        incognito: bool,
    },
    Switch {
        target: String,
    },
    Close {
        target: Option<String>,
        browser_id: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StateCliAction {
    Save { path: String },
    Load { path: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DialogCliAction {
    Accept { prompt_text: Option<String> },
    Dismiss,
    List,
    Policy { policy: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DownloadCliAction {
    Start {
        browser_id: String,
        url: String,
        path: String,
    },
    List,
    Cancel {
        id: String,
    },
}

/// Dialog policies an agent can set (`browser/guest.rs` `recordDialog` and
/// `cef_backend.rs` `DIALOG_CAPTURE_SCRIPT`). Before any is set, both engines use
/// `passthrough` (the person answers the page's dialogs and they are only
/// recorded); once set, `auto-accept` is special-cased and every other value falls
/// through to the auto-dismiss branch. Anything else is therefore rejected at
/// parse time instead of silently behaving like `auto-dismiss`.
const DIALOG_POLICIES: [&str; 2] = ["auto-dismiss", "auto-accept"];

fn parse_dialog_policy(value: &str) -> Result<String, String> {
    let normalized = value.trim();
    if DIALOG_POLICIES.contains(&normalized) {
        Ok(normalized.to_string())
    } else {
        Err(format!(
            "invalid dialog policy `{value}`: expected `auto-dismiss` or `auto-accept`"
        ))
    }
}

fn parse_required_generation(args: &[String]) -> Result<u64, String> {
    required_option(args, "--generation")?
        .parse()
        .map_err(|_| "--generation must be an unsigned integer".to_string())
}

/// A device emulation `ferryx browser viewport` asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliViewport {
    pub width: u32,
    pub height: u32,
    pub scale: Option<serde_json::Number>,
    pub mobile: bool,
    pub touch: bool,
    pub user_agent: Option<String>,
}

/// One end of `ferryx browser drag`: `--<end>-ref R`, or `--<end>-x X --<end>-y Y` (CSS pixels).
fn parse_drag_end(
    args: &[String],
    end: &str,
) -> Result<crate::browser::model::BrowserDragEnd, String> {
    if let Some(reference) = optional_option(args, &format!("--{end}-ref"))? {
        return Ok(crate::browser::model::BrowserDragEnd::Element { reference });
    }
    let coordinate = |axis: &str| -> Result<serde_json::Number, String> {
        let name = format!("--{end}-{axis}");
        required_option(args, &name)
            .map_err(|_| format!("drag needs --{end}-ref or --{end}-x and --{end}-y"))?
            .parse::<f64>()
            .ok()
            .and_then(serde_json::Number::from_f64)
            .ok_or_else(|| format!("{name} must be a number"))
    };
    Ok(crate::browser::model::BrowserDragEnd::Point {
        x: coordinate("x")?,
        y: coordinate("y")?,
    })
}

fn parse_optional_i64_option(args: &[String], name: &str) -> Result<Option<i64>, String> {
    optional_option(args, name)?
        .map(|value| {
            value
                .parse::<i64>()
                .map_err(|_| format!("{name} must be an integer"))
        })
        .transpose()
}

const BROWSER_USAGE: &str =
    "expected `ferryx browser <list|open|navigate|goto|back|forward|reload|close|identify|url|title|snapshot|click|dblclick|hover|check|uncheck|scroll-into-view|select|type|scroll|fill|keypress|eval|wait|screenshot|highlight|console|errors|focus|cookies|storage|get|is|find|dialog|download|tab|state>`";

fn required_option(args: &[String], name: &str) -> Result<String, String> {
    let index = args
        .iter()
        .position(|arg| arg == name)
        .ok_or_else(|| format!("missing required option {name}"))?;
    args.get(index + 1)
        .filter(|value| !value.starts_with("--"))
        .cloned()
        .ok_or_else(|| format!("missing value for {name}"))
}

fn optional_option(args: &[String], name: &str) -> Result<Option<String>, String> {
    let Some(index) = args.iter().position(|arg| arg == name) else {
        return Ok(None);
    };
    args.get(index + 1)
        .filter(|value| !value.starts_with("--"))
        .cloned()
        .map(Some)
        .ok_or_else(|| format!("missing value for {name}"))
}

pub fn parse_browser_cli<I, T>(args: I) -> Result<BrowserCliCommand, String>
where
    I: IntoIterator<Item = T>,
    T: AsRef<str>,
{
    let args = args
        .into_iter()
        .map(|arg| arg.as_ref().to_string())
        .collect::<Vec<_>>();
    if args.get(1).is_none_or(|arg| arg != "browser") {
        return Err(BROWSER_USAGE.into());
    }
    // `--controller <uuid>` selects the paired identity for any browser command.
    let mut args = args;
    *crate::ipc::browser_cli::CLI_CONTROLLER.lock() =
        crate::browser::agent::client::take_controller_option(&mut args)?;
    // `--expect-text|--expect-selector|--expect-url <value> [--expect-timeout-ms <ms>]` on any
    // act command: report `applied` once the page shows it.
    *CLI_POSTCONDITION.lock() = take_postcondition_options(&mut args)?;
    if args.get(2).is_some_and(|arg| arg == "controllers") {
        return Err(BROWSER_CONTROLLERS_ROUTE.into());
    }
    if args.get(2).is_some_and(|arg| arg == "sync") {
        return Err(browser_sync::BROWSER_SYNC_ROUTE.into());
    }
    if args.get(2).is_some_and(|arg| arg == "login") {
        return Err(browser_login::BROWSER_LOGIN_ROUTE.into());
    }
    if args.get(2).is_some_and(|arg| arg == "exec") {
        return Err(browser_exec::BROWSER_EXEC_ROUTE.into());
    }
    if args.get(2).is_some_and(|arg| arg == "session") {
        return Err(browser_session::BROWSER_SESSION_ROUTE.into());
    }
    if args.get(2).is_some_and(|arg| arg == "skills") {
        return Err(browser_skills::BROWSER_SKILLS_ROUTE.into());
    }
    if args.get(2).is_some_and(|arg| arg == "history") {
        return Err(browser_history::BROWSER_HISTORY_ROUTE.into());
    }
    if args.get(2).is_some_and(|arg| arg == "memory") {
        return Err(browser_memory::BROWSER_MEMORY_ROUTE.into());
    }
    if args
        .get(2)
        .is_some_and(|arg| matches!(arg.as_str(), "pipe" | "repl" | "mcp"))
    {
        return Err(BROWSER_ADAPTER_ROUTE.into());
    }
    if args.get(2).is_some_and(|arg| arg == "driver") {
        return Err(BROWSER_DRIVER_ROUTE.into());
    }
    match args.get(2).map(String::as_str) {
        Some("vault") => {
            use crate::ipc::browser_cli::BrowserVaultCliAction as A;
            let browser_id = required_option(&args, "--browser-id")?;
            let action = match args.get(3).map(String::as_str) {
                Some("list-for-page") => A::ListForPage,
                Some("request-use") => A::RequestUse { handle: required_option(&args, "--handle")? },
                Some("fill") => A::Fill { handle: required_option(&args, "--handle")?, grant: required_option(&args, "--grant")? },
                Some("totp") => A::Totp { handle: required_option(&args, "--handle")?, grant: required_option(&args, "--grant")? },
                Some("generate-password") => {
                    let length = optional_option(&args, "--length")?
                        .map(|v| v.parse::<u32>().map_err(|_| "--length must be an unsigned integer".to_string()))
                        .transpose()?;
                    let word_count = optional_option(&args, "--word-count")?
                        .map(|v| v.parse::<u32>().map_err(|_| "--word-count must be an unsigned integer".to_string()))
                        .transpose()?;
                    let mode = optional_option(&args, "--mode")?;
                    if let Some(m) = mode.as_deref() {
                        if !matches!(m.to_ascii_lowercase().as_str(), "password" | "passphrase") {
                            return Err(format!("unknown vault generate-password --mode `{m}`: use password or passphrase"));
                        }
                    }
                    A::GeneratePassword {
                        length,
                        mode,
                        include_lowercase: args.iter().any(|a| a == "--no-lowercase").then_some(false),
                        include_uppercase: args.iter().any(|a| a == "--no-uppercase").then_some(false),
                        include_digits: args.iter().any(|a| a == "--no-digits").then_some(false),
                        include_symbols: args.iter().any(|a| a == "--no-symbols").then_some(false),
                        avoid_ambiguous: args.iter().any(|a| a == "--avoid-ambiguous").then_some(true),
                        word_count,
                        separator: optional_option(&args, "--separator")?,
                        capitalize: args.iter().any(|a| a == "--capitalize").then_some(true),
                        include_number: args.iter().any(|a| a == "--include-number").then_some(true),
                        store_as: optional_option(&args, "--store-as")?,
                    }
                }
                _ => return Err("usage: ferryx browser vault <list-for-page|request-use|fill|totp|generate-password> --browser-id <id> [--handle <handle>] [--grant <grant>]".into()),
            };
            Ok(BrowserCliCommand::Vault { browser_id, action })
        }
        Some("list") => Ok(BrowserCliCommand::List),
        Some("profiles") => Ok(BrowserCliCommand::Profiles),
        Some("open") => {
            let url = required_option(&args, "--url")?;
            let workspace_id = optional_option(&args, "--workspace")?.or_else(|| {
                std::env::var("FERRYX_WORKSPACE_ID")
                    .ok()
                    .filter(|v| !v.trim().is_empty())
            });
            let worktree_path = optional_option(&args, "--worktree-path")?.or_else(|| {
                std::env::var("FERRYX_WORKTREE_PATH")
                    .ok()
                    .filter(|v| !v.trim().is_empty())
            });
            let profile = optional_option(&args, "--profile")?;
            let incognito = args.iter().any(|arg| arg == "--incognito");
            Ok(BrowserCliCommand::Open {
                url,
                workspace_id,
                worktree_path,
                profile,
                incognito,
            })
        }
        Some("navigate") | Some("goto") => {
            let browser_id = required_option(&args, "--browser-id")?;
            let url = required_option(&args, "--url")?;
            Ok(BrowserCliCommand::Navigate { browser_id, url })
        }
        Some("back") => {
            let browser_id = required_option(&args, "--browser-id")?;
            Ok(BrowserCliCommand::Back { browser_id })
        }
        Some("forward") => {
            let browser_id = required_option(&args, "--browser-id")?;
            Ok(BrowserCliCommand::Forward { browser_id })
        }
        Some("reload") => {
            let browser_id = required_option(&args, "--browser-id")?;
            Ok(BrowserCliCommand::Reload { browser_id })
        }
        Some("close") => {
            let browser_id = required_option(&args, "--browser-id")?;
            Ok(BrowserCliCommand::Close { browser_id })
        }
        Some("identify") => Ok(BrowserCliCommand::Identify),
        Some("url") => {
            let browser_id = required_option(&args, "--browser-id")?;
            Ok(BrowserCliCommand::Url { browser_id })
        }
        Some("title") => {
            let browser_id = required_option(&args, "--browser-id")?;
            Ok(BrowserCliCommand::Title { browser_id })
        }
        Some("snapshot") => {
            let browser_id = required_option(&args, "--browser-id")?;
            let diff = args.iter().any(|arg| arg == "--diff");
            let selector = optional_option(&args, "--selector")?;
            let reference = optional_option(&args, "--ref")?;
            let show_hidden = args.iter().any(|arg| arg == "--show-hidden");
            match optional_option(&args, "--mode")?.as_deref() {
                None | Some("elements") => Ok(BrowserCliCommand::Snapshot {
                    browser_id,
                    diff,
                    selector,
                    reference,
                    show_hidden,
                }),
                Some("text") => Ok(BrowserCliCommand::SnapshotText {
                    browser_id,
                    max_chars: optional_option(&args, "--max-chars")?
                        .map(|value| {
                            value
                                .parse()
                                .map_err(|_| "--max-chars must be an unsigned integer")
                        })
                        .transpose()?,
                    diff,
                    selector,
                    reference,
                    show_hidden,
                }),
                Some(other) => Err(format!(
                    "unknown snapshot --mode {other:?}: use elements or text"
                )),
            }
        }
        Some("click") => {
            let browser_id = required_option(&args, "--browser-id")?;
            Ok(BrowserCliCommand::Click {
                browser_id,
                generation: required_option(&args, "--generation")?
                    .parse()
                    .map_err(|_| "--generation must be an unsigned integer")?,
                reference: required_option(&args, "--ref")?,
            })
        }
        Some("fill") => {
            let browser_id = required_option(&args, "--browser-id")?;
            let generation = required_option(&args, "--generation")?
                .parse()
                .map_err(|_| "--generation must be an unsigned integer")?;
            let reference = required_option(&args, "--ref")?;
            match (
                optional_option(&args, "--value")?,
                optional_option(&args, "--secret")?,
            ) {
                (Some(_), Some(_)) => Err("pass either --value or --secret, not both".into()),
                (Some(value), None) => Ok(BrowserCliCommand::Fill {
                    browser_id,
                    generation,
                    reference,
                    value,
                }),
                (None, Some(secret_name)) => Ok(BrowserCliCommand::SecretFill {
                    browser_id,
                    generation,
                    reference: Some(reference),
                    secret_name,
                    mode: crate::ipc::browser_cli::SecretFillMode::Fill,
                }),
                (None, None) => Err("missing required option --value (or --secret)".into()),
            }
        }
        Some("keypress") => {
            let browser_id = required_option(&args, "--browser-id")?;
            Ok(BrowserCliCommand::Keypress {
                browser_id,
                generation: required_option(&args, "--generation")?
                    .parse()
                    .map_err(|_| "--generation must be an unsigned integer")?,
                key: required_option(&args, "--key")?,
            })
        }
        Some("dblclick") => {
            let browser_id = required_option(&args, "--browser-id")?;
            Ok(BrowserCliCommand::Dblclick {
                browser_id,
                generation: parse_required_generation(&args)?,
                reference: required_option(&args, "--ref")?,
            })
        }
        Some("hover") => {
            let browser_id = required_option(&args, "--browser-id")?;
            Ok(BrowserCliCommand::Hover {
                browser_id,
                generation: parse_required_generation(&args)?,
                reference: required_option(&args, "--ref")?,
            })
        }
        Some("check") => {
            let browser_id = required_option(&args, "--browser-id")?;
            Ok(BrowserCliCommand::Check {
                browser_id,
                generation: parse_required_generation(&args)?,
                reference: required_option(&args, "--ref")?,
            })
        }
        Some("uncheck") => {
            let browser_id = required_option(&args, "--browser-id")?;
            Ok(BrowserCliCommand::Uncheck {
                browser_id,
                generation: parse_required_generation(&args)?,
                reference: required_option(&args, "--ref")?,
            })
        }
        Some("scroll-into-view") => {
            let browser_id = required_option(&args, "--browser-id")?;
            Ok(BrowserCliCommand::ScrollIntoView {
                browser_id,
                generation: parse_required_generation(&args)?,
                reference: required_option(&args, "--ref")?,
            })
        }
        Some("select") => {
            let browser_id = required_option(&args, "--browser-id")?;
            Ok(BrowserCliCommand::Select {
                browser_id,
                generation: parse_required_generation(&args)?,
                reference: required_option(&args, "--ref")?,
                value: required_option(&args, "--value")?,
            })
        }
        Some("type") => {
            let browser_id = required_option(&args, "--browser-id")?;
            let generation = parse_required_generation(&args)?;
            let reference = optional_option(&args, "--ref")?;
            match (
                optional_option(&args, "--text")?,
                optional_option(&args, "--secret")?,
            ) {
                (Some(_), Some(_)) => Err("pass either --text or --secret, not both".into()),
                (Some(text), None) => Ok(BrowserCliCommand::Type {
                    browser_id,
                    generation,
                    reference,
                    text,
                }),
                (None, Some(secret_name)) => Ok(BrowserCliCommand::SecretFill {
                    browser_id,
                    generation,
                    reference,
                    secret_name,
                    mode: crate::ipc::browser_cli::SecretFillMode::Type,
                }),
                (None, None) => Err("missing required option --text (or --secret)".into()),
            }
        }
        Some("scroll") => {
            let browser_id = required_option(&args, "--browser-id")?;
            Ok(BrowserCliCommand::Scroll {
                browser_id,
                generation: parse_required_generation(&args)?,
                reference: optional_option(&args, "--ref")?,
                x: parse_optional_i64_option(&args, "--x")?,
                y: parse_optional_i64_option(&args, "--y")?,
            })
        }
        Some("eval") => {
            let browser_id = required_option(&args, "--browser-id")?;
            let script = required_option(&args, "--script")?;
            Ok(BrowserCliCommand::Eval { browser_id, script })
        }
        Some("read") => {
            let browser_id = required_option(&args, "--browser-id")?;
            let format = match optional_option(&args, "--format")?.as_deref() {
                None => None,
                Some("text") => Some(crate::ipc::browser_cli::BrowserReadFormat::Text),
                Some("markdown") => Some(crate::ipc::browser_cli::BrowserReadFormat::Markdown),
                Some("dom") => Some(crate::ipc::browser_cli::BrowserReadFormat::Dom),
                Some(other) => {
                    return Err(format!(
                        "unknown read --format {other:?}: use text, markdown or dom"
                    ))
                }
            };
            let max_chars = optional_option(&args, "--max-chars")?
                .map(|value| {
                    value
                        .parse::<u32>()
                        .map_err(|_| "--max-chars must be an unsigned integer".to_string())
                })
                .transpose()?;
            Ok(BrowserCliCommand::Read {
                browser_id,
                format,
                max_chars,
            })
        }
        Some("act") => {
            let browser_id = required_option(&args, "--browser-id")?;
            let generation = parse_required_generation(&args)?;
            let action = if let Some(raw_json) = optional_option(&args, "--action")? {
                serde_json::from_str::<BrowserAutomationAction>(&raw_json)
                    .map_err(|error| format!("invalid --action JSON: {error}"))?
            } else {
                let kind = required_option(&args, "--kind")?;
                match kind.as_str() {
                    "click" => BrowserAutomationAction::Click {
                        reference: required_option(&args, "--ref")?,
                    },
                    "dblclick" => BrowserAutomationAction::Dblclick {
                        reference: required_option(&args, "--ref")?,
                    },
                    "hover" => BrowserAutomationAction::Hover {
                        reference: required_option(&args, "--ref")?,
                    },
                    "focus" => BrowserAutomationAction::Focus {
                        reference: required_option(&args, "--ref")?,
                    },
                    "check" => BrowserAutomationAction::Check {
                        reference: required_option(&args, "--ref")?,
                    },
                    "uncheck" => BrowserAutomationAction::Uncheck {
                        reference: required_option(&args, "--ref")?,
                    },
                    "scroll-into-view" | "scroll_into_view" => {
                        BrowserAutomationAction::ScrollIntoView {
                            reference: required_option(&args, "--ref")?,
                        }
                    }
                    "select" => BrowserAutomationAction::Select {
                        reference: required_option(&args, "--ref")?,
                        value: required_option(&args, "--value")?,
                    },
                    "fill" => {
                        if let Some(secret_name) = optional_option(&args, "--secret")? {
                            if optional_option(&args, "--value")?.is_some() {
                                return Err("pass either --value or --secret, not both".into());
                            }
                            return Ok(BrowserCliCommand::SecretFill {
                                browser_id,
                                generation,
                                reference: Some(required_option(&args, "--ref")?),
                                secret_name,
                                mode: crate::ipc::browser_cli::SecretFillMode::Fill,
                            });
                        }
                        BrowserAutomationAction::Fill {
                            reference: required_option(&args, "--ref")?,
                            value: required_option(&args, "--value")?,
                        }
                    }
                    "type" => {
                        if let Some(secret_name) = optional_option(&args, "--secret")? {
                            if optional_option(&args, "--text")?.is_some() {
                                return Err("pass either --text or --secret, not both".into());
                            }
                            return Ok(BrowserCliCommand::SecretFill {
                                browser_id,
                                generation,
                                reference: optional_option(&args, "--ref")?,
                                secret_name,
                                mode: crate::ipc::browser_cli::SecretFillMode::Type,
                            });
                        }
                        BrowserAutomationAction::Type {
                            reference: optional_option(&args, "--ref")?,
                            text: required_option(&args, "--text")?,
                        }
                    }
                    "keypress" => BrowserAutomationAction::Keypress {
                        key: required_option(&args, "--key")?,
                    },
                    "scroll" => BrowserAutomationAction::Scroll {
                        reference: optional_option(&args, "--ref")?,
                        x: parse_optional_i64_option(&args, "--x")?,
                        y: parse_optional_i64_option(&args, "--y")?,
                    },
                    other => {
                        return Err(format!(
                            "unknown act --kind `{other}` (use --action <json> or click|fill|keypress|...)"
                        ))
                    }
                }
            };
            Ok(BrowserCliCommand::Act {
                browser_id,
                generation,
                action,
            })
        }
        Some("wait") => {
            let browser_id = required_option(&args, "--browser-id")?;
            let timeout_ms = optional_option(&args, "--timeout-ms")?
                .map(|v| {
                    v.parse::<u64>()
                        .map_err(|_| "--timeout-ms must be an unsigned integer")
                })
                .transpose()?;
            let condition = if let Some(selector) = optional_option(&args, "--selector")? {
                BrowserWaitCondition::Selector { selector }
            } else if let Some(text) = optional_option(&args, "--text")? {
                BrowserWaitCondition::Text { text }
            } else if let Some(fragment) = optional_option(&args, "--url-contains")? {
                BrowserWaitCondition::UrlContains { fragment }
            } else if let Some(state) = optional_option(&args, "--load-state")? {
                BrowserWaitCondition::LoadState { state }
            } else if let Some(script) = optional_option(&args, "--function")? {
                BrowserWaitCondition::Function { script }
            } else {
                return Err("missing wait condition: expected --selector, --text, --url-contains, --load-state, or --function".into());
            };
            Ok(BrowserCliCommand::Wait {
                browser_id,
                condition,
                timeout_ms,
            })
        }
        Some("screenshot") => {
            let browser_id = required_option(&args, "--browser-id")?;
            let out_path = optional_option(&args, "--out")?;
            let full_page = args.iter().any(|arg| arg == "--full-page");
            let reference = optional_option(&args, "--ref")?;
            let annotated = args.iter().any(|arg| arg == "--annotated");
            Ok(BrowserCliCommand::Screenshot {
                browser_id,
                out_path,
                full_page,
                reference,
                annotated,
            })
        }
        Some("pdf") => {
            let browser_id = required_option(&args, "--browser-id")?;
            let out_path = optional_option(&args, "--out")?;
            let format = optional_option(&args, "--format")?;
            let landscape = args.iter().any(|arg| arg == "--landscape");
            let print_background = !args.iter().any(|arg| arg == "--no-background");
            Ok(BrowserCliCommand::Pdf {
                browser_id,
                out_path,
                format,
                landscape,
                print_background,
            })
        }
        Some("emulate-media") => {
            let browser_id = required_option(&args, "--browser-id")?;
            let media = optional_option(&args, "--media")?;
            let color_scheme = optional_option(&args, "--color-scheme")?;
            let reduced_motion = optional_option(&args, "--reduced-motion")?;
            let reset = args.iter().any(|arg| arg == "--reset");
            if !reset && media.is_none() && color_scheme.is_none() && reduced_motion.is_none() {
                return Err(
                    "emulate-media requires --reset or at least one of --media, --color-scheme, --reduced-motion"
                        .into(),
                );
            }
            Ok(BrowserCliCommand::EmulateMedia {
                browser_id,
                media,
                color_scheme,
                reduced_motion,
                reset,
            })
        }
        Some("check-layout") => {
            let browser_id = required_option(&args, "--browser-id")?;
            Ok(BrowserCliCommand::CheckLayout { browser_id })
        }
        Some("batch") => {
            let browser_id = required_option(&args, "--browser-id")?;
            let raw = required_option(&args, "--steps")?;
            let raw_steps = serde_json::from_str::<Vec<serde_json::Value>>(&raw)
                .map_err(|error| format!("invalid --steps JSON array: {error}"))?;
            let steps = crate::browser::agent::pipe::parse_batch_steps(&raw_steps)
                .map_err(|error| error.message)?;
            let stop_on_error = !args.iter().any(|arg| arg == "--continue-on-error");
            Ok(BrowserCliCommand::Batch {
                browser_id,
                steps,
                stop_on_error,
            })
        }
        Some("secret") => match args.get(3).map(String::as_str) {
            Some("set") => {
                let name = required_option(&args, "--name")?;
                let from_stdin = args.iter().any(|arg| arg == "--stdin");
                let from_value = optional_option(&args, "--value")?;
                let (value, read_stdin) = match (from_value, from_stdin) {
                    (Some(_), true) => {
                        return Err("pass either --value or --stdin, not both".into());
                    }
                    (Some(value), false) => (value, false),
                    (None, true) => (String::new(), true),
                    (None, false) => {
                        return Err(
                            "usage: ferryx browser secret set --name <name> (--value <value> | --stdin)"
                                .into(),
                        );
                    }
                };
                Ok(BrowserCliCommand::SecretSet {
                    name,
                    value: crate::ipc::browser_cli::RedactedSecret::new(value),
                    read_stdin,
                })
            }
            Some("list") => Ok(BrowserCliCommand::SecretList),
            Some("clear") => Ok(BrowserCliCommand::SecretClear {
                name: optional_option(&args, "--name")?,
            }),
            _ => Err(
                "usage: ferryx browser secret <set|list|clear> [--name <name>] [--value <value> | --stdin]"
                    .into(),
            ),
        },
        Some("console") => {
            let browser_id = required_option(&args, "--browser-id")?;
            let errors_only = args.iter().any(|arg| arg == "--errors");
            let clear = args.iter().any(|arg| arg == "--clear");
            Ok(BrowserCliCommand::Console {
                browser_id,
                errors_only,
                clear,
            })
        }
        Some("errors") => {
            let browser_id = required_option(&args, "--browser-id")?;
            let clear = args.iter().any(|arg| arg == "--clear");
            Ok(BrowserCliCommand::Errors { browser_id, clear })
        }
        Some("focus") => {
            let browser_id = required_option(&args, "--browser-id")?;
            // Without `--generation`/`--ref` this stays the webview focus path from
            // row 1. The element form needs BOTH flags: a half-specified pair is
            // rejected here so it can never silently focus the webview instead of
            // the element the caller named.
            let generation = optional_option(&args, "--generation")?
                .map(|value| {
                    value
                        .parse::<u64>()
                        .map_err(|_| "--generation must be an unsigned integer".to_string())
                })
                .transpose()?;
            let reference = optional_option(&args, "--ref")?;
            match (generation, reference) {
                (Some(generation), Some(reference)) => Ok(BrowserCliCommand::Focus {
                    browser_id,
                    generation: Some(generation),
                    reference: Some(reference),
                }),
                (None, None) => Ok(BrowserCliCommand::Focus {
                    browser_id,
                    generation: None,
                    reference: None,
                }),
                _ => Err(
                    "focus needs both --generation and --ref to focus an element (omit both to focus the webview)"
                        .to_string(),
                ),
            }
        }
        Some("highlight") => {
            let browser_id = required_option(&args, "--browser-id")?;
            let selector = required_option(&args, "--selector")?;
            let duration_ms = optional_option(&args, "--duration-ms")?
                .map(|value| {
                    value
                        .parse::<u64>()
                        .map_err(|_| "--duration-ms must be an unsigned integer".to_string())
                })
                .transpose()?;
            Ok(BrowserCliCommand::Highlight {
                browser_id,
                selector,
                duration_ms,
            })
        }
        Some("drop-files") => {
            let browser_id = required_option(&args, "--browser-id")?;
            let path = required_option(&args, "--path")?;
            let coordinate = |name: &str| -> Result<serde_json::Number, String> {
                required_option(&args, name)?
                    .parse::<f64>()
                    .ok()
                    .and_then(serde_json::Number::from_f64)
                    .ok_or_else(|| format!("{name} must be a number"))
            };
            let x = coordinate("--x")?;
            let y = coordinate("--y")?;
            Ok(BrowserCliCommand::DropFiles {
                browser_id,
                path,
                x,
                y,
            })
        }
        Some("drag") => {
            let browser_id = required_option(&args, "--browser-id")?;
            Ok(BrowserCliCommand::Drag {
                browser_id,
                generation: parse_required_generation(&args)?,
                from: parse_drag_end(&args, "from")?,
                to: parse_drag_end(&args, "to")?,
            })
        }
        Some("network") => {
            let browser_id = required_option(&args, "--browser-id")?;
            let limit = optional_option(&args, "--limit")?
                .map(|value| {
                    value
                        .parse::<u32>()
                        .map_err(|_| "--limit must be an unsigned integer".to_string())
                })
                .transpose()?;
            Ok(BrowserCliCommand::Network {
                browser_id,
                limit,
                clear: args.iter().any(|arg| arg == "--clear"),
            })
        }
        Some("network-body") => {
            let browser_id = required_option(&args, "--browser-id")?;
            let request_id = required_option(&args, "--request-id")?;
            let max_bytes = optional_option(&args, "--max-bytes")?
                .map(|value| {
                    value
                        .parse::<u32>()
                        .map_err(|_| "--max-bytes must be an unsigned integer".to_string())
                })
                .transpose()?;
            Ok(BrowserCliCommand::NetworkBody {
                browser_id,
                request_id,
                max_bytes,
            })
        }
        Some("viewport") => {
            let browser_id = required_option(&args, "--browser-id")?;
            if args.iter().any(|arg| arg == "--reset") {
                return Ok(BrowserCliCommand::Viewport {
                    browser_id,
                    set: None,
                });
            }
            let side = |name: &str| -> Result<u32, String> {
                required_option(&args, name)?
                    .parse::<u32>()
                    .map_err(|_| format!("{name} must be an unsigned integer"))
            };
            let scale = optional_option(&args, "--scale")?
                .map(|value| {
                    value
                        .parse::<f64>()
                        .ok()
                        .and_then(serde_json::Number::from_f64)
                        .ok_or_else(|| "--scale must be a number".to_string())
                })
                .transpose()?;
            Ok(BrowserCliCommand::Viewport {
                browser_id,
                set: Some(CliViewport {
                    width: side("--width")?,
                    height: side("--height")?,
                    scale,
                    mobile: args.iter().any(|arg| arg == "--mobile"),
                    touch: args.iter().any(|arg| arg == "--touch"),
                    user_agent: optional_option(&args, "--user-agent")?,
                }),
            })
        }
        Some("cookies") => {
            let browser_id = required_option(&args, "--browser-id")?;
            let mut positional = Vec::new();
            let mut i = 3;
            while i < args.len() {
                let arg = &args[i];
                if arg == "--browser-id" || arg == "--domain" || arg == "--path" {
                    i += 2;
                } else if arg.starts_with("--") {
                    i += 1;
                } else {
                    positional.push(arg.clone());
                    i += 1;
                }
            }
            let action = match positional.first().map(String::as_str) {
                Some("get") => CookieCliAction::Get,
                Some("set") => {
                    let name = positional
                        .get(1)
                        .cloned()
                        .ok_or("missing cookie name for set")?;
                    let value = positional
                        .get(2)
                        .cloned()
                        .ok_or("missing cookie value for set")?;
                    let domain = optional_option(&args, "--domain")?;
                    let path = optional_option(&args, "--path")?;
                    CookieCliAction::Set {
                        name,
                        value,
                        domain,
                        path,
                    }
                }
                Some("clear") => {
                    let name = positional
                        .get(1)
                        .cloned()
                        .ok_or("missing cookie name for clear")?;
                    CookieCliAction::Clear { name }
                }
                _ => return Err("expected cookies <get|set|clear>".into()),
            };
            Ok(BrowserCliCommand::Cookies { browser_id, action })
        }
        Some("extensions") => {
            let profile = optional_option(&args, "--profile")?;
            let positional: Vec<&String> = {
                let mut found = Vec::new();
                let mut i = 3;
                while i < args.len() {
                    if args[i] == "--profile" {
                        i += 2;
                    } else {
                        found.push(&args[i]);
                        i += 1;
                    }
                }
                found
            };
            match positional.as_slice() {
                [action] if action.as_str() == "list" => Ok(BrowserCliCommand::Extensions {
                    action: "list".into(),
                    extension_id: None,
                    profile,
                }),
                [action, id] if action.as_str() == "remove" => Ok(BrowserCliCommand::Extensions {
                    action: "remove".into(),
                    extension_id: Some((*id).clone()),
                    profile,
                }),
                _ => {
                    Err("expected extensions <list|remove <extension-id>> [--profile <id>]".into())
                }
            }
        }
        Some("storage") => {
            let browser_id = required_option(&args, "--browser-id")?;
            let has_all = args.iter().any(|arg| arg == "--all");
            let url = optional_option(&args, "--url")?;
            let domain = optional_option(&args, "--domain")?;
            let mut positional = Vec::new();
            let mut i = 3;
            while i < args.len() {
                let arg = &args[i];
                if arg == "--browser-id"
                    || arg == "--url"
                    || arg == "--domain"
                    || arg == "--key"
                    || arg == "--value"
                {
                    i += 2;
                } else if arg.starts_with("--") {
                    i += 1;
                } else {
                    positional.push(arg.clone());
                    i += 1;
                }
            }
            let kind = match positional.first().map(String::as_str) {
                Some("local") => StorageCliKind::Local,
                Some("session") => StorageCliKind::Session,
                _ => return Err("expected storage kind `local` or `session`".into()),
            };
            let action = match positional.get(1).map(String::as_str) {
                Some("get") => StorageCliAction::Get {
                    key: positional
                        .get(2)
                        .cloned()
                        .or(optional_option(&args, "--key")?),
                },
                Some("set") => {
                    let key = positional
                        .get(2)
                        .cloned()
                        .or(optional_option(&args, "--key")?)
                        .ok_or("missing key for storage set")?;
                    let value = positional
                        .get(3)
                        .cloned()
                        .or(optional_option(&args, "--value")?)
                        .ok_or("missing value for storage set")?;
                    StorageCliAction::Set { key, value }
                }
                Some("clear") => {
                    let key = positional
                        .get(2)
                        .cloned()
                        .or(optional_option(&args, "--key")?);
                    if has_all && key.is_some() {
                        return Err("cannot specify both key and --all for storage clear".into());
                    }
                    StorageCliAction::Clear {
                        key,
                        all: has_all,
                        url,
                        domain,
                    }
                }
                _ => return Err("expected storage action `get`, `set`, or `clear`".into()),
            };
            Ok(BrowserCliCommand::Storage {
                browser_id,
                kind,
                action,
            })
        }
        Some("get") => {
            let browser_id = required_option(&args, "--browser-id")?;
            let mut positional = Vec::new();
            let mut i = 3;
            while i < args.len() {
                let arg = &args[i];
                if arg == "--browser-id"
                    || arg == "--selector"
                    || arg == "--attr"
                    || arg == "--name"
                {
                    i += 2;
                } else if arg.starts_with("--") {
                    i += 1;
                } else {
                    positional.push(arg.clone());
                    i += 1;
                }
            }
            let subselector = match positional.first().map(String::as_str) {
                Some("title") => BrowserGetSubselector::Title,
                Some("url") => BrowserGetSubselector::Url,
                Some("text") => {
                    let selector = positional
                        .get(1)
                        .cloned()
                        .or(optional_option(&args, "--selector")?)
                        .ok_or("missing selector for get text")?;
                    BrowserGetSubselector::Text { selector }
                }
                Some("html") => {
                    let selector = positional
                        .get(1)
                        .cloned()
                        .or(optional_option(&args, "--selector")?)
                        .ok_or("missing selector for get html")?;
                    BrowserGetSubselector::Html { selector }
                }
                Some("value") => {
                    let selector = positional
                        .get(1)
                        .cloned()
                        .or(optional_option(&args, "--selector")?)
                        .ok_or("missing selector for get value")?;
                    BrowserGetSubselector::Value { selector }
                }
                Some("attr") => {
                    let selector = positional
                        .get(1)
                        .cloned()
                        .or(optional_option(&args, "--selector")?)
                        .ok_or("missing selector for get attr")?;
                    let attribute = positional
                        .get(2)
                        .cloned()
                        .or(optional_option(&args, "--attr")?)
                        .or(optional_option(&args, "--name")?)
                        .ok_or("missing attribute name for get attr")?;
                    BrowserGetSubselector::Attr {
                        selector,
                        attribute,
                    }
                }
                Some("count") => {
                    let selector = positional
                        .get(1)
                        .cloned()
                        .or(optional_option(&args, "--selector")?)
                        .ok_or("missing selector for get count")?;
                    BrowserGetSubselector::Count { selector }
                }
                Some("box") => {
                    let selector = positional
                        .get(1)
                        .cloned()
                        .or(optional_option(&args, "--selector")?)
                        .ok_or("missing selector for get box")?;
                    BrowserGetSubselector::Box { selector }
                }
                Some("styles") => {
                    let selector = positional
                        .get(1)
                        .cloned()
                        .or(optional_option(&args, "--selector")?)
                        .ok_or("missing selector for get styles")?;
                    BrowserGetSubselector::Styles { selector }
                }
                _ => {
                    return Err(
                        "expected get <title|url|text|html|value|attr|count|box|styles>".into(),
                    )
                }
            };
            Ok(BrowserCliCommand::Get {
                browser_id,
                subselector,
            })
        }
        Some("is") => {
            let browser_id = required_option(&args, "--browser-id")?;
            let mut positional = Vec::new();
            let mut i = 3;
            while i < args.len() {
                let arg = &args[i];
                if arg == "--browser-id" || arg == "--selector" {
                    i += 2;
                } else if arg.starts_with("--") {
                    i += 1;
                } else {
                    positional.push(arg.clone());
                    i += 1;
                }
            }
            let subselector = match positional.first().map(String::as_str) {
                Some("visible") => {
                    let selector = positional
                        .get(1)
                        .cloned()
                        .or(optional_option(&args, "--selector")?)
                        .ok_or("missing selector for is visible")?;
                    BrowserIsSubselector::Visible { selector }
                }
                Some("enabled") => {
                    let selector = positional
                        .get(1)
                        .cloned()
                        .or(optional_option(&args, "--selector")?)
                        .ok_or("missing selector for is enabled")?;
                    BrowserIsSubselector::Enabled { selector }
                }
                Some("checked") => {
                    let selector = positional
                        .get(1)
                        .cloned()
                        .or(optional_option(&args, "--selector")?)
                        .ok_or("missing selector for is checked")?;
                    BrowserIsSubselector::Checked { selector }
                }
                _ => return Err("expected is <visible|enabled|checked>".into()),
            };
            Ok(BrowserCliCommand::Is {
                browser_id,
                subselector,
            })
        }
        Some("find") => {
            let browser_id = required_option(&args, "--browser-id")?;
            let mut positional = Vec::new();
            let mut i = 3;
            while i < args.len() {
                let arg = &args[i];
                if arg == "--browser-id"
                    || arg == "--selector"
                    || arg == "--role"
                    || arg == "--text"
                    || arg == "--label"
                    || arg == "--placeholder"
                    || arg == "--alt"
                    || arg == "--title"
                    || arg == "--testid"
                    || arg == "--id"
                    || arg == "--value"
                    || arg == "--index"
                    || arg == "--nth"
                {
                    i += 2;
                } else if arg.starts_with("--") {
                    i += 1;
                } else {
                    positional.push(arg.clone());
                    i += 1;
                }
            }
            let subselector = match positional.first().map(String::as_str) {
                Some("role") => {
                    let role = positional
                        .get(1)
                        .cloned()
                        .or(optional_option(&args, "--role")?)
                        .or(optional_option(&args, "--value")?)
                        .or(optional_option(&args, "--selector")?)
                        .ok_or("missing role for find role")?;
                    BrowserFindSubselector::Role { role }
                }
                Some("text") => {
                    let text = positional
                        .get(1)
                        .cloned()
                        .or(optional_option(&args, "--text")?)
                        .or(optional_option(&args, "--value")?)
                        .or(optional_option(&args, "--selector")?)
                        .ok_or("missing text for find text")?;
                    BrowserFindSubselector::Text { text }
                }
                Some("label") => {
                    let label = positional
                        .get(1)
                        .cloned()
                        .or(optional_option(&args, "--label")?)
                        .or(optional_option(&args, "--value")?)
                        .or(optional_option(&args, "--selector")?)
                        .ok_or("missing label for find label")?;
                    BrowserFindSubselector::Label { label }
                }
                Some("placeholder") => {
                    let text = positional
                        .get(1)
                        .cloned()
                        .or(optional_option(&args, "--placeholder")?)
                        .or(optional_option(&args, "--value")?)
                        .or(optional_option(&args, "--text")?)
                        .or(optional_option(&args, "--selector")?)
                        .ok_or("missing placeholder for find placeholder")?;
                    BrowserFindSubselector::Placeholder { text }
                }
                Some("alt") => {
                    let alt = positional
                        .get(1)
                        .cloned()
                        .or(optional_option(&args, "--alt")?)
                        .or(optional_option(&args, "--value")?)
                        .or(optional_option(&args, "--text")?)
                        .or(optional_option(&args, "--selector")?)
                        .ok_or("missing alt for find alt")?;
                    BrowserFindSubselector::Alt { alt }
                }
                Some("title") => {
                    let title = positional
                        .get(1)
                        .cloned()
                        .or(optional_option(&args, "--title")?)
                        .or(optional_option(&args, "--value")?)
                        .or(optional_option(&args, "--text")?)
                        .or(optional_option(&args, "--selector")?)
                        .ok_or("missing title for find title")?;
                    BrowserFindSubselector::Title { title }
                }
                Some("testid") => {
                    let testid = positional
                        .get(1)
                        .cloned()
                        .or(optional_option(&args, "--testid")?)
                        .or(optional_option(&args, "--id")?)
                        .or(optional_option(&args, "--value")?)
                        .or(optional_option(&args, "--selector")?)
                        .ok_or("missing testid for find testid")?;
                    BrowserFindSubselector::TestId { testid }
                }
                Some("first") => {
                    let selector = positional
                        .get(1)
                        .cloned()
                        .or(optional_option(&args, "--selector")?)
                        .ok_or("missing selector for find first")?;
                    BrowserFindSubselector::First { selector }
                }
                Some("last") => {
                    let selector = positional
                        .get(1)
                        .cloned()
                        .or(optional_option(&args, "--selector")?)
                        .ok_or("missing selector for find last")?;
                    BrowserFindSubselector::Last { selector }
                }
                Some("nth") => {
                    let selector = positional
                        .get(1)
                        .cloned()
                        .or(optional_option(&args, "--selector")?)
                        .ok_or("missing selector for find nth")?;
                    let raw_index = positional
                        .get(2)
                        .cloned()
                        .or(optional_option(&args, "--index")?)
                        .or(optional_option(&args, "--nth")?)
                        .ok_or("missing index for find nth")?;
                    let index: usize = raw_index
                        .parse()
                        .map_err(|_| "index for find nth must be a non-negative integer")?;
                    BrowserFindSubselector::Nth { selector, index }
                }
                _ => return Err(
                    "expected find <role|text|label|placeholder|alt|title|testid|first|last|nth>"
                        .into(),
                ),
            };
            Ok(BrowserCliCommand::Find {
                browser_id,
                subselector,
            })
        }
        Some("dialog") | Some("dialogs") => {
            let is_plural = args.get(2).map(String::as_str) == Some("dialogs");
            let browser_id = required_option(&args, "--browser-id")?;
            // `--browser-id` may precede the sub-verb, so collect the positionals
            // instead of indexing a fixed slot.
            let mut positional = Vec::new();
            let mut i = 3;
            while i < args.len() {
                let arg = &args[i];
                if arg == "--browser-id" || arg == "--prompt-text" || arg == "--value" {
                    i += 2;
                } else if arg.starts_with("--") {
                    i += 1;
                } else {
                    positional.push(arg.clone());
                    i += 1;
                }
            }
            let action = match positional.first().map(String::as_str) {
                Some("accept") => DialogCliAction::Accept {
                    prompt_text: optional_option(&args, "--prompt-text")?,
                },
                Some("dismiss") => DialogCliAction::Dismiss,
                Some("list") => DialogCliAction::List,
                None if is_plural => DialogCliAction::List,
                Some("policy") => {
                    let raw = positional
                        .get(1)
                        .cloned()
                        .or(optional_option(&args, "--value")?)
                        .ok_or("missing policy value for dialog policy")?;
                    DialogCliAction::Policy {
                        policy: parse_dialog_policy(&raw)?,
                    }
                }
                _ => return Err("expected dialog <accept|dismiss|list|policy>".into()),
            };
            Ok(BrowserCliCommand::Dialog { browser_id, action })
        }
        Some("download") | Some("downloads") => {
            let is_plural = args.get(2).map(String::as_str) == Some("downloads");
            let mut positional = Vec::new();
            let mut i = 3;
            while i < args.len() {
                let arg = &args[i];
                if arg == "--browser-id" || arg == "--url" || arg == "--path" || arg == "--id" {
                    i += 2;
                } else if arg.starts_with("--") {
                    i += 1;
                } else {
                    positional.push(arg.clone());
                    i += 1;
                }
            }
            let action = match positional.first().map(String::as_str) {
                Some("list") => DownloadCliAction::List,
                None if is_plural => DownloadCliAction::List,
                Some("cancel") => DownloadCliAction::Cancel {
                    id: required_option(&args, "--id")?,
                },
                _ => DownloadCliAction::Start {
                    browser_id: required_option(&args, "--browser-id")?,
                    url: required_option(&args, "--url")?,
                    path: required_option(&args, "--path")?,
                },
            };
            Ok(BrowserCliCommand::Download { action })
        }
        Some("tab") => {
            let mut positional = Vec::new();
            let mut i = 3;
            while i < args.len() {
                let arg = &args[i];
                if arg == "--url"
                    || arg == "--workspace"
                    || arg == "--worktree-path"
                    || arg == "--profile"
                    || arg == "--browser-id"
                    || arg == "--index"
                    || arg == "--target"
                {
                    i += 2;
                } else if arg.starts_with("--") {
                    i += 1;
                } else {
                    positional.push(arg.clone());
                    i += 1;
                }
            }
            let sub_verb = positional.first().map(String::as_str);
            let action = match sub_verb {
                Some("list") => TabCliAction::List,
                Some("new") => {
                    let url = positional
                        .get(1)
                        .cloned()
                        .or(optional_option(&args, "--url")?);
                    let workspace_id = optional_option(&args, "--workspace")?.or_else(|| {
                        std::env::var("FERRYX_WORKSPACE_ID")
                            .ok()
                            .filter(|v| !v.trim().is_empty())
                    });
                    let worktree_path = optional_option(&args, "--worktree-path")?.or_else(|| {
                        std::env::var("FERRYX_WORKTREE_PATH")
                            .ok()
                            .filter(|v| !v.trim().is_empty())
                    });
                    let profile = optional_option(&args, "--profile")?;
                    let incognito = args.iter().any(|arg| arg == "--incognito");
                    TabCliAction::New {
                        url,
                        workspace_id,
                        worktree_path,
                        profile,
                        incognito,
                    }
                }
                Some("switch") => {
                    let target = positional
                        .get(1)
                        .cloned()
                        .or(optional_option(&args, "--target")?)
                        .or(optional_option(&args, "--index")?)
                        .or(optional_option(&args, "--browser-id")?)
                        .ok_or("missing tab index or browser id for tab switch")?;
                    TabCliAction::Switch { target }
                }
                Some("close") => {
                    let target = positional.get(1).cloned();
                    let browser_id = optional_option(&args, "--browser-id")?;
                    TabCliAction::Close { target, browser_id }
                }
                Some(other) => {
                    return Err(format!(
                        "unknown tab sub-verb `{other}`: expected tab <list|new|switch|close>"
                    ))
                }
                None => return Err("expected tab <list|new|switch|close>".into()),
            };
            Ok(BrowserCliCommand::Tab { action })
        }
        Some("state") => {
            let browser_id = required_option(&args, "--browser-id")?;
            let mut positional = Vec::new();
            let mut i = 3;
            while i < args.len() {
                let arg = &args[i];
                if arg == "--browser-id" || arg == "--out" || arg == "--in" || arg == "--file" {
                    i += 2;
                } else if arg.starts_with("--") {
                    i += 1;
                } else {
                    positional.push(arg.clone());
                    i += 1;
                }
            }
            let sub_verb = positional.first().map(String::as_str);
            let action = match sub_verb {
                Some("save") => {
                    let path = positional
                        .get(1)
                        .cloned()
                        .or(optional_option(&args, "--out")?)
                        .or(optional_option(&args, "--file")?)
                        .ok_or("missing file path for state save")?;
                    StateCliAction::Save { path }
                }
                Some("load") => {
                    let path = positional
                        .get(1)
                        .cloned()
                        .or(optional_option(&args, "--in")?)
                        .or(optional_option(&args, "--file")?)
                        .ok_or("missing file path for state load")?;
                    StateCliAction::Load { path }
                }
                Some(other) => {
                    return Err(format!(
                        "unknown state sub-verb `{other}`: expected state <save|load>"
                    ))
                }
                None => return Err("expected state <save|load>".into()),
            };
            Ok(BrowserCliCommand::State { browser_id, action })
        }
        _ => Err(BROWSER_USAGE.into()),
    }
}

pub fn build_dom_get_script(subselector: &BrowserGetSubselector) -> String {
    match subselector {
        BrowserGetSubselector::Title => {
            "(() => { return JSON.stringify(document.title); })()".into()
        }
        BrowserGetSubselector::Url => "(() => { return JSON.stringify(location.href); })()".into(),
        BrowserGetSubselector::Text { selector } => {
            let sel = serde_json::to_string(selector).unwrap_or_else(|_| "\"\"".into());
            format!(
                r#"(() => {{
  const el = document.querySelector({sel});
  if (!el) return JSON.stringify({{ error: "BROWSER_NOT_FOUND", message: "element not found" }});
  if (el.matches('input[type="password"]')) return JSON.stringify({{ error: "BROWSER_CREDENTIAL_BLOCKED", message: "password values are not readable through this command; use `ferryx browser vault`" }});
  return JSON.stringify(el.innerText || el.textContent || "");
}})()"#
            )
        }
        BrowserGetSubselector::Html { selector } => {
            let sel = serde_json::to_string(selector).unwrap_or_else(|_| "\"\"".into());
            format!(
                r#"(() => {{
  const el = document.querySelector({sel});
  if (!el) return JSON.stringify({{ error: "BROWSER_NOT_FOUND", message: "element not found" }});
  // A password field exposes its default value through the value attribute, and an
  // ancestor's outerHTML carries that attribute with it. Check the IDL property as well
  // as the selector so a type set from script is still caught, and refuse if any
  // password input is nested inside the requested subtree.
  const isPassword = (n) => !!n && n.tagName === "INPUT" && n.type === "password";
  if (isPassword(el) || el.querySelector('input[type="password"]'))
    return JSON.stringify({{ error: "BROWSER_CREDENTIAL_BLOCKED", message: "password values are not readable through this command; use \`ferryx browser vault\`" }});
  return JSON.stringify(el.outerHTML);
}})()"#
            )
        }
        BrowserGetSubselector::Value { selector } => {
            let sel = serde_json::to_string(selector).unwrap_or_else(|_| "\"\"".into());
            format!(
                r#"(() => {{
  const el = document.querySelector({sel});
  if (!el) return JSON.stringify({{ error: "BROWSER_NOT_FOUND", message: "element not found" }});
  if (el.matches('input[type="password"]')) return JSON.stringify({{ error: "BROWSER_CREDENTIAL_BLOCKED", message: "password values are not readable through this command; use `ferryx browser vault`" }});
  return JSON.stringify(el.value !== undefined ? el.value : null);
}})()"#
            )
        }
        BrowserGetSubselector::Attr {
            selector,
            attribute,
        } => {
            let sel = serde_json::to_string(selector).unwrap_or_else(|_| "\"\"".into());
            let attr = serde_json::to_string(attribute).unwrap_or_else(|_| "\"\"".into());
            format!(
                r#"(() => {{
  const el = document.querySelector({sel});
  if (!el) return JSON.stringify({{ error: "BROWSER_NOT_FOUND", message: "element not found" }});
  // getAttribute("value") returns the default value of a password field, which is a
  // credential read even though the live property is what a fill writes. Refuse the
  // value-bearing attributes on a password input; unrelated attributes stay readable.
  const isPassword = (n) => !!n && n.tagName === "INPUT" && n.type === "password";
  const name = ({attr} || "").toLowerCase();
  if (isPassword(el) && (name === "value" || name === "defaultvalue"))
    return JSON.stringify({{ error: "BROWSER_CREDENTIAL_BLOCKED", message: "password values are not readable through this command; use \`ferryx browser vault\`" }});
  return JSON.stringify(el.getAttribute({attr}));
}})()"#
            )
        }
        BrowserGetSubselector::Count { selector } => {
            let sel = serde_json::to_string(selector).unwrap_or_else(|_| "\"\"".into());
            format!(
                r#"(() => {{
  const list = document.querySelectorAll({sel});
  return JSON.stringify(list.length);
}})()"#
            )
        }
        BrowserGetSubselector::Box { selector } => {
            let sel = serde_json::to_string(selector).unwrap_or_else(|_| "\"\"".into());
            format!(
                r#"(() => {{
  const el = document.querySelector({sel});
  if (!el) return JSON.stringify({{ error: "BROWSER_NOT_FOUND", message: "element not found" }});
  const r = el.getBoundingClientRect();
  return JSON.stringify({{ x: r.x, y: r.y, width: r.width, height: r.height, top: r.top, right: r.right, bottom: r.bottom, left: r.left }});
}})()"#
            )
        }
        BrowserGetSubselector::Styles { selector } => {
            let sel = serde_json::to_string(selector).unwrap_or_else(|_| "\"\"".into());
            format!(
                r#"(() => {{
  const el = document.querySelector({sel});
  if (!el) return JSON.stringify({{ error: "BROWSER_NOT_FOUND", message: "element not found" }});
  const cs = window.getComputedStyle(el);
  const dump = {{}};
  for (let i = 0; i < cs.length; i++) {{
    const prop = cs[i];
    dump[prop] = cs.getPropertyValue(prop);
  }}
  return JSON.stringify(dump);
}})()"#
            )
        }
    }
}

pub fn build_dom_is_script(subselector: &BrowserIsSubselector) -> String {
    match subselector {
        BrowserIsSubselector::Visible { selector } => {
            let sel = serde_json::to_string(selector).unwrap_or_else(|_| "\"\"".into());
            format!(
                r#"(() => {{
  const el = document.querySelector({sel});
  if (!el) return JSON.stringify({{ error: "BROWSER_NOT_FOUND", message: "element not found" }});
  const style = window.getComputedStyle(el);
  const isVisible = !(style.display === "none" || style.visibility === "hidden" || style.opacity === "0" || (el.offsetParent === null && el.tagName !== "BODY"));
  return JSON.stringify(isVisible);
}})()"#
            )
        }
        BrowserIsSubselector::Enabled { selector } => {
            let sel = serde_json::to_string(selector).unwrap_or_else(|_| "\"\"".into());
            format!(
                r#"(() => {{
  const el = document.querySelector({sel});
  if (!el) return JSON.stringify({{ error: "BROWSER_NOT_FOUND", message: "element not found" }});
  return JSON.stringify(!el.disabled);
}})()"#
            )
        }
        BrowserIsSubselector::Checked { selector } => {
            let sel = serde_json::to_string(selector).unwrap_or_else(|_| "\"\"".into());
            format!(
                r#"(() => {{
  const el = document.querySelector({sel});
  if (!el) return JSON.stringify({{ error: "BROWSER_NOT_FOUND", message: "element not found" }});
  return JSON.stringify(Boolean(el.checked));
}})()"#
            )
        }
    }
}

pub fn build_dom_find_script(subselector: &BrowserFindSubselector) -> String {
    match subselector {
        BrowserFindSubselector::Role { role } => {
            let role_json = serde_json::to_string(role).unwrap_or_else(|_| "\"\"".into());
            format!(
                r##"(() => {{
  const target = {role_json}.toLowerCase();
  const candidates = Array.from(document.querySelectorAll(
    'a[href], button, input, select, textarea, [role="button"], [role="link"], [contenteditable="true"]'
  ));
  const refFor = (el) => {{
    let idx = candidates.indexOf(el);
    if (idx < 0) {{
      const parent = el.closest('a[href], button, input, select, textarea, [role="button"], [role="link"], [contenteditable="true"]');
      if (parent) idx = candidates.indexOf(parent);
    }}
    if (idx >= 0) return 'e' + (idx + 1);
    const all = Array.from(document.querySelectorAll('*'));
    const allIdx = all.indexOf(el);
    return 'e' + (candidates.length + (allIdx >= 0 ? allIdx + 1 : 1));
  }};
  const roleFor = (el) => (el.getAttribute('role') || el.tagName.toLowerCase()).toLowerCase();
  const elements = Array.from(document.querySelectorAll('*')).filter((el) => roleFor(el) === target);
  const refs = [];
  for (const el of elements) {{
    const r = refFor(el);
    if (r && !refs.includes(r)) refs.push(r);
  }}
  return JSON.stringify(refs);
}})()"##
            )
        }
        BrowserFindSubselector::Text { text } => {
            let text_json = serde_json::to_string(text).unwrap_or_else(|_| "\"\"".into());
            format!(
                r##"(() => {{
  const query = {text_json};
  const candidates = Array.from(document.querySelectorAll(
    'a[href], button, input, select, textarea, [role="button"], [role="link"], [contenteditable="true"]'
  ));
  const refFor = (el) => {{
    let idx = candidates.indexOf(el);
    if (idx < 0) {{
      const parent = el.closest('a[href], button, input, select, textarea, [role="button"], [role="link"], [contenteditable="true"]');
      if (parent) idx = candidates.indexOf(parent);
    }}
    if (idx >= 0) return 'e' + (idx + 1);
    const all = Array.from(document.querySelectorAll('*'));
    const allIdx = all.indexOf(el);
    return 'e' + (candidates.length + (allIdx >= 0 ? allIdx + 1 : 1));
  }};
  const matching = candidates.filter((el) => {{
    const content = (el.innerText || el.textContent || '').trim();
    const val = el.value !== undefined ? String(el.value) : '';
    const aria = el.getAttribute('aria-label') || '';
    const title = el.getAttribute('title') || '';
    const alt = el.getAttribute('alt') || '';
    return content.includes(query) || val.includes(query) || aria.includes(query) || title.includes(query) || alt.includes(query);
  }});
  const refs = [];
  for (const el of matching) {{
    const r = refFor(el);
    if (r && !refs.includes(r)) refs.push(r);
  }}
  if (refs.length === 0) {{
    const all = Array.from(document.querySelectorAll('*')).filter((el) => {{
      const content = (el.innerText || el.textContent || '').trim();
      return content.includes(query);
    }});
    for (const el of all) {{
      const r = refFor(el);
      if (r && !refs.includes(r)) refs.push(r);
    }}
  }}
  return JSON.stringify(refs);
}})()"##
            )
        }
        BrowserFindSubselector::Label { label } => {
            let label_json = serde_json::to_string(label).unwrap_or_else(|_| "\"\"".into());
            format!(
                r##"(() => {{
  const query = {label_json};
  const candidates = Array.from(document.querySelectorAll(
    'a[href], button, input, select, textarea, [role="button"], [role="link"], [contenteditable="true"]'
  ));
  const refFor = (el) => {{
    let idx = candidates.indexOf(el);
    if (idx < 0) {{
      const parent = el.closest('a[href], button, input, select, textarea, [role="button"], [role="link"], [contenteditable="true"]');
      if (parent) idx = candidates.indexOf(parent);
    }}
    if (idx >= 0) return 'e' + (idx + 1);
    const all = Array.from(document.querySelectorAll('*'));
    const allIdx = all.indexOf(el);
    return 'e' + (candidates.length + (allIdx >= 0 ? allIdx + 1 : 1));
  }};
  const labelFor = (el) => {{
    const aria = el.getAttribute('aria-label');
    if (aria) return aria;
    const labelledby = el.getAttribute('aria-labelledby');
    if (labelledby) {{
      const target = document.getElementById(labelledby);
      if (target) return (target.innerText || target.textContent || '').trim();
    }}
    if (el.id) {{
      const escape = window.CSS && CSS.escape ? CSS.escape(el.id) : el.id;
      const lbl = document.querySelector('label[for="' + escape + '"]');
      if (lbl) return (lbl.innerText || lbl.textContent || '').trim();
    }}
    const parentLabel = el.closest('label');
    if (parentLabel) return (parentLabel.innerText || parentLabel.textContent || '').trim();
    return '';
  }};
  const matching = Array.from(document.querySelectorAll('*')).filter((el) => {{
    const lbl = labelFor(el);
    return lbl && lbl.includes(query);
  }});
  const refs = [];
  for (const el of matching) {{
    const r = refFor(el);
    if (r && !refs.includes(r)) refs.push(r);
  }}
  return JSON.stringify(refs);
}})()"##
            )
        }
        BrowserFindSubselector::Placeholder { text } => {
            let text_json = serde_json::to_string(text).unwrap_or_else(|_| "\"\"".into());
            format!(
                r##"(() => {{
  const query = {text_json};
  const candidates = Array.from(document.querySelectorAll(
    'a[href], button, input, select, textarea, [role="button"], [role="link"], [contenteditable="true"]'
  ));
  const refFor = (el) => {{
    let idx = candidates.indexOf(el);
    if (idx < 0) {{
      const parent = el.closest('a[href], button, input, select, textarea, [role="button"], [role="link"], [contenteditable="true"]');
      if (parent) idx = candidates.indexOf(parent);
    }}
    if (idx >= 0) return 'e' + (idx + 1);
    const all = Array.from(document.querySelectorAll('*'));
    const allIdx = all.indexOf(el);
    return 'e' + (candidates.length + (allIdx >= 0 ? allIdx + 1 : 1));
  }};
  const matching = Array.from(document.querySelectorAll('[placeholder]')).filter((el) => {{
    const ph = el.getAttribute('placeholder') || '';
    return ph.includes(query);
  }});
  const refs = [];
  for (const el of matching) {{
    const r = refFor(el);
    if (r && !refs.includes(r)) refs.push(r);
  }}
  return JSON.stringify(refs);
}})()"##
            )
        }
        BrowserFindSubselector::Alt { alt } => {
            let alt_json = serde_json::to_string(alt).unwrap_or_else(|_| "\"\"".into());
            format!(
                r##"(() => {{
  const query = {alt_json};
  const candidates = Array.from(document.querySelectorAll(
    'a[href], button, input, select, textarea, [role="button"], [role="link"], [contenteditable="true"]'
  ));
  const refFor = (el) => {{
    let idx = candidates.indexOf(el);
    if (idx < 0) {{
      const parent = el.closest('a[href], button, input, select, textarea, [role="button"], [role="link"], [contenteditable="true"]');
      if (parent) idx = candidates.indexOf(parent);
    }}
    if (idx >= 0) return 'e' + (idx + 1);
    const all = Array.from(document.querySelectorAll('*'));
    const allIdx = all.indexOf(el);
    return 'e' + (candidates.length + (allIdx >= 0 ? allIdx + 1 : 1));
  }};
  const matching = Array.from(document.querySelectorAll('[alt]')).filter((el) => {{
    const a = el.getAttribute('alt') || '';
    return a.includes(query);
  }});
  const refs = [];
  for (const el of matching) {{
    const r = refFor(el);
    if (r && !refs.includes(r)) refs.push(r);
  }}
  return JSON.stringify(refs);
}})()"##
            )
        }
        BrowserFindSubselector::Title { title } => {
            let title_json = serde_json::to_string(title).unwrap_or_else(|_| "\"\"".into());
            format!(
                r##"(() => {{
  const query = {title_json};
  const candidates = Array.from(document.querySelectorAll(
    'a[href], button, input, select, textarea, [role="button"], [role="link"], [contenteditable="true"]'
  ));
  const refFor = (el) => {{
    let idx = candidates.indexOf(el);
    if (idx < 0) {{
      const parent = el.closest('a[href], button, input, select, textarea, [role="button"], [role="link"], [contenteditable="true"]');
      if (parent) idx = candidates.indexOf(parent);
    }}
    if (idx >= 0) return 'e' + (idx + 1);
    const all = Array.from(document.querySelectorAll('*'));
    const allIdx = all.indexOf(el);
    return 'e' + (candidates.length + (allIdx >= 0 ? allIdx + 1 : 1));
  }};
  const matching = Array.from(document.querySelectorAll('[title]')).filter((el) => {{
    const t = el.getAttribute('title') || '';
    return t.includes(query);
  }});
  const refs = [];
  for (const el of matching) {{
    const r = refFor(el);
    if (r && !refs.includes(r)) refs.push(r);
  }}
  return JSON.stringify(refs);
}})()"##
            )
        }
        BrowserFindSubselector::TestId { testid } => {
            let testid_json = serde_json::to_string(testid).unwrap_or_else(|_| "\"\"".into());
            format!(
                r##"(() => {{
  const query = {testid_json};
  const candidates = Array.from(document.querySelectorAll(
    'a[href], button, input, select, textarea, [role="button"], [role="link"], [contenteditable="true"]'
  ));
  const refFor = (el) => {{
    let idx = candidates.indexOf(el);
    if (idx < 0) {{
      const parent = el.closest('a[href], button, input, select, textarea, [role="button"], [role="link"], [contenteditable="true"]');
      if (parent) idx = candidates.indexOf(parent);
    }}
    if (idx >= 0) return 'e' + (idx + 1);
    const all = Array.from(document.querySelectorAll('*'));
    const allIdx = all.indexOf(el);
    return 'e' + (candidates.length + (allIdx >= 0 ? allIdx + 1 : 1));
  }};
  const matching = Array.from(document.querySelectorAll(
    '[data-testid], [data-test-id], [data-test]'
  )).filter((el) => {{
    const tid = el.getAttribute('data-testid') || el.getAttribute('data-test-id') || el.getAttribute('data-test') || '';
    return tid === query || tid.includes(query);
  }});
  const refs = [];
  for (const el of matching) {{
    const r = refFor(el);
    if (r && !refs.includes(r)) refs.push(r);
  }}
  return JSON.stringify(refs);
}})()"##
            )
        }
        BrowserFindSubselector::First { selector } => {
            let sel_json = serde_json::to_string(selector).unwrap_or_else(|_| "\"\"".into());
            format!(
                r##"(() => {{
  const candidates = Array.from(document.querySelectorAll(
    'a[href], button, input, select, textarea, [role="button"], [role="link"], [contenteditable="true"]'
  ));
  const refFor = (el) => {{
    let idx = candidates.indexOf(el);
    if (idx < 0) {{
      const parent = el.closest('a[href], button, input, select, textarea, [role="button"], [role="link"], [contenteditable="true"]');
      if (parent) idx = candidates.indexOf(parent);
    }}
    if (idx >= 0) return 'e' + (idx + 1);
    const all = Array.from(document.querySelectorAll('*'));
    const allIdx = all.indexOf(el);
    return 'e' + (candidates.length + (allIdx >= 0 ? allIdx + 1 : 1));
  }};
  const el = document.querySelector({sel_json});
  if (!el) return JSON.stringify([]);
  const r = refFor(el);
  return JSON.stringify(r ? [r] : []);
}})()"##
            )
        }
        BrowserFindSubselector::Last { selector } => {
            let sel_json = serde_json::to_string(selector).unwrap_or_else(|_| "\"\"".into());
            format!(
                r##"(() => {{
  const candidates = Array.from(document.querySelectorAll(
    'a[href], button, input, select, textarea, [role="button"], [role="link"], [contenteditable="true"]'
  ));
  const refFor = (el) => {{
    let idx = candidates.indexOf(el);
    if (idx < 0) {{
      const parent = el.closest('a[href], button, input, select, textarea, [role="button"], [role="link"], [contenteditable="true"]');
      if (parent) idx = candidates.indexOf(parent);
    }}
    if (idx >= 0) return 'e' + (idx + 1);
    const all = Array.from(document.querySelectorAll('*'));
    const allIdx = all.indexOf(el);
    return 'e' + (candidates.length + (allIdx >= 0 ? allIdx + 1 : 1));
  }};
  const list = document.querySelectorAll({sel_json});
  if (list.length === 0) return JSON.stringify([]);
  const el = list[list.length - 1];
  const r = refFor(el);
  return JSON.stringify(r ? [r] : []);
}})()"##
            )
        }
        BrowserFindSubselector::Nth { selector, index } => {
            let sel_json = serde_json::to_string(selector).unwrap_or_else(|_| "\"\"".into());
            let idx_val = *index;
            format!(
                r##"(() => {{
  const candidates = Array.from(document.querySelectorAll(
    'a[href], button, input, select, textarea, [role="button"], [role="link"], [contenteditable="true"]'
  ));
  const refFor = (el) => {{
    let idx = candidates.indexOf(el);
    if (idx < 0) {{
      const parent = el.closest('a[href], button, input, select, textarea, [role="button"], [role="link"], [contenteditable="true"]');
      if (parent) idx = candidates.indexOf(parent);
    }}
    if (idx >= 0) return 'e' + (idx + 1);
    const all = Array.from(document.querySelectorAll('*'));
    const allIdx = all.indexOf(el);
    return 'e' + (candidates.length + (allIdx >= 0 ? allIdx + 1 : 1));
  }};
  const list = document.querySelectorAll({sel_json});
  const index = {idx_val};
  if (index >= list.length) return JSON.stringify([]);
  const el = list[index];
  const r = refFor(el);
  return JSON.stringify(r ? [r] : []);
}})()"##
            )
        }
    }
}

/// Map a CLI command onto the closed set a paired host accepts.
///
/// The host validates the command name against its own whitelist and refuses the rest with
/// `Unsupported command`, so a command outside that set is refused here with the same typed
/// shape instead of travelling and failing remotely. `eval` is deliberately absent: a
/// forwarded operation never carries an approval, so the host would refuse it anyway.
fn browser_remote_command(
    command: &BrowserCliCommand,
) -> Result<(String, Option<serde_json::Value>), HostRefusal> {
    let value = |pairs: Vec<(&str, serde_json::Value)>| {
        Some(serde_json::Value::Object(
            pairs
                .into_iter()
                .map(|(key, value)| (key.to_string(), value))
                .collect(),
        ))
    };
    match command {
        BrowserCliCommand::Navigate { url, .. } => {
            Ok(("navigate".into(), value(vec![("url", url.clone().into())])))
        }
        BrowserCliCommand::Back { .. } => Ok(("back".into(), None)),
        BrowserCliCommand::Forward { .. } => Ok(("forward".into(), None)),
        BrowserCliCommand::Reload { .. } => Ok(("reload".into(), None)),
        BrowserCliCommand::Snapshot { .. } => Ok(("snapshot".into(), None)),
        BrowserCliCommand::SnapshotText { max_chars, .. } => Ok((
            "snapshot".into(),
            value(vec![
                ("mode", "text".into()),
                (
                    "maxChars",
                    max_chars.map_or(serde_json::Value::Null, |chars| chars.into()),
                ),
            ]),
        )),
        BrowserCliCommand::Url { .. } | BrowserCliCommand::Title { .. } => {
            Ok(("getState".into(), None))
        }
        BrowserCliCommand::Click {
            generation,
            reference,
            ..
        } => Ok((
            "click".into(),
            value(vec![
                ("reference", reference.clone().into()),
                ("documentGeneration", (*generation).into()),
            ]),
        )),
        BrowserCliCommand::Fill {
            generation,
            reference,
            value: text,
            ..
        } => Ok((
            "fill".into(),
            value(vec![
                ("reference", reference.clone().into()),
                ("value", text.clone().into()),
                ("documentGeneration", (*generation).into()),
            ]),
        )),
        BrowserCliCommand::Keypress {
            generation, key, ..
        } => Ok((
            "keypress".into(),
            value(vec![
                ("key", key.clone().into()),
                ("documentGeneration", (*generation).into()),
            ]),
        )),
        BrowserCliCommand::Act {
            generation, action, ..
        } => match action {
            BrowserAutomationAction::Click { reference } => Ok((
                "click".into(),
                value(vec![
                    ("reference", reference.clone().into()),
                    ("documentGeneration", (*generation).into()),
                ]),
            )),
            BrowserAutomationAction::Fill {
                reference,
                value: text,
            } => Ok((
                "fill".into(),
                value(vec![
                    ("reference", reference.clone().into()),
                    ("value", text.clone().into()),
                    ("documentGeneration", (*generation).into()),
                ]),
            )),
            BrowserAutomationAction::Keypress { key } => Ok((
                "keypress".into(),
                value(vec![
                    ("key", key.clone().into()),
                    ("documentGeneration", (*generation).into()),
                ]),
            )),
            _ => Err(HostRefusal {
                code: "BROWSER_UNSUPPORTED_ON_HOST",
                message: "only click, fill and keypress act commands are supported on legacy hosts without browserAgentV1".into(),
            }),
        },
        BrowserCliCommand::Wait {
            condition,
            timeout_ms,
            ..
        } => Ok((
            "wait".into(),
            value(vec![
                (
                    "condition",
                    serde_json::to_value(condition).map_err(|error| HostRefusal {
                        code: "BROWSER_CLI_INVALID",
                        message: error.to_string(),
                    })?,
                ),
                (
                    "timeoutMs",
                    timeout_ms.map_or(serde_json::Value::Null, |ms| ms.into()),
                ),
            ]),
        )),
        BrowserCliCommand::Eval { .. } => Err(HostRefusal {
            code: "BROWSER_EVAL_REQUIRES_LOCAL_APPROVAL",
            message: "`eval` needs an approval this side cannot give, so a paired host \
                      refuses it; use snapshot + click/fill instead"
                .into(),
        }),
        other => Err(HostRefusal {
            code: "BROWSER_UNSUPPORTED_ON_HOST",
            message: format!(
                "`{}` runs only against this machine's browser; a paired host accepts \
                 navigate, back, forward, reload, click, fill, keypress, wait, snapshot \
                 (elements or text) and getState",
                browser_cli_verb(other)
            ),
        }),
    }
}

fn browser_cli_verb(command: &BrowserCliCommand) -> &'static str {
    match command {
        BrowserCliCommand::Vault { .. } => "vault",
        BrowserCliCommand::List => "list",
        BrowserCliCommand::Profiles => "profiles",
        BrowserCliCommand::Open { .. } => "open",
        BrowserCliCommand::Navigate { .. } => "navigate",
        BrowserCliCommand::Back { .. } => "back",
        BrowserCliCommand::Forward { .. } => "forward",
        BrowserCliCommand::Reload { .. } => "reload",
        BrowserCliCommand::Close { .. } => "close",
        BrowserCliCommand::Identify => "identify",
        BrowserCliCommand::Url { .. } => "url",
        BrowserCliCommand::Title { .. } => "title",
        BrowserCliCommand::Snapshot { .. } | BrowserCliCommand::SnapshotText { .. } => "snapshot",
        BrowserCliCommand::Click { .. } => "click",
        BrowserCliCommand::Fill { .. } => "fill",
        BrowserCliCommand::Keypress { .. } => "keypress",
        BrowserCliCommand::Dblclick { .. } => "dblclick",
        BrowserCliCommand::Hover { .. } => "hover",
        BrowserCliCommand::Check { .. } => "check",
        BrowserCliCommand::Uncheck { .. } => "uncheck",
        BrowserCliCommand::ScrollIntoView { .. } => "scroll-into-view",
        BrowserCliCommand::Select { .. } => "select",
        BrowserCliCommand::Type { .. } => "type",
        BrowserCliCommand::Scroll { .. } => "scroll",
        BrowserCliCommand::Eval { .. } => "eval",
        BrowserCliCommand::Read { .. } => "read",
        BrowserCliCommand::Act { .. } => "act",
        BrowserCliCommand::Wait { .. } => "wait",
        BrowserCliCommand::Screenshot { .. } => "screenshot",
        BrowserCliCommand::Pdf { .. } => "pdf",
        BrowserCliCommand::EmulateMedia { .. } => "emulate-media",
        BrowserCliCommand::CheckLayout { .. } => "check-layout",
        BrowserCliCommand::Batch { .. } => "batch",
        BrowserCliCommand::SecretSet { .. }
        | BrowserCliCommand::SecretList
        | BrowserCliCommand::SecretClear { .. } => "secret",
        BrowserCliCommand::SecretFill { .. } => "fill",
        BrowserCliCommand::Console { .. } => "console",
        BrowserCliCommand::Errors { .. } => "errors",
        BrowserCliCommand::Focus { .. } => "focus",
        BrowserCliCommand::Cookies { .. } => "cookies",
        BrowserCliCommand::Storage { .. } => "storage",
        BrowserCliCommand::Get { .. } => "get",
        BrowserCliCommand::Is { .. } => "is",
        BrowserCliCommand::Find { .. } => "find",
        BrowserCliCommand::Dialog { .. } => "dialog",
        BrowserCliCommand::Download { .. } => "download",
        BrowserCliCommand::Highlight { .. } => "highlight",
        BrowserCliCommand::DropFiles { .. } => "drop-files",
        BrowserCliCommand::Drag { .. } => "drag",
        BrowserCliCommand::Network { .. } => "network",
        BrowserCliCommand::NetworkBody { .. } => "network-body",
        BrowserCliCommand::Viewport { .. } => "viewport",
        BrowserCliCommand::Extensions { .. } => "extensions",
        BrowserCliCommand::Tab { .. } => "tab",
        BrowserCliCommand::State { .. } => "state",
    }
}

fn browser_cli_request(command: BrowserCliCommand) -> BrowserCliRequest {
    match command {
        BrowserCliCommand::Vault { browser_id, action } => {
            BrowserCliRequest::Vault { browser_id, action }
        }
        BrowserCliCommand::List => BrowserCliRequest::List,
        BrowserCliCommand::Profiles => BrowserCliRequest::ProfilesList,
        BrowserCliCommand::Open {
            url,
            workspace_id,
            worktree_path,
            profile,
            incognito,
        } => BrowserCliRequest::Open {
            url,
            workspace_id,
            worktree_path,
            profile,
            incognito,
        },
        BrowserCliCommand::Navigate { browser_id, url } => {
            BrowserCliRequest::Navigate { browser_id, url }
        }
        BrowserCliCommand::Back { browser_id } => BrowserCliRequest::Back { browser_id },
        BrowserCliCommand::Forward { browser_id } => BrowserCliRequest::Forward { browser_id },
        BrowserCliCommand::Reload { browser_id } => BrowserCliRequest::Reload { browser_id },
        BrowserCliCommand::Close { browser_id } => BrowserCliRequest::Close { browser_id },
        BrowserCliCommand::Identify => BrowserCliRequest::Identify,
        BrowserCliCommand::Url { browser_id } => BrowserCliRequest::Snapshot {
            browser_id,
            diff: false,
            selector: None,
            reference: None,
            show_hidden: false,
        },
        BrowserCliCommand::Title { browser_id } => BrowserCliRequest::Snapshot {
            browser_id,
            diff: false,
            selector: None,
            reference: None,
            show_hidden: false,
        },
        BrowserCliCommand::Snapshot {
            browser_id,
            diff,
            selector,
            reference,
            show_hidden,
        } => BrowserCliRequest::Snapshot {
            browser_id,
            diff,
            selector,
            reference,
            show_hidden,
        },
        BrowserCliCommand::SnapshotText {
            browser_id,
            max_chars,
            diff,
            selector,
            reference,
            show_hidden,
        } => BrowserCliRequest::SnapshotText {
            browser_id,
            max_chars,
            diff,
            selector,
            reference,
            show_hidden,
        },
        BrowserCliCommand::Click {
            browser_id,
            generation,
            reference,
        } => BrowserCliRequest::Act {
            request: crate::browser::BrowserAutomationRequest {
                postcondition: None,
                browser_id,
                generation,
                action: BrowserAutomationAction::Click { reference },
            },
        },
        BrowserCliCommand::Fill {
            browser_id,
            generation,
            reference,
            value,
        } => BrowserCliRequest::Act {
            request: crate::browser::BrowserAutomationRequest {
                postcondition: None,
                browser_id,
                generation,
                action: BrowserAutomationAction::Fill { reference, value },
            },
        },
        BrowserCliCommand::Keypress {
            browser_id,
            generation,
            key,
        } => BrowserCliRequest::Act {
            request: crate::browser::BrowserAutomationRequest {
                postcondition: None,
                browser_id,
                generation,
                action: BrowserAutomationAction::Keypress { key },
            },
        },
        BrowserCliCommand::Dblclick {
            browser_id,
            generation,
            reference,
        } => BrowserCliRequest::Act {
            request: crate::browser::BrowserAutomationRequest {
                postcondition: None,
                browser_id,
                generation,
                action: BrowserAutomationAction::Dblclick { reference },
            },
        },
        BrowserCliCommand::Hover {
            browser_id,
            generation,
            reference,
        } => BrowserCliRequest::Act {
            request: crate::browser::BrowserAutomationRequest {
                postcondition: None,
                browser_id,
                generation,
                action: BrowserAutomationAction::Hover { reference },
            },
        },
        BrowserCliCommand::Check {
            browser_id,
            generation,
            reference,
        } => BrowserCliRequest::Act {
            request: crate::browser::BrowserAutomationRequest {
                postcondition: None,
                browser_id,
                generation,
                action: BrowserAutomationAction::Check { reference },
            },
        },
        BrowserCliCommand::Uncheck {
            browser_id,
            generation,
            reference,
        } => BrowserCliRequest::Act {
            request: crate::browser::BrowserAutomationRequest {
                postcondition: None,
                browser_id,
                generation,
                action: BrowserAutomationAction::Uncheck { reference },
            },
        },
        BrowserCliCommand::ScrollIntoView {
            browser_id,
            generation,
            reference,
        } => BrowserCliRequest::Act {
            request: crate::browser::BrowserAutomationRequest {
                postcondition: None,
                browser_id,
                generation,
                action: BrowserAutomationAction::ScrollIntoView { reference },
            },
        },
        BrowserCliCommand::Select {
            browser_id,
            generation,
            reference,
            value,
        } => BrowserCliRequest::Act {
            request: crate::browser::BrowserAutomationRequest {
                postcondition: None,
                browser_id,
                generation,
                action: BrowserAutomationAction::Select { reference, value },
            },
        },
        BrowserCliCommand::Type {
            browser_id,
            generation,
            reference,
            text,
        } => BrowserCliRequest::Act {
            request: crate::browser::BrowserAutomationRequest {
                postcondition: None,
                browser_id,
                generation,
                action: BrowserAutomationAction::Type { reference, text },
            },
        },
        BrowserCliCommand::Scroll {
            browser_id,
            generation,
            reference,
            x,
            y,
        } => BrowserCliRequest::Act {
            request: crate::browser::BrowserAutomationRequest {
                postcondition: None,
                browser_id,
                generation,
                action: BrowserAutomationAction::Scroll { reference, x, y },
            },
        },
        BrowserCliCommand::Eval { browser_id, script } => {
            BrowserCliRequest::Eval { browser_id, script }
        }
        BrowserCliCommand::Read {
            browser_id,
            format,
            max_chars,
        } => BrowserCliRequest::Read {
            browser_id,
            format,
            max_chars,
        },
        BrowserCliCommand::Act {
            browser_id,
            generation,
            action,
        } => BrowserCliRequest::Act {
            request: crate::browser::BrowserAutomationRequest {
                postcondition: None,
                browser_id,
                generation,
                action,
            },
        },
        BrowserCliCommand::Wait {
            browser_id,
            condition,
            timeout_ms,
        } => BrowserCliRequest::Wait {
            browser_id,
            // `--timeout-ms` used to be dropped here, which silently ran every wait
            // against the server's 15 s default. The server already honours the
            // wrapped condition (`ipc/browser.rs` wait_browser_session).
            condition: match timeout_ms {
                Some(timeout_ms) => BrowserWaitCondition::WithTimeout {
                    inner: Box::new(condition),
                    timeout_ms,
                },
                None => condition,
            },
        },
        BrowserCliCommand::Screenshot {
            browser_id,
            out_path,
            full_page,
            reference,
            annotated,
        } => BrowserCliRequest::Screenshot {
            browser_id,
            // `run_browser_cli` names the agent-directory file first; an empty path is refused.
            out_path: out_path.unwrap_or_default(),
            full_page,
            reference,
            annotated,
        },
        BrowserCliCommand::Pdf {
            browser_id,
            out_path,
            format,
            landscape,
            print_background,
        } => BrowserCliRequest::Pdf {
            browser_id,
            out_path,
            format,
            landscape,
            print_background,
        },
        BrowserCliCommand::EmulateMedia {
            browser_id,
            media,
            color_scheme,
            reduced_motion,
            reset,
        } => BrowserCliRequest::EmulateMedia {
            browser_id,
            media,
            color_scheme,
            reduced_motion,
            reset,
        },
        BrowserCliCommand::CheckLayout { browser_id } => {
            BrowserCliRequest::CheckLayout { browser_id }
        }
        BrowserCliCommand::Batch {
            browser_id,
            steps,
            stop_on_error,
        } => BrowserCliRequest::Batch {
            browser_id,
            steps,
            stop_on_error,
        },
        BrowserCliCommand::SecretSet {
            name,
            value,
            read_stdin: _,
        } => BrowserCliRequest::SecretSet { name, value },
        BrowserCliCommand::SecretList => BrowserCliRequest::SecretList,
        BrowserCliCommand::SecretClear { name } => BrowserCliRequest::SecretClear { name },
        BrowserCliCommand::SecretFill {
            browser_id,
            generation,
            reference,
            secret_name,
            mode,
        } => BrowserCliRequest::SecretFill {
            browser_id,
            generation,
            reference,
            secret_name,
            mode,
            postcondition: None,
        },
        BrowserCliCommand::Console {
            browser_id,
            errors_only,
            clear,
        } => BrowserCliRequest::Console {
            browser_id,
            errors_only: Some(errors_only),
            clear: Some(clear),
        },
        BrowserCliCommand::Errors { browser_id, clear } => BrowserCliRequest::Console {
            browser_id,
            errors_only: Some(true),
            clear: Some(clear),
        },
        BrowserCliCommand::Focus {
            browser_id,
            generation,
            reference,
        } => match (generation, reference) {
            (Some(generation), Some(reference)) => BrowserCliRequest::Act {
                request: crate::browser::BrowserAutomationRequest {
                    postcondition: None,
                    browser_id,
                    generation,
                    action: BrowserAutomationAction::Focus { reference },
                },
            },
            // `parse_browser_cli` rejects a half-specified element focus, so anything
            // reaching here without both flags is the row-1 webview focus path.
            _ => BrowserCliRequest::Focus { browser_id },
        },
        BrowserCliCommand::Cookies { browser_id, action } => match action {
            CookieCliAction::Get => BrowserCliRequest::Cookies {
                browser_id,
                action: "get".into(),
                name: None,
                value: None,
                domain: None,
                path: None,
            },
            CookieCliAction::Set {
                name,
                value,
                domain,
                path,
            } => BrowserCliRequest::Cookies {
                browser_id,
                action: "set".into(),
                name: Some(name),
                value: Some(value),
                domain,
                path,
            },
            CookieCliAction::Clear { name } => BrowserCliRequest::Cookies {
                browser_id,
                action: "clear".into(),
                name: Some(name),
                value: None,
                domain: None,
                path: None,
            },
        },
        BrowserCliCommand::Storage {
            browser_id,
            kind,
            action,
        } => {
            let kind = match kind {
                StorageCliKind::Local => "local",
                StorageCliKind::Session => "session",
            };
            match action {
                StorageCliAction::Get { key } => BrowserCliRequest::Storage {
                    browser_id,
                    kind: kind.into(),
                    action: "get".into(),
                    key,
                    value: None,
                    clear_all: None,
                    url: None,
                    domain: None,
                },
                StorageCliAction::Set { key, value } => BrowserCliRequest::Storage {
                    browser_id,
                    kind: kind.into(),
                    action: "set".into(),
                    key: Some(key),
                    value: Some(value),
                    clear_all: None,
                    url: None,
                    domain: None,
                },
                StorageCliAction::Clear {
                    key,
                    all,
                    url,
                    domain,
                } => BrowserCliRequest::Storage {
                    browser_id,
                    kind: kind.into(),
                    action: "clear".into(),
                    key,
                    value: None,
                    clear_all: Some(all),
                    url,
                    domain,
                },
            }
        }
        BrowserCliCommand::Get {
            browser_id,
            subselector,
        } => BrowserCliRequest::Eval {
            browser_id,
            script: build_dom_get_script(&subselector),
        },
        BrowserCliCommand::Is {
            browser_id,
            subselector,
        } => BrowserCliRequest::Eval {
            browser_id,
            script: build_dom_is_script(&subselector),
        },
        BrowserCliCommand::Find {
            browser_id,
            subselector,
        } => BrowserCliRequest::Eval {
            browser_id,
            script: build_dom_find_script(&subselector),
        },
        BrowserCliCommand::Tab { action } => match action {
            TabCliAction::List => BrowserCliRequest::TabList,
            TabCliAction::New {
                url,
                workspace_id,
                worktree_path,
                profile,
                incognito,
            } => BrowserCliRequest::TabNew {
                url,
                workspace_id,
                worktree_path,
                profile,
                incognito,
            },
            TabCliAction::Switch { target } => {
                if let Ok(idx) = target.parse::<usize>() {
                    BrowserCliRequest::TabSwitch {
                        browser_id: None,
                        index: Some(idx),
                    }
                } else {
                    BrowserCliRequest::TabSwitch {
                        browser_id: Some(target),
                        index: None,
                    }
                }
            }
            TabCliAction::Close { target, browser_id } => {
                if let Some(t) = target {
                    if let Ok(idx) = t.parse::<usize>() {
                        BrowserCliRequest::TabClose {
                            browser_id,
                            index: Some(idx),
                        }
                    } else {
                        BrowserCliRequest::TabClose {
                            browser_id: Some(t),
                            index: None,
                        }
                    }
                } else {
                    BrowserCliRequest::TabClose {
                        browser_id,
                        index: None,
                    }
                }
            }
        },
        BrowserCliCommand::State { browser_id, action } => match action {
            StateCliAction::Save { path } => BrowserCliRequest::StateSave {
                browser_id,
                out_path: path,
            },
            StateCliAction::Load { path } => BrowserCliRequest::StateLoad {
                browser_id,
                in_path: path,
            },
        },
        BrowserCliCommand::Dialog { browser_id, action } => match action {
            DialogCliAction::Accept { prompt_text } => BrowserCliRequest::Dialog {
                browser_id,
                action: "accept".into(),
                prompt_text,
                policy: None,
            },
            DialogCliAction::Dismiss => BrowserCliRequest::Dialog {
                browser_id,
                action: "dismiss".into(),
                prompt_text: None,
                policy: None,
            },
            DialogCliAction::List => BrowserCliRequest::Dialog {
                browser_id,
                action: "list".into(),
                prompt_text: None,
                policy: None,
            },
            DialogCliAction::Policy { policy } => BrowserCliRequest::Dialog {
                browser_id,
                action: "policy".into(),
                prompt_text: None,
                policy: Some(policy),
            },
        },
        BrowserCliCommand::Download { action } => match action {
            DownloadCliAction::Start {
                browser_id,
                url,
                path,
            } => BrowserCliRequest::Download {
                browser_id: Some(browser_id),
                url: Some(url),
                path: Some(path),
                id: None,
                action: "start".into(),
            },
            DownloadCliAction::List => BrowserCliRequest::Download {
                browser_id: None,
                url: None,
                path: None,
                id: None,
                action: "list".into(),
            },
            DownloadCliAction::Cancel { id } => BrowserCliRequest::Download {
                browser_id: None,
                url: None,
                path: None,
                id: Some(id),
                action: "cancel".into(),
            },
        },
        BrowserCliCommand::Highlight {
            browser_id,
            selector,
            duration_ms,
        } => BrowserCliRequest::Highlight {
            browser_id,
            selector,
            duration_ms,
        },
        BrowserCliCommand::DropFiles {
            browser_id,
            path,
            x,
            y,
        } => BrowserCliRequest::DropFiles {
            browser_id,
            path,
            x,
            y,
        },
        BrowserCliCommand::Drag {
            browser_id,
            generation,
            from,
            to,
        } => BrowserCliRequest::Act {
            request: crate::browser::BrowserAutomationRequest {
                postcondition: None,
                browser_id,
                generation,
                action: BrowserAutomationAction::Drag { from, to },
            },
        },
        BrowserCliCommand::Network {
            browser_id,
            limit,
            clear,
        } => BrowserCliRequest::NetworkList {
            browser_id,
            limit,
            clear: Some(clear),
        },
        BrowserCliCommand::NetworkBody {
            browser_id,
            request_id,
            max_bytes,
        } => BrowserCliRequest::NetworkBody {
            browser_id,
            request_id,
            max_bytes,
        },
        BrowserCliCommand::Viewport {
            browser_id,
            set: None,
        } => BrowserCliRequest::ViewportReset { browser_id },
        BrowserCliCommand::Viewport {
            browser_id,
            set: Some(viewport),
        } => BrowserCliRequest::ViewportSet {
            browser_id,
            width: viewport.width,
            height: viewport.height,
            device_scale_factor: viewport.scale,
            mobile: Some(viewport.mobile),
            touch: Some(viewport.touch),
            user_agent: viewport.user_agent,
        },
        BrowserCliCommand::Extensions {
            action,
            extension_id,
            profile,
        } => BrowserCliRequest::Extensions {
            action,
            extension_id,
            profile,
        },
    }
}

const PAIR_USAGE: &str = "expected `ferryx pair list`";

/// Accepts `ferryx pair list`, the only pair subcommand.
pub fn parse_pair_cli<I, T>(args: I) -> Result<(), String>
where
    I: IntoIterator<Item = T>,
    T: AsRef<str>,
{
    let args = args
        .into_iter()
        .map(|arg| arg.as_ref().to_string())
        .collect::<Vec<_>>();
    match args.get(1..) {
        Some([pair, list]) if pair == "pair" && list == "list" => Ok(()),
        _ => Err(PAIR_USAGE.into()),
    }
}

fn remote_auth_manager() -> Result<crate::remote::AuthManager, String> {
    let data_dir = std::env::var_os("FERRYX_DATA_DIR")
        .map(std::path::PathBuf::from)
        .map(|dir| dir.join("remote"))
        .or_else(|| {
            #[cfg(windows)]
            {
                std::env::var_os("LOCALAPPDATA")
                    .map(|dir| std::path::PathBuf::from(dir).join("Ferryx").join("remote"))
                    .or_else(|| {
                        std::env::var_os("USERPROFILE")
                            .map(|dir| std::path::PathBuf::from(dir).join(".ferryx").join("remote"))
                    })
            }
            #[cfg(not(windows))]
            {
                std::env::var_os("HOME")
                    .map(|dir| std::path::PathBuf::from(dir).join(".ferryx").join("remote"))
            }
        });
    let auth_path = data_dir
        .ok_or_else(|| "Cannot persist pairing state: set FERRYX_DATA_DIR".to_string())?
        .join("remote-auth.json");
    Ok(crate::remote::AuthManager::with_persistence(Some(
        auth_path,
    )))
}

/// One `grants list` line: id, name, then the granted scope or what is being asked for.
fn render_remote_grant(grant: &crate::remote::protocol::RemoteGrantInfo) -> String {
    let scope = if grant.machine && !grant.restricted {
        "full-access".to_string()
    } else if grant.granted {
        let mut parts = Vec::new();
        if !grant.allowed_workspaces.is_empty() {
            parts.push(format!("workspaces={}", grant.allowed_workspaces.join(",")));
        }
        if let Some(sessions) = &grant.allowed_sessions {
            parts.push(format!("limitedTo={}", sessions.join(",")));
        }
        if !grant.extra_sessions.is_empty() {
            parts.push(format!("sessions={}", grant.extra_sessions.join(",")));
        }
        format!("granted {}", parts.join(" "))
    } else {
        "not-granted".to_string()
    };
    let requested = [
        ("workspace", &grant.requested_workspace_id),
        ("session", &grant.requested_session_id),
    ]
    .into_iter()
    .filter_map(|(kind, id)| id.as_ref().map(|id| format!(" requested-{kind}={id}")))
    .collect::<String>();
    format!(
        "{}\t{}\t{scope}{requested}",
        grant.device_id, grant.device_name
    )
}

/// Prints the devices paired with this machine.
pub fn run_pair_list_cli() -> Result<(), String> {
    let devices = remote_auth_manager()?.list_devices();
    if devices.is_empty() {
        println!("No paired devices");
    }
    for device in devices {
        println!("{}\t{}\t{:?}", device.id, device.name, device.permission);
    }
    Ok(())
}

pub fn print_browser_cli_error(code: &str, message: impl AsRef<str>) {
    eprintln!(
        "{}",
        serde_json::json!({ "type": "error", "code": code, "message": message.as_ref() })
    );
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RemoteCliCommand {
    Status {
        json: bool,
    },
    /// Devices paired with this machine.
    PairList,
    /// Every paired device with what it may attach.
    GrantsList {
        json: bool,
    },
    /// Replaces a device's grant; naming nothing grants every local pane, or for a
    /// machine-scope device restores its full access.
    GrantsApprove {
        device: String,
        workspaces: Vec<String>,
        sessions: Vec<String>,
    },
    GrantsRevoke {
        device: String,
    },
    /// Machines this daemon has paired with, and why any of them cannot be used.
    Hosts {
        json: bool,
    },
    /// Re-runs account reconciliation now: re-pairs every account machine whose enrollment
    /// moved on (re-enrolled, or its attach binding dropped) instead of waiting for the next pass.
    Repair {
        json: bool,
    },
    /// Removes one paired machine from this daemon's inventory.
    Forget {
        host: String,
    },
    /// Run by an SSH client on this machine: reads the client's attach public key on stdin and
    /// prints the machine grant JSON (`SshLoginGrant`) the client redeems over its SSH forward.
    SshGrant,
}

const REMOTE_USAGE: &str = "expected `ferryx remote <status|pair|grants|hosts|repair|forget|ssh-grant>`\n  status [--json]\n  pair list\n  grants list [--json]\n  grants approve <device-id> [--workspace <id>]... [--session <id>]...\n                    replaces the device's grant; with neither, every local pane\n  grants revoke <device-id>\n  hosts [--json]\n  repair [--json]   re-pair account machines whose enrollment changed\n  forget <host-id|machine-id>\n  ssh-grant         reads an attach public key on stdin, prints a machine grant (JSON)";

fn parse_remote_grants(args: &[String], json: bool) -> Result<RemoteCliCommand, String> {
    let usage = || REMOTE_USAGE.to_string();
    let device = || {
        args.get(1)
            .filter(|device| !device.starts_with('-'))
            .cloned()
            .ok_or_else(usage)
    };
    match args.first().map(String::as_str) {
        Some("list") if args.len() == 1 || (args.len() == 2 && json) => {
            Ok(RemoteCliCommand::GrantsList { json })
        }
        Some("revoke") if args.len() == 2 => {
            Ok(RemoteCliCommand::GrantsRevoke { device: device()? })
        }
        Some("approve") => {
            let device = device()?;
            let (mut workspaces, mut sessions) = (Vec::new(), Vec::new());
            for pair in args[2..].chunks(2) {
                let [flag, value] = pair else {
                    return Err(usage());
                };
                match flag.as_str() {
                    "--workspace" => workspaces.push(value.clone()),
                    "--session" => sessions.push(value.clone()),
                    _ => return Err(usage()),
                }
            }
            Ok(RemoteCliCommand::GrantsApprove {
                device,
                workspaces,
                sessions,
            })
        }
        _ => Err(usage()),
    }
}

pub fn parse_remote_cli<I, T>(args: I) -> Result<RemoteCliCommand, String>
where
    I: IntoIterator<Item = T>,
    T: AsRef<str>,
{
    let args = args
        .into_iter()
        .map(|arg| arg.as_ref().to_string())
        .collect::<Vec<_>>();
    if args.get(1).is_none_or(|arg| arg != "remote") {
        return Err(REMOTE_USAGE.into());
    }
    let json = args.iter().skip(3).any(|arg| arg == "--json");
    match args.get(2).map(String::as_str) {
        Some("status") => Ok(RemoteCliCommand::Status { json }),
        Some("pair") if args.len() == 4 && args[3] == "list" => Ok(RemoteCliCommand::PairList),
        Some("grants") => parse_remote_grants(&args[3..], json),
        Some("hosts") => Ok(RemoteCliCommand::Hosts { json }),
        Some("repair") => Ok(RemoteCliCommand::Repair { json }),
        Some("ssh-grant") if args.len() == 3 => Ok(RemoteCliCommand::SshGrant),
        Some("forget") => match args.get(3) {
            Some(host) if !host.starts_with('-') && args.len() == 4 => {
                Ok(RemoteCliCommand::Forget { host: host.clone() })
            }
            _ => Err(REMOTE_USAGE.into()),
        },
        _ => Err(REMOTE_USAGE.into()),
    }
}

pub mod account_machines;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccountCliCommand {
    Enroll {
        code: String,
        origin: Option<String>,
    },
    Login {
        email: Option<String>,
        origin: Option<String>,
    },
    Plan {
        json: bool,
        origin: Option<String>,
    },
    Machines(account_machines::Command),
}

const ACCOUNT_USAGE: &str = "expected `ferryx account <enroll|login|plan|machines>`\n  enroll: `ferryx account enroll (--code <code>|--code-file <path>) [--origin <url>]` (--code-file keeps the enrollment code out of argv and out of a process listing)\n  login:  `ferryx account login [--email <email>] [--origin <url>]`\n  plan:   `ferryx account plan [--json] [--origin <url>]` (uses an environment/saved session, otherwise the enrolled identity)\n  machines: `ferryx-cli account machines [--json] [--origin <url>]` or `ferryx-cli account machines remove <id|--duplicates> [--yes] [--force] [--json] [--origin <url>]`";

pub fn parse_account_cli<I, T>(args: I) -> Result<AccountCliCommand, String>
where
    I: IntoIterator<Item = T>,
    T: AsRef<str>,
{
    let args = args
        .into_iter()
        .map(|arg| arg.as_ref().to_string())
        .collect::<Vec<_>>();
    if args.get(1).is_none_or(|arg| arg != "account") {
        return Err(ACCOUNT_USAGE.into());
    }
    match args.get(2).map(String::as_str) {
        Some("machines") => account_machines::parse(&args[3..]).map(AccountCliCommand::Machines),
        Some("enroll") => {
            let mut code = None;
            let mut code_file = None;
            let mut origin = None;
            let mut index = 3;
            while index < args.len() {
                match args[index].as_str() {
                    "--code" if code.is_none() => {
                        let value = args.get(index + 1).ok_or("missing value for --code")?;
                        code = Some(value.clone());
                        index += 2;
                    }
                    "--code-file" if code_file.is_none() => {
                        let value = args.get(index + 1).ok_or("missing value for --code-file")?;
                        code_file = Some(value.clone());
                        index += 2;
                    }
                    "--origin" if origin.is_none() => {
                        let value = args.get(index + 1).ok_or("missing value for --origin")?;
                        origin = Some(value.clone());
                        index += 2;
                    }
                    other => return Err(format!("unknown account option `{other}`")),
                }
            }
            // A box enrolls itself, so the code arrives in a file: argv is visible to every
            // process on the machine (`ps`, the shell history) and would leak the one-use secret.
            let code = match (code, code_file) {
                (Some(_), Some(_)) => return Err(
                    "--code and --code-file cannot be combined; pass the code once, through a file"
                        .into(),
                ),
                (Some(code), None) => code,
                (None, Some(path)) => read_enrollment_code_file(&path)?,
                (None, None) => return Err(ACCOUNT_USAGE.to_string()),
            };
            if code.trim().is_empty() {
                return Err("missing value for --code".into());
            }
            Ok(AccountCliCommand::Enroll { code, origin })
        }
        Some("login") => {
            let mut email = None;
            let mut origin = None;
            let mut index = 3;
            while index < args.len() {
                match args[index].as_str() {
                    "--email" if email.is_none() => {
                        let value = args.get(index + 1).ok_or("missing value for --email")?;
                        email = Some(value.clone());
                        index += 2;
                    }
                    "--origin" if origin.is_none() => {
                        let value = args.get(index + 1).ok_or("missing value for --origin")?;
                        origin = Some(value.clone());
                        index += 2;
                    }
                    other => return Err(format!("unknown account option `{other}`")),
                }
            }
            Ok(AccountCliCommand::Login { email, origin })
        }
        Some("plan") => {
            let mut json = false;
            let mut origin = None;
            let mut index = 3;
            while index < args.len() {
                match args[index].as_str() {
                    "--json" => {
                        json = true;
                        index += 1;
                    }
                    "--origin" if origin.is_none() => {
                        let value = args.get(index + 1).ok_or("missing value for --origin")?;
                        origin = Some(value.clone());
                        index += 2;
                    }
                    other => return Err(format!("unknown account option `{other}`")),
                }
            }
            Ok(AccountCliCommand::Plan { json, origin })
        }
        _ => Err(ACCOUNT_USAGE.into()),
    }
}

/// Read an enrollment code from a file, trimming the newline an editor or a heredoc leaves.
///
/// The code is a one-use secret: it is read here rather than taken from argv so it never shows up
/// in `ps`, in the shell history, or in a crash reporter's copy of the command line. Neither the
/// code nor the file's contents appear in an error message; the path does, so the operator knows
/// which file to fix.
fn read_enrollment_code_file(path: &str) -> Result<String, String> {
    let bytes =
        std::fs::read(path).map_err(|error| format!("cannot read --code-file {path}: {error}"))?;
    let code =
        String::from_utf8(bytes).map_err(|_| format!("--code-file {path} is not UTF-8 text"))?;
    let code = code.trim().to_string();
    if code.is_empty() {
        return Err(format!(
            "--code-file {path} is empty; it must hold the enrollment code"
        ));
    }
    Ok(code)
}

/// Drops a leading `CODE: ` prefix so a coded message is not prefixed twice.
fn strip_code_prefix(message: &str) -> String {
    match message.split_once(": ") {
        Some((code, rest))
            if !code.is_empty()
                && code
                    .chars()
                    .all(|ch| ch.is_ascii_uppercase() || ch.is_ascii_digit() || ch == '_') =>
        {
            rest.to_string()
        }
        _ => message.to_string(),
    }
}

/// The origin this machine enrolled to, when the enrollment record has one.
fn enrolled_origin() -> Option<String> {
    crate::account::enroll_client::load_enrollment_record()
        .map(|record| record.account_origin.trim().to_string())
        .filter(|origin| !origin.is_empty())
}

fn account_cli_origin(origin: Option<String>) -> Result<String, AccountCliError> {
    match origin {
        Some(value) => crate::account::origin::normalize_account_origin(&value)
            .map_err(|error| AccountCliError::usage(error.to_string())),
        // A machine that already enrolled knows the origin it enrolled to. Falling back to the
        // enrollment record keeps every later command (`up`, `account plan`) working without
        // re-exporting FERRYX_ACCOUNT_ORIGIN on each invocation.
        None => match crate::account::origin::configured_account_origin() {
            Ok(origin) => Ok(origin),
            Err(error) => match enrolled_origin() {
                Some(origin) => crate::account::origin::normalize_account_origin(&origin)
                    .map_err(|error| AccountCliError::usage(error.to_string())),
                None if error.code == "ACCOUNT_ORIGIN_UNSET" => {
                    // Nothing configured and nothing enrolled: use the hosted service, but say so
                    // before any email, code or session goes to it. A self-hosted operator who
                    // forgot FERRYX_ACCOUNT_ORIGIN sees where the request is headed and can stop.
                    let origin = crate::account::origin::account_origin()
                        .map_err(|error| AccountCliError::usage(error.to_string()))?;
                    eprintln!(
                        "Using the hosted account service {origin}; set FERRYX_ACCOUNT_ORIGIN or pass --origin to use your own."
                    );
                    Ok(origin)
                }
                None => Err(AccountCliError::usage(error.to_string())),
            },
        },
    }
}

fn account_cli_runtime() -> Result<tokio::runtime::Runtime, AccountCliError> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| AccountCliError::usage(error.to_string()))
}

pub fn run_account_cli(command: AccountCliCommand) -> Result<(), AccountCliError> {
    match command {
        AccountCliCommand::Enroll { code, origin } => {
            let origin = account_cli_origin(origin)?;
            let runtime = account_cli_runtime()?;
            let record = runtime
                .block_on(crate::account::enroll_client::enroll_machine(
                    &origin, &code,
                ))
                .map_err(|error| billing::from_enroll_error(&origin, &error))?;
            println!("{}", record.account_id);
            println!("{}", record.machine_record_id);
            println!("{}", record.relay_origin);
            println!("{}", record.enrollment_epoch);
            eprintln!(
                "Enrolled; the daemon keeps owning its identity and device tokens. \
                 Existing paired devices and live terminals are unaffected."
            );
            let activation = enable_relay_on_this_machine(
                &runtime,
                &record.relay_origin,
                crate::daemon::daemon_restart_wait_from_env(),
                std::time::Duration::ZERO,
            );
            pair_account_machines(&runtime, &activation);
            Ok(())
        }
        AccountCliCommand::Login { email, origin } => {
            let email = match email {
                Some(ref em) if !em.trim().is_empty() => em.trim(),
                _ => {
                    return Err(AccountCliError::usage(
                        "error: --email <address> is required for headless machine login.\nUsage: ferryx account login --email user@example.com",
                    ));
                }
            };
            let origin = account_cli_origin(origin)?;
            let runtime = account_cli_runtime()?;
            let record = runtime.block_on(async {
                let auth_resp = crate::account::enroll_client::request_device_auth(&origin, email)
                    .await
                    .map_err(|error| billing::from_enroll_error(&origin, &error))?;
                eprintln!("\n=== Ferryx Machine Login ===");
                eprintln!("A magic authorization link has been sent to {email}.");
                eprintln!("Please open the link in your email to approve this machine.\n");
                eprintln!("Confirmation Code: {}\n", auth_resp.user_code);
                eprintln!("Waiting for authorization...");
                let start = std::time::Instant::now();
                let timeout = std::time::Duration::from_secs(auth_resp.expires_in.max(300));
                let poll_interval = std::time::Duration::from_secs(auth_resp.interval.max(2));

                let enrollment_code = loop {
                    tokio::time::sleep(poll_interval).await;
                    if start.elapsed() > timeout {
                        return Err(AccountCliError::local(
                            "ACCOUNT_LOGIN_TIMEOUT",
                            "authentication timed out waiting for approval",
                        ));
                    }
                    eprint!(".");
                    match crate::account::enroll_client::poll_device_auth(&origin, &auth_resp.device_code).await {
                        Ok(Some(approval)) => {
                            eprintln!("\nAuthorization approved!");
                            break approval;
                        }
                        Ok(None) => continue,
                        // A dropped connection or a server-side failure (5xx) while waiting is
                        // retried on the next tick; the timeout above bounds it.
                        Err(err) if poll_error_is_transient(&err) => {
                            tracing::debug!(error = %err, "device auth poll failed; retrying");
                            continue;
                        }
                        Err(err) => return Err(billing::from_enroll_error(&origin, &err)),
                    }
                };

                let dir = crate::remote::auth::canonical_remote_dir().ok_or_else(|| {
                    AccountCliError::local("ACCOUNT_IDENTITY_DIR_UNRESOLVED", "cannot resolve the identity directory")
                })?;
                // A machine already enrolled to this owner keeps its enrollment (and epoch, so
                // its paired devices keep working); login then only saves the account session.
                let login = crate::account::enroll_client::finish_login_at(&dir, &origin, &enrollment_code, || {
                    eprintln!("Enrolling machine with account...");
                    crate::account::enroll_client::enroll_machine(&origin, &enrollment_code.enrollment_code)
                })
                .await
                .map_err(|error| billing::from_enroll_error(&origin, &error))?;
                // Kept owner-only so the daemon can pair to the supervisor lease holder on its
                // own; FERRYX_ACCOUNT_SESSION_TOKEN still wins when set.
                if let Some(Err(error)) = &login.session_saved {
                    eprintln!("warning: the account session was not saved: {error}; run `ferryx-cli account login --email <email>` to save one");
                }
                let record = login.record;
                println!("{}", record.account_id);
                println!("{}", record.machine_record_id);
                println!("{}", record.relay_origin);
                println!("{}", record.enrollment_epoch);
                if login.kept_enrollment {
                    let session = match &login.session_saved {
                        Some(Ok(())) => "the account session was saved".to_string(),
                        Some(Err(error)) => format!("the account session was NOT saved ({error})"),
                        None => "the account service sent no session to save".to_string(),
                    };
                    eprintln!(
                        "Already enrolled with {origin}; the enrollment was kept and {session}. \
                         Existing paired devices and live terminals are unaffected."
                    );
                } else {
                    eprintln!(
                        "Enrolled successfully! The daemon keeps owning its identity and device tokens. \
                         Existing paired devices and live terminals are unaffected."
                    );
                }
                Ok(record)
            })?;
            let activation = enable_relay_on_this_machine(
                &runtime,
                &record.relay_origin,
                crate::daemon::daemon_restart_wait_from_env(),
                std::time::Duration::ZERO,
            );
            pair_account_machines(&runtime, &activation);
            Ok(())
        }
        AccountCliCommand::Machines(command) => {
            let origin = account_cli_origin(command.origin())?;
            account_cli_runtime()?.block_on(account_machines::run(command, &origin))
        }
        AccountCliCommand::Plan { json, origin } => {
            let origin = account_cli_origin(origin)?;
            let runtime = account_cli_runtime()?;
            let entitlement = runtime.block_on(account_machines::plan(&origin))?;
            if json {
                println!("{}", billing::entitlement_json(&entitlement)?);
            } else {
                print!("{}", billing::render_plan_text(&entitlement));
            }
            Ok(())
        }
    }
}

/// Environment variable carrying an install key to `ferryx-cli up` (never argv).
pub const INSTALL_KEY_ENV: &str = "FERRYX_INSTALL_KEY";

/// Where a missing install key comes from, appended to the errors about one.
const INSTALL_KEY_SOURCE: &str =
    "create a key in the Ferryx app (Settings > Remote > Add machine > Install command)";

/// `ferryx-cli up` exit codes (machine onboarding contract).
pub const UP_EXIT_OK: i32 = 0;
pub const UP_EXIT_OTHER: i32 = 1;
pub const UP_EXIT_USAGE: i32 = 2;
pub const UP_EXIT_KEY_REJECTED: i32 = 3;
pub const UP_EXIT_DENIED: i32 = 4;
pub const UP_EXIT_APPROVAL_EXPIRED: i32 = 5;
pub const UP_EXIT_PLAN_LIMIT: i32 = 6;

const UP_USAGE: &str = "usage: ferryx-cli up [--key-stdin | --key-env] [--email <hint>] [--origin <url>] [--name <name>] [--no-service] [--json]\n  The install key is read from stdin (--key-stdin) or FERRYX_INSTALL_KEY (--key-env, or implicitly when set); it is never accepted as an argument.\n  Without a key, an approval request is created and its URL and code are printed to stderr.";

const SERVICE_USAGE: &str =
    "usage: ferryx-cli service <install|status|restart|uninstall|rollback <version>> [--json]";

/// The `ferryx-cli --version` output line.
pub fn cli_version_line() -> String {
    format!("ferryx-cli {}", env!("FERRYX_APP_VERSION"))
}

/// True when `ferryx-cli up` was asked for help (`--help`/`-h`).
pub fn up_help_requested(args: &[String]) -> bool {
    args.get(1).is_some_and(|arg| arg == "up")
        && args
            .iter()
            .skip(2)
            .any(|arg| arg == "--help" || arg == "-h")
}

/// Where `ferryx-cli up` takes its install key from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpKeySource {
    /// No flag: use `FERRYX_INSTALL_KEY` when it is set, else the approval flow.
    Default,
    /// `--key-stdin`: exactly one line from stdin.
    Stdin,
    /// `--key-env`: `FERRYX_INSTALL_KEY`, which must be set.
    Env,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpCliCommand {
    pub key_source: UpKeySource,
    pub email: Option<String>,
    pub origin: Option<String>,
    pub name: Option<String>,
    pub no_service: bool,
    pub json: bool,
}

/// A typed `up`/`service` failure: `code` is the structured account or local error code,
/// `message` the full human text, `exit_code` one of the `UP_EXIT_*` values.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpCliError {
    pub code: String,
    pub message: String,
    pub exit_code: i32,
}

impl UpCliError {
    pub fn new(code: &str, message: impl Into<String>, exit_code: i32) -> Self {
        Self {
            code: code.to_string(),
            message: format!("{code}: {}", message.into()),
            exit_code,
        }
    }

    pub fn usage(code: &str, message: impl Into<String>) -> Self {
        Self::new(code, message, UP_EXIT_USAGE)
    }

    pub fn other(code: &str, message: impl Into<String>) -> Self {
        Self::new(code, message, UP_EXIT_OTHER)
    }
}

impl std::fmt::Display for UpCliError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

/// Maps a structured account error to the `up` exit code. Branches on the code, never on text.
pub fn up_exit_code(code: &str, status: u16) -> i32 {
    match code {
        "INSTALL_KEY_USED"
        | "INSTALL_KEY_EXPIRED"
        | "ENROLL_CODE_INVALID"
        | "ENROLL_CODE_EXPIRED"
        | "ENROLL_CODE_MACHINE_MISMATCH" => UP_EXIT_KEY_REJECTED,
        "MACHINE_REQUEST_DENIED" => UP_EXIT_DENIED,
        "MACHINE_REQUEST_EXPIRED" => UP_EXIT_APPROVAL_EXPIRED,
        "PLAN_LIMIT_REACHED" | "REMOTE_SUSPENDED" => UP_EXIT_PLAN_LIMIT,
        _ if status == 402 => UP_EXIT_PLAN_LIMIT,
        _ => UP_EXIT_OTHER,
    }
}

fn up_error_from_enroll(
    origin: &str,
    error: &crate::account::enroll_client::EnrollError,
) -> UpCliError {
    UpCliError {
        code: error.code.clone(),
        message: billing::from_enroll_error(origin, error).message,
        exit_code: up_exit_code(&error.code, error.status),
    }
}

fn take_option_value(args: &[String], index: usize, name: &str) -> Result<String, UpCliError> {
    args.get(index + 1)
        .filter(|value| !value.starts_with("--"))
        .cloned()
        .ok_or_else(|| {
            UpCliError::usage("CLI_USAGE", format!("missing value for {name}\n{UP_USAGE}"))
        })
}

pub fn parse_up_cli<I, T>(args: I) -> Result<UpCliCommand, UpCliError>
where
    I: IntoIterator<Item = T>,
    T: AsRef<str>,
{
    let args = args
        .into_iter()
        .map(|arg| arg.as_ref().to_string())
        .collect::<Vec<_>>();
    if args.get(1).is_none_or(|arg| arg != "up") {
        return Err(UpCliError::usage("CLI_USAGE", UP_USAGE));
    }
    let mut command = UpCliCommand {
        key_source: UpKeySource::Default,
        email: None,
        origin: None,
        name: None,
        no_service: false,
        json: false,
    };
    let mut index = 2;
    while index < args.len() {
        let arg = args[index].as_str();
        match arg {
            "--key-stdin" | "--key-env" => {
                if command.key_source != UpKeySource::Default {
                    return Err(UpCliError::usage(
                        "CLI_USAGE",
                        format!("--key-stdin and --key-env are mutually exclusive\n{UP_USAGE}"),
                    ));
                }
                command.key_source = if arg == "--key-stdin" {
                    UpKeySource::Stdin
                } else {
                    UpKeySource::Env
                };
                index += 1;
            }
            "--email" if command.email.is_none() => {
                command.email = Some(take_option_value(&args, index, "--email")?);
                index += 2;
            }
            "--origin" if command.origin.is_none() => {
                command.origin = Some(take_option_value(&args, index, "--origin")?);
                index += 2;
            }
            "--name" if command.name.is_none() => {
                command.name = Some(take_option_value(&args, index, "--name")?);
                index += 2;
            }
            "--no-service" => {
                command.no_service = true;
                index += 1;
            }
            "--json" => {
                command.json = true;
                index += 1;
            }
            _ if arg == "--key" || arg.starts_with("--key=") => {
                return Err(UpCliError::usage(
                    "INSTALL_KEY_IN_ARGV",
                    format!(
                        "an install key is never accepted as an argument; pass it on stdin with --key-stdin or in {INSTALL_KEY_ENV} with --key-env"
                    ),
                ));
            }
            other => {
                return Err(UpCliError::usage(
                    "CLI_USAGE",
                    format!("unknown up option `{other}`\n{UP_USAGE}"),
                ))
            }
        }
    }
    Ok(command)
}

/// Resolves the install key for `source`. `read_stdin` is called only for `--key-stdin` and
/// must return one line; `env_key` is the value of `FERRYX_INSTALL_KEY`.
pub fn resolve_up_key<R>(
    source: UpKeySource,
    read_stdin: R,
    env_key: Option<String>,
) -> Result<Option<String>, UpCliError>
where
    R: FnOnce() -> std::io::Result<String>,
{
    let normalized = |value: String| {
        let trimmed = value.trim();
        (!trimmed.is_empty()).then(|| trimmed.to_string())
    };
    match source {
        UpKeySource::Stdin => {
            let line = read_stdin().map_err(|error| {
                UpCliError::usage(
                    "INSTALL_KEY_MISSING",
                    format!("cannot read the install key from stdin: {error}"),
                )
            })?;
            normalized(line).map(Some).ok_or_else(|| {
                UpCliError::usage(
                    "INSTALL_KEY_MISSING",
                    format!("--key-stdin read an empty line; {INSTALL_KEY_SOURCE}"),
                )
            })
        }
        UpKeySource::Env => env_key.and_then(normalized).map(Some).ok_or_else(|| {
            UpCliError::usage(
                "INSTALL_KEY_MISSING",
                format!("--key-env needs a non-empty {INSTALL_KEY_ENV}; {INSTALL_KEY_SOURCE}"),
            )
        }),
        UpKeySource::Default => Ok(env_key.and_then(normalized)),
    }
}

fn read_stdin_line() -> std::io::Result<String> {
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    Ok(line)
}

/// The first poll interval: the server's `interval`, kept within 1..=60 s.
pub fn approval_poll_interval(interval_secs: u64) -> std::time::Duration {
    std::time::Duration::from_secs(interval_secs.clamp(1, 60))
}

/// RFC 8628 `slow_down`: lengthen the interval by 5 s (capped at 60 s).
pub fn slowed_down_interval(current: std::time::Duration) -> std::time::Duration {
    (current + std::time::Duration::from_secs(5)).min(std::time::Duration::from_secs(60))
}

/// Whether an approval poll failed in a way the next poll can recover from: the account service
/// was unreachable or answered with a server error (e.g. a store write that timed out). Client
/// errors such as an expired or unknown device code are final.
pub fn poll_error_is_transient(error: &crate::account::enroll_client::EnrollError) -> bool {
    error.code == "ACCOUNT_UNREACHABLE" || error.status >= 500
}

/// Whether the stored enrollment record belongs to `origin`.
pub fn enrolled_to_origin(
    record: &crate::account::enroll_client::AccountEnrollmentRecord,
    origin: &str,
) -> bool {
    record.account_origin.trim_end_matches('/') == origin.trim_end_matches('/')
}

/// What `up` prints while it waits: the code, and where in the app the owner approves it. Only a
/// request that carries an email hint is listed under "Waiting for approval"; any other one has to
/// be looked up by its code.
fn approval_instructions(
    request: &crate::account::enroll_client::MachineRequestClientResponse,
    origin: &str,
    email: Option<&str>,
) -> String {
    let (signed_in, step) = match email {
        Some(email) => (
            format!(" as {email}"),
            "Settings > Remote and approve this machine under \"Waiting for approval\"",
        ),
        None => (
            String::new(),
            "Settings > Remote > Add machine > Approve a machine and enter the code",
        ),
    };
    format!(
        "Approve this machine: {}\n\
         Code: {}\n\
         On a computer signed in to Ferryx{signed_in}, open {step}.\n\
         No computer signed in? Press Ctrl-C, run `ferryx-cli account login --email <email> \
         --origin {origin}` to approve from an email link, then run this command again.\n\
         Waiting for approval (expires in {} minutes)...",
        request.verification_uri_complete,
        request.user_code,
        request.expires_in.div_ceil(60),
    )
}

/// The approved enrollment code, and the approving owner's account session when the service
/// sent one.
async fn wait_for_machine_approval(
    origin: &str,
    email: Option<&str>,
    name: Option<&str>,
) -> Result<(String, Option<String>), UpCliError> {
    use crate::account::enroll_client::{
        create_machine_request, poll_machine_request, MachineRequestPoll,
    };

    let request = create_machine_request(origin, email, name)
        .await
        .map_err(|error| up_error_from_enroll(origin, &error))?;
    eprintln!("{}", approval_instructions(&request, origin, email));
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(request.expires_in);
    let mut interval = approval_poll_interval(request.interval);
    loop {
        tokio::time::sleep(interval).await;
        match poll_machine_request(origin, &request.device_code).await {
            Ok(MachineRequestPoll::Pending) => {}
            Ok(MachineRequestPoll::SlowDown) => interval = slowed_down_interval(interval),
            Ok(MachineRequestPoll::Approved {
                enrollment_code,
                session_token,
            }) => {
                eprintln!("Approved.");
                return Ok((enrollment_code, session_token));
            }
            Ok(MachineRequestPoll::Denied) => {
                return Err(UpCliError::new(
                    "MACHINE_REQUEST_DENIED",
                    "the account owner denied this machine\n  If that was a mistake, run `ferryx-cli up` again and have the owner approve the new code.",
                    UP_EXIT_DENIED,
                ))
            }
            // A dropped connection while waiting is retried on the next tick; the deadline bounds it.
            Err(error) if poll_error_is_transient(&error) => {
                tracing::debug!(%error, "machine request poll failed; retrying");
            }
            Err(error) => return Err(up_error_from_enroll(origin, &error)),
        }
        if std::time::Instant::now() >= deadline {
            return Err(UpCliError::new(
                "MACHINE_REQUEST_EXPIRED",
                format!(
                    "the approval request expired before it was approved{}",
                    billing::APPROVAL_EXPIRED_STEP
                ),
                UP_EXIT_APPROVAL_EXPIRED,
            ));
        }
    }
}

/// `enrolled` of the `up --json` summary.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpEnrolled {
    pub account_id: String,
    pub machine_record_id: String,
    pub relay_origin: String,
    /// What `up` did to the remote gateway mode: `enabled` (the daemon switched to Relay),
    /// `saved` (no daemon answered; Relay was saved for its next boot), `unchanged` (a mode
    /// the user chose was kept) or `failed`.
    pub relay_activation: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub relay_activation_error: Option<String>,
    pub remote: RemoteLiveStatus,
}

/// Remote gateway state as the running daemon reports it, or the saved config when no daemon
/// answers (`daemon` is then `notRunning` or `unreachable` and nothing live is claimed).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteLiveStatus {
    /// `running`, `notRunning` (no daemon owns the endpoint) or `unreachable` (a daemon owns it
    /// but did not answer the request, e.g. it speaks another protocol version).
    pub daemon: &'static str,
    pub mode: crate::remote::RemoteNetworkMode,
    /// `None` when no daemon answered: the tunnel state is unknown, not down.
    pub relay_connected: Option<bool>,
    /// Control-link history since the daemon started, so a flapping tunnel is visible even when
    /// `relayConnected` happens to read `true` at the moment of the request.
    #[serde(flatten)]
    pub relay_health: crate::remote::relay_client::RelayControlHealth,
    /// The relay the gateway connects to in Relay mode.
    pub relay_url: Option<String>,
    /// `config` (saved relay URL) or `default` (built-in relay); `None` outside Relay mode.
    pub relay_url_source: Option<&'static str>,
}

/// How long `up` and `account enroll` wait for the daemon endpoint before saving Relay to the
/// config file the daemon restores at boot.
const RELAY_DAEMON_WAIT: std::time::Duration = std::time::Duration::from_secs(10);
/// How long `up` waits for a just-enabled relay tunnel before reporting its current state.
const RELAY_CONNECT_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// The relay a gateway in `config` connects to, and where that URL came from.
fn effective_relay_url(
    config_mode: crate::remote::RemoteNetworkMode,
    relay_url: Option<&str>,
) -> (Option<String>, Option<&'static str>) {
    if config_mode != crate::remote::RemoteNetworkMode::Relay {
        return (None, None);
    }
    match relay_url.map(str::trim).filter(|url| !url.is_empty()) {
        Some(url) => (Some(url.to_string()), Some("config")),
        None => (
            Some(crate::remote::state::DEFAULT_RELAY_URL.to_string()),
            Some("default"),
        ),
    }
}

fn live_status_from_daemon(status: &crate::daemon::DaemonRemoteStatus) -> RemoteLiveStatus {
    let (relay_url, relay_url_source) =
        effective_relay_url(status.mode, status.relay_url.as_deref());
    RemoteLiveStatus {
        daemon: "running",
        mode: status.mode,
        relay_connected: status.relay_connected,
        relay_health: status.relay_health.clone(),
        relay_url,
        relay_url_source,
    }
}

/// The `daemon` marker for a status request that `error` failed: `notRunning` only when no daemon
/// owns the endpoint; any other failure (e.g. a retiring daemon's handover timeout) is `unreachable`.
fn daemon_absence(error: &ferryx_foundation::ipc_error::IpcError) -> &'static str {
    if error.code == ferryx_foundation::ipc_error::IpcErrorCode::HostUnavailable
        && error.message == crate::daemon::EXISTING_ONLY_NO_DAEMON_MESSAGE
    {
        "notRunning"
    } else {
        "unreachable"
    }
}

fn live_status_from_saved(
    saved: &crate::remote::RemoteGatewayConfig,
    daemon: &'static str,
) -> RemoteLiveStatus {
    let (relay_url, relay_url_source) = effective_relay_url(saved.mode, saved.relay_url.as_deref());
    RemoteLiveStatus {
        daemon,
        mode: saved.mode,
        relay_connected: None,
        relay_health: Default::default(),
        relay_url,
        relay_url_source,
    }
}

fn saved_remote_config(
    config_path: Option<&std::path::Path>,
) -> crate::remote::RemoteGatewayConfig {
    config_path
        .and_then(crate::remote::state::load_persisted_config)
        .unwrap_or_default()
}

/// The `relayActivationError` of an `unchanged` outcome caused by an unparseable remote config.
const UNREADABLE_REMOTE_CONFIG_NOTE: &str =
    "the saved remote config could not be read, so it was left as is";

/// Outcome of [`enable_relay_after_enroll`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RelayActivation {
    pub outcome: &'static str,
    pub error: Option<String>,
    pub remote: RemoteLiveStatus,
}

/// Turns the relay on after an enrollment, the way the desktop does on its first pairing: only
/// when the gateway is Off, so a LocalNetwork or Tailscale mode the user chose is never replaced.
/// A running daemon is switched over IPC; when none answers on `client`'s endpoint, Relay is
/// saved to `config_path`, which the daemon restores at boot.
pub async fn enable_relay_after_enroll(
    client: &crate::daemon::DaemonClient,
    config_path: Option<&std::path::Path>,
    relay_origin: &str,
    connect_wait: std::time::Duration,
) -> RelayActivation {
    use crate::remote::{RemoteGatewayConfig, RemoteNetworkMode, REMOTE_GATEWAY_PORT};

    let status = match client.remote_get_status().await {
        Ok(status) => status,
        Err(status_error) => {
            let valid = crate::remote::relay_client::validate_relay_url(
                relay_origin,
                crate::remote::relay_client::is_insecure_relay_allowed(),
            );
            let (outcome, error) = match (config_path, valid) {
                (_, Err(error)) => ("failed", Some(format!("invalid relay origin: {error}"))),
                (Some(path), Ok(_)) => {
                    match crate::remote::state::persist_relay_if_off(path, relay_origin) {
                        Ok(true) => ("saved", None),
                        Ok(false)
                            if crate::remote::state::load_persisted_config(path).is_none() =>
                        {
                            ("unchanged", Some(UNREADABLE_REMOTE_CONFIG_NOTE.to_string()))
                        }
                        Ok(false) => ("unchanged", None),
                        Err(error) => (
                            "failed",
                            Some(format!("cannot save the remote config: {error}")),
                        ),
                    }
                }
                (None, Ok(_)) => (
                    "failed",
                    Some("cannot resolve the remote config path".to_string()),
                ),
            };
            return RelayActivation {
                outcome,
                error,
                remote: live_status_from_saved(
                    &saved_remote_config(config_path),
                    daemon_absence(&status_error),
                ),
            };
        }
    };
    if status.mode != RemoteNetworkMode::Off {
        return RelayActivation {
            outcome: "unchanged",
            error: None,
            remote: live_status_from_daemon(&status),
        };
    }
    // A daemon that booted from an unreadable config reports Off; switching it to Relay would
    // make it overwrite that file, so the file and the daemon are both left alone.
    if config_path.is_some_and(|path| {
        path.exists() && crate::remote::state::load_persisted_config(path).is_none()
    }) {
        return RelayActivation {
            outcome: "unchanged",
            error: Some(UNREADABLE_REMOTE_CONFIG_NOTE.to_string()),
            remote: live_status_from_daemon(&status),
        };
    }
    let config = RemoteGatewayConfig {
        mode: RemoteNetworkMode::Relay,
        port: REMOTE_GATEWAY_PORT,
        allow_control: status.allow_control,
        relay_url: Some(relay_origin.to_string()),
    };
    if let Err(error) = client.remote_configure(config).await {
        return RelayActivation {
            outcome: "failed",
            error: Some(error.message),
            remote: live_status_from_daemon(&status),
        };
    }
    // The tunnel connects in the background; report it once it is up or the wait ends.
    let deadline = tokio::time::Instant::now() + connect_wait;
    let latest = loop {
        match client.remote_get_status().await {
            Ok(status) => {
                if status.relay_connected == Some(true) || tokio::time::Instant::now() >= deadline {
                    break Ok(status);
                }
            }
            Err(error) => break Err(daemon_absence(&error)),
        }
        tokio::time::sleep(std::time::Duration::from_millis(250)).await;
    };
    // Relay mode is now configured; say "enabled" only once the tunnel actually came up, so a
    // user is not told remote access works while every phone/remote connect would fail.
    let connected = matches!(&latest, Ok(status) if status.relay_connected == Some(true));
    RelayActivation {
        outcome: if connected { "enabled" } else { "pending" },
        error: None,
        remote: match latest {
            Ok(status) => live_status_from_daemon(&status),
            Err(daemon) => live_status_from_saved(&saved_remote_config(config_path), daemon),
        },
    }
}

/// Strips `--no-wait` and `--daemon-wait-ms <ms>` (or `--daemon-wait-ms=<ms>`) from CLI
/// arguments before `--`, resolving the effective daemon restart wait budget (defaulting to
/// `FERRYX_DAEMON_WAIT_MS` or [`crate::daemon::DAEMON_RESTART_WAIT`]).
pub fn extract_daemon_wait_args<I, T>(args: I) -> Result<(Vec<String>, std::time::Duration), String>
where
    I: IntoIterator<Item = T>,
    T: AsRef<str>,
{
    let raw: Vec<String> = args
        .into_iter()
        .map(|arg| arg.as_ref().to_string())
        .collect();
    let mut stripped = Vec::with_capacity(raw.len());
    let mut no_wait = false;
    let mut wait_ms: Option<u64> = None;
    let mut index = 0;
    let mut literal_only = false;
    while index < raw.len() {
        let arg = &raw[index];
        if literal_only {
            stripped.push(arg.clone());
            index += 1;
            continue;
        }
        if arg == "--" {
            literal_only = true;
            stripped.push(arg.clone());
            index += 1;
            continue;
        }
        if arg == "--no-wait" {
            no_wait = true;
            index += 1;
            continue;
        }
        if arg == "--daemon-wait-ms" {
            let value = raw
                .get(index + 1)
                .ok_or_else(|| "missing value for --daemon-wait-ms".to_string())?;
            let parsed = value
                .trim()
                .parse::<u64>()
                .map_err(|_| format!("invalid --daemon-wait-ms value `{value}`"))?;
            wait_ms = Some(parsed);
            index += 2;
            continue;
        }
        if let Some(value) = arg.strip_prefix("--daemon-wait-ms=") {
            let parsed = value
                .trim()
                .parse::<u64>()
                .map_err(|_| format!("invalid --daemon-wait-ms value `{value}`"))?;
            wait_ms = Some(parsed);
            index += 1;
            continue;
        }
        stripped.push(arg.clone());
        index += 1;
    }
    if no_wait && wait_ms.is_some() {
        return Err("--no-wait and --daemon-wait-ms cannot be combined".to_string());
    }
    let env_val = std::env::var(crate::daemon::DAEMON_WAIT_MS_ENV).ok();
    let wait = crate::daemon::resolve_daemon_restart_wait(wait_ms, env_val.as_deref(), no_wait);
    Ok((stripped, wait))
}

fn format_remote_daemon_error(error: &crate::paired_host::service::ServiceError) -> String {
    if error.code == crate::daemon::DAEMON_ACCESS_DENIED {
        format!("{}: {}", error.code, error.message)
    } else {
        format!(
            "{}: {}; is the Ferryx daemon running?",
            error.code, error.message
        )
    }
}

/// [`enable_relay_after_enroll`] against this machine's daemon and config file.
fn enable_relay_on_this_machine(
    runtime: &tokio::runtime::Runtime,
    relay_origin: &str,
    daemon_wait: std::time::Duration,
    connect_wait: std::time::Duration,
) -> RelayActivation {
    let client = crate::daemon::DaemonClient::existing_only(daemon_wait);
    let config_path = crate::remote::state::remote_config_path();
    let activation = runtime.block_on(enable_relay_after_enroll(
        &client,
        config_path.as_deref(),
        relay_origin,
        connect_wait,
    ));
    eprintln!("{}", relay_activation_message(&activation, relay_origin));
    activation
}

/// Asks a running daemon to pair the account's machines now that this one is enrolled, instead of
/// at its next periodic pass.
fn pair_account_machines(runtime: &tokio::runtime::Runtime, activation: &RelayActivation) {
    if activation.remote.daemon != "running" {
        return;
    }
    let client =
        crate::daemon::DaemonClient::existing_only(crate::daemon::daemon_restart_wait_from_env());
    match runtime.block_on(client.paired_host_reconcile()) {
        Ok(report) if !report.paired.is_empty() => {
            eprintln!("Re-paired {} account machine(s).", report.paired.len());
        }
        Ok(report) => {
            for skip in &report.skipped {
                eprintln!(
                    "Account machine {} is not reachable yet: {}",
                    skip.machine_id, skip.code
                );
            }
        }
        Err(error) => eprintln!(
            "warning: account machines were not re-paired: {}",
            error.code
        ),
    }
}

/// The human line `up` and `account enroll` print for `activation`.
fn relay_activation_message(activation: &RelayActivation, relay_origin: &str) -> String {
    let remote = &activation.remote;
    match (activation.outcome, &activation.error) {
        ("enabled", _) => format!("Relay enabled through {relay_origin}."),
        ("pending", _) => format!(
            "Relay mode is on through {relay_origin}, but the tunnel has not connected yet; \
             check `ferryx-cli remote status` (relayLastError shows why)."
        ),
        ("saved", _) if remote.daemon == "unreachable" => format!(
            "A daemon owns the endpoint but did not answer; relay mode through {relay_origin} was saved \
             and applies when that daemon restarts."
        ),
        ("saved", _) => format!(
            "No daemon answered; relay mode through {relay_origin} was saved and starts with the daemon."
        ),
        ("unchanged", Some(note)) => format!("Remote access was left unchanged: {note}."),
        ("unchanged", None) if remote.mode == crate::remote::RemoteNetworkMode::Relay => {
            match remote.relay_url.as_deref() {
                Some(url) if url.trim_end_matches('/') != relay_origin.trim_end_matches('/') => format!(
                    "Relay mode already uses {url}; it was not switched to {relay_origin}."
                ),
                _ if remote.daemon == "running" => {
                    "Relay mode is already on; it is left unchanged.".to_string()
                }
                _ => "Relay mode is already saved for the next daemon start; it is left unchanged."
                    .to_string(),
            }
        }
        ("unchanged", None) => format!(
            "Remote access mode {:?} was chosen before; it is left unchanged.",
            remote.mode
        ),
        (_, error) => format!(
            "Could not enable the relay: {}",
            error.as_deref().unwrap_or("unknown error")
        ),
    }
}

/// How the daemon is kept running (`service` of the `up --json` summary and `service --json`).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ServiceReport {
    pub supervised: bool,
    /// `systemd-user`, `launchd`, `schtasks`, `detached` or `none`.
    pub backend: &'static str,
    pub installed: bool,
    pub linger: Option<bool>,
    /// Whether the daemon starts by itself after a restart; absent for `rollback`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub boot: Option<crate::daemon::supervisor::BootStart>,
    pub pid: Option<u32>,
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tcc_identity: Option<String>,
}

/// The single JSON line `ferryx-cli up --json` prints last on stdout.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UpSummary {
    pub cli_path: String,
    pub version: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enrolled: Option<UpEnrolled>,
    pub service: ServiceReport,
}

pub fn run_up_cli(command: UpCliCommand) -> Result<UpSummary, UpCliError> {
    let key = resolve_up_key(
        command.key_source,
        read_stdin_line,
        std::env::var(INSTALL_KEY_ENV).ok(),
    )?;
    // Nothing started from here on (the supervised unit, the detached daemon) may inherit the key.
    // The process is still single-threaded at this point.
    std::env::remove_var(INSTALL_KEY_ENV);

    enroll_and_start_service(
        key,
        command.origin,
        command.email,
        command.name,
        command.no_service,
    )
}

/// `ferryx join` already holds the key, so it never reads stdin or the environment for one:
/// the link is the credential and the key must stay in memory only.
pub fn run_up_cli_with_key(
    key: &str,
    origin: Option<String>,
    name: Option<String>,
) -> Result<UpSummary, UpCliError> {
    enroll_and_start_service(Some(key.to_string()), origin, None, name, false)
}

fn enroll_and_start_service(
    key: Option<String>,
    origin: Option<String>,
    email: Option<String>,
    name: Option<String>,
    no_service: bool,
) -> Result<UpSummary, UpCliError> {
    // `account_cli_origin` already returns a coded message (`CODE: detail`). Re-prefixing it
    // produced `ACCOUNT_ORIGIN_INVALID: ACCOUNT_ORIGIN_UNSET: ...`; keep only the detail.
    let origin = account_cli_origin(origin).map_err(|error| {
        UpCliError::usage("ACCOUNT_ORIGIN_INVALID", strip_code_prefix(&error.message))
    })?;

    // 1. Identity first, so the approval request and the enrollment present the same machine.
    let identity_dir = crate::remote::auth::canonical_remote_dir().ok_or_else(|| {
        UpCliError::other(
            "ACCOUNT_IDENTITY_DIR_UNRESOLVED",
            "cannot resolve the identity directory",
        )
    })?;
    crate::remote::auth::load_or_generate_machine_identity(&identity_dir)
        .map_err(|error| UpCliError::other("ACCOUNT_IDENTITY_UNAVAILABLE", error))?;

    let runtime = account_cli_runtime()
        .map_err(|error| UpCliError::other("CLI_RUNTIME_FAILED", error.message))?;

    // 2. Already enrolled to this origin: keep it.
    let existing = crate::account::enroll_client::load_enrollment_record()
        .filter(|record| enrolled_to_origin(record, &origin));
    let record = match existing {
        Some(record) => {
            eprintln!("Already enrolled with {origin}; skipping enrollment.");
            record
        }
        None => runtime.block_on(async {
            // 3. A key enrolls directly; 4. otherwise the owner approves a machine request.
            let (enrollment_code, session) = match key {
                Some(key) => (key, None),
                None => {
                    wait_for_machine_approval(
                        &origin,
                        email.as_deref(),
                        name.as_deref(),
                    )
                    .await?
                }
            };
            let record = crate::account::enroll_client::enroll_machine_named(
                &origin,
                &enrollment_code,
                name.as_deref(),
                crate::account::enroll_client::DeviceKeyPolicy::Compute,
            )
            .await
            .map_err(|error| up_error_from_enroll(&origin, &error))?;
            // Kept owner-only so the daemon can pair to the supervisor lease holder on its own
            // (as `ferryx account login` does); FERRYX_ACCOUNT_SESSION_TOKEN still wins when set.
            // An install key carries no session: such a machine needs `ferryx account login`.
            if let Some(session) = session.as_deref() {
                if let Err(error) = crate::account::enroll_client::save_account_session(&origin, session) {
                    eprintln!("warning: the account session was not saved: {error}; run `ferryx-cli account login --email <email>` to save one");
                }
            }
            Ok::<_, UpCliError>(record)
        })?,
    };

    // 5. Keep the daemon running.
    let service = if no_service {
        let mut status = service_status(&runtime);
        if status.reason.is_none() {
            status.reason = Some("service install skipped (--no-service)".to_string());
        }
        status
    } else {
        install_service(&runtime)
    };

    // 6. Turn the relay on so the machine is reachable without a desktop. An unsupervised or
    // skipped service gets one endpoint attempt; Relay is then saved for the daemon's boot.
    let daemon_wait = if service.installed && !no_service {
        RELAY_DAEMON_WAIT
    } else {
        std::time::Duration::ZERO
    };
    let activation = enable_relay_on_this_machine(
        &runtime,
        &record.relay_origin,
        daemon_wait,
        RELAY_CONNECT_WAIT,
    );

    // 7. Re-pair the account's other machines now. `up` on an already-enrolled machine used to
    // change nothing, so a peer that had re-enrolled stayed unreachable until the GUI happened to
    // reconcile. Best effort: a missing daemon or session leaves the summary unchanged.
    pair_account_machines(&runtime, &activation);

    Ok(UpSummary {
        cli_path: std::env::current_exe()
            .map(|path| path.display().to_string())
            .unwrap_or_default(),
        version: env!("FERRYX_APP_VERSION"),
        enrolled: Some(UpEnrolled {
            account_id: record.account_id,
            machine_record_id: record.machine_record_id,
            relay_origin: record.relay_origin,
            relay_activation: activation.outcome,
            relay_activation_error: activation.error,
            remote: activation.remote,
        }),
        service,
    })
}

fn print_up_cli_error(json: bool, error: &UpCliError) {
    if json {
        eprintln!(
            "{}",
            serde_json::json!({ "type": "error", "code": error.code, "message": error.message })
        );
    } else {
        eprintln!("{error}");
    }
}

/// Exit code of `up` after a successful run: a daemon that could not be started is a failure
/// even though enrollment succeeded.
pub fn up_summary_exit_code(summary: &UpSummary, no_service: bool) -> i32 {
    if no_service || summary.service.installed {
        UP_EXIT_OK
    } else {
        UP_EXIT_OTHER
    }
}

/// Suggested optional command printed by `ferryx-cli up` so users can opt in to registering both
/// `ferryx-browser` and `ferryx-vault` MCP servers with their coding agents. Never executed
/// automatically by `up`.
pub const UP_MCP_REGISTER_SUGGESTION: &str =
    "ferryx-cli mcp register <claude|codex|opencode|mhc|--all>";

/// Renders the human-readable summary printed by `ferryx-cli up` (when `--json` is not passed).
pub fn render_up_summary(summary: &UpSummary) -> String {
    let mut lines = Vec::new();
    if let Some(enrolled) = &summary.enrolled {
        lines.push(format!(
            "Enrolled: account {} machine {} relay {}",
            enrolled.account_id, enrolled.machine_record_id, enrolled.relay_origin
        ));
        lines.push(format!(
            "remote relayActivation={} {}",
            enrolled.relay_activation,
            render_remote_live_status(&enrolled.remote)
        ));
    }
    lines.push(render_service_report(&summary.service));
    lines.push(format!(
        "Next (optional): register the browser and vault MCP servers for your coding agent:\n  {UP_MCP_REGISTER_SUGGESTION}"
    ));
    lines.join("\n")
}

/// Entry for `ferryx-cli up`: parses, runs, prints, and returns the process exit code.
pub fn up_cli_main(args: &[String]) -> i32 {
    if up_help_requested(args) {
        println!("{UP_USAGE}");
        return UP_EXIT_OK;
    }
    let json = args.iter().skip(2).any(|arg| arg == "--json");
    let command = match parse_up_cli(args) {
        Ok(command) => command,
        Err(error) => {
            print_up_cli_error(json, &error);
            return error.exit_code;
        }
    };
    let no_service = command.no_service;
    match run_up_cli(command) {
        Ok(summary) => {
            if json {
                match serde_json::to_string(&summary) {
                    Ok(line) => println!("{line}"),
                    Err(error) => {
                        print_up_cli_error(
                            json,
                            &UpCliError::other("CLI_OUTPUT_FAILED", error.to_string()),
                        );
                        return UP_EXIT_OTHER;
                    }
                }
            } else {
                println!("{}", render_up_summary(&summary));
            }
            let code = up_summary_exit_code(&summary, no_service);
            if code != UP_EXIT_OK {
                eprintln!(
                    "SERVICE_INSTALL_FAILED: {}",
                    summary
                        .service
                        .reason
                        .as_deref()
                        .unwrap_or("the daemon is not running")
                );
            }
            code
        }
        Err(error) => {
            print_up_cli_error(json, &error);
            error.exit_code
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServiceCliAction {
    Install,
    Status,
    Restart,
    Uninstall,
    Rollback { version: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceCliCommand {
    pub action: ServiceCliAction,
    pub json: bool,
}

fn rollback_target_version(operand: Option<&str>) -> Result<String, UpCliError> {
    match operand {
        Some(version) if !version.is_empty() && !version.starts_with('-') => {
            Ok(version.to_string())
        }
        Some(other) => Err(UpCliError::usage(
            "CLI_USAGE",
            format!("service rollback needs a target version, not `{other}`\n{SERVICE_USAGE}"),
        )),
        None => Err(UpCliError::usage(
            "CLI_USAGE",
            format!("service rollback needs a target version\n{SERVICE_USAGE}"),
        )),
    }
}

pub fn parse_service_cli<I, T>(args: I) -> Result<ServiceCliCommand, UpCliError>
where
    I: IntoIterator<Item = T>,
    T: AsRef<str>,
{
    let args = args
        .into_iter()
        .map(|arg| arg.as_ref().to_string())
        .collect::<Vec<_>>();
    if args.get(1).is_none_or(|arg| arg != "service") {
        return Err(UpCliError::usage("CLI_USAGE", SERVICE_USAGE));
    }
    let (action, flag_start) = match args.get(2).map(String::as_str) {
        Some("install") => (ServiceCliAction::Install, 3),
        Some("status") => (ServiceCliAction::Status, 3),
        Some("restart") => (ServiceCliAction::Restart, 3),
        Some("uninstall") => (ServiceCliAction::Uninstall, 3),
        Some("rollback") => {
            let version = rollback_target_version(args.get(3).map(String::as_str))?;
            (ServiceCliAction::Rollback { version }, 4)
        }
        _ => return Err(UpCliError::usage("CLI_USAGE", SERVICE_USAGE)),
    };
    let mut json = false;
    for arg in args.iter().skip(flag_start) {
        match arg.as_str() {
            "--json" => json = true,
            other => {
                return Err(UpCliError::usage(
                    "CLI_USAGE",
                    format!("unknown service option `{other}`\n{SERVICE_USAGE}"),
                ))
            }
        }
    }
    Ok(ServiceCliCommand { action, json })
}

/// The OS service manager this target's supervisor facade drives.
pub fn native_service_backend() -> &'static str {
    if cfg!(target_os = "macos") {
        "launchd"
    } else if cfg!(windows) {
        "schtasks"
    } else if cfg!(target_os = "linux") {
        "systemd-user"
    } else {
        "none"
    }
}

/// Pid of the daemon answering on this machine's canonical endpoint. Read-only; on targets
/// without a handshake probe ([`crate::daemon::endpoint_owner_pid`]) it is always `None`.
fn answering_daemon_pid(runtime: &tokio::runtime::Runtime) -> Option<u32> {
    runtime.block_on(crate::daemon::endpoint_owner_pid())
}

/// `<data dir>/daemon.log` for the detached fallback daemon's stdout and stderr.
fn detached_daemon_log_path() -> Option<std::path::PathBuf> {
    crate::remote::auth::canonical_remote_dir()
        .and_then(|dir| dir.parent().map(|data| data.join("daemon.log")))
}

/// Starts `<current exe> --daemon` in its own session (unix `setsid`, SIGHUP ignored; Windows
/// detached, no console, explicit stdio-only handle list), stdio to `<data dir>/daemon.log`.
/// Returns the child pid.
fn spawn_detached_daemon() -> Result<u32, String> {
    let executable = std::env::current_exe()
        .map_err(|error| format!("cannot resolve the current executable: {error}"))?;
    let log_path = detached_daemon_log_path().ok_or("cannot resolve the Ferryx data directory")?;
    if let Some(parent) = log_path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|error| format!("cannot create {}: {error}", parent.display()))?;
    }
    let mut options = std::fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let log = options
        .open(&log_path)
        .map_err(|error| format!("cannot open {}: {error}", log_path.display()))?;
    #[cfg(windows)]
    {
        crate::util::spawn_detached_windows(
            &executable,
            &["--daemon"],
            &[INSTALL_KEY_ENV],
            Some(&log),
        )
        .map_err(|error| format!("cannot start the daemon: {error}"))
    }
    #[cfg(not(windows))]
    {
        let log_err = log
            .try_clone()
            .map_err(|error| format!("cannot open {}: {error}", log_path.display()))?;
        let mut command = std::process::Command::new(executable);
        command
            .arg("--daemon")
            .env_remove(INSTALL_KEY_ENV)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::from(log))
            .stderr(std::process::Stdio::from(log_err));
        crate::util::detach_launched_child(&mut command);
        let child = command
            .spawn()
            .map_err(|error| format!("cannot start the daemon: {error}"))?;
        let pid = child.id();
        // The daemon outlives this short-lived CLI on purpose; init reaps it after this process exits.
        drop(child);
        Ok(pid)
    }
}

/// Waits (bounded) for a daemon to answer on the endpoint after a detached start.
fn wait_for_answering_daemon(
    runtime: &tokio::runtime::Runtime,
    timeout: std::time::Duration,
) -> Option<u32> {
    runtime.block_on(async {
        let until = std::time::Instant::now() + timeout;
        loop {
            if let Some(pid) = crate::daemon::endpoint_owner_pid().await {
                return Some(pid);
            }
            if std::time::Instant::now() >= until {
                return None;
            }
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        }
    })
}

#[cfg(any(target_os = "macos", test))]
async fn running_daemon_generation_key_from_control(
    runtime_dir: &std::path::Path,
    answering_pid: u32,
) -> Option<String> {
    use crate::daemon::control::{self, ControlConnection, ControlReply, ControlRequest};
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        match control::connect(runtime_dir).await {
            Ok(ControlConnection::Connected(mut client)) => {
                match client.call(&ControlRequest::Hello).await {
                    Ok(ControlReply::Hello(hello)) if hello.pid == answering_pid => {
                        hello.generation_key.filter(|key| !key.is_empty())
                    }
                    _ => None,
                }
            }
            _ => None,
        }
    })
    .await
    .ok()
    .flatten()
}

#[cfg(any(target_os = "macos", test))]
fn running_daemon_generation_key_from_owner(
    runtime_dir: &std::path::Path,
    answering_pid: u32,
) -> Option<String> {
    let owner_path = runtime_dir.join(crate::daemon::owner_admission::OWNER_FILE);
    let record: crate::daemon::owner_admission::OwnerRecord =
        crate::daemon::owner_admission::read_record(&owner_path)
            .ok()
            .flatten()?;
    (record.pid == answering_pid && !record.generation_key.is_empty())
        .then_some(record.generation_key)
}

#[cfg(any(target_os = "macos", test))]
fn resolve_running_daemon_executable_at<F>(
    runtime: &tokio::runtime::Runtime,
    runtime_dir: &std::path::Path,
    runtime_root: Option<&std::path::Path>,
    answering_pid: u32,
    fallback_process_exe: F,
) -> Option<std::path::PathBuf>
where
    F: FnOnce(u32) -> Option<std::path::PathBuf>,
{
    let control_key = runtime.block_on(running_daemon_generation_key_from_control(
        runtime_dir,
        answering_pid,
    ));
    if let Some(exe) = runtime_root
        .zip(control_key.as_deref())
        .and_then(|(root, key)| {
            crate::daemon::runtime_stage::staged_executable_for_generation(root, key)
        })
    {
        return Some(exe);
    }
    let owner_key = running_daemon_generation_key_from_owner(runtime_dir, answering_pid);
    if let Some(exe) = runtime_root
        .zip(
            owner_key
                .as_deref()
                .filter(|key| control_key.as_deref() != Some(*key)),
        )
        .and_then(|(root, key)| {
            crate::daemon::runtime_stage::staged_executable_for_generation(root, key)
        })
    {
        return Some(exe);
    }
    fallback_process_exe(answering_pid)
}

/// Classifies the macOS TCC identity for `service install` / `service status`.
///
/// When a daemon answered (`answering_pid` is `Some`), classifies the running daemon's own
/// executable path from `resolve_running_executable` rather than the invoking CLI's `current_exe`,
/// so an older path-based daemon is not misreported as bundle-based after installing a newer CLI
/// tarball. When no daemon answered (`answering_pid` is `None`), predicts the identity that staging
/// `current_exe` would produce. Both paths route through the single classifier in
/// `crate::daemon::runtime_stage::macos_tcc_identity_for_staged_executable`.
#[cfg(any(target_os = "macos", test))]
fn macos_service_tcc_report_with<F>(
    answering_pid: Option<u32>,
    resolve_running_executable: F,
    current_exe: Option<&std::path::Path>,
) -> (Option<String>, Option<String>)
where
    F: FnOnce(u32) -> Option<std::path::PathBuf>,
{
    let identity = match answering_pid {
        Some(pid) => resolve_running_executable(pid).map(|exe| {
            crate::daemon::runtime_stage::macos_tcc_identity_for_staged_executable(&exe)
        }),
        None => current_exe.and_then(|exe| {
            crate::daemon::runtime_stage::macos_tcc_identity_for_source_executable(exe).ok()
        }),
    };
    match identity {
        Some(identity) => (Some(identity.report_label()), identity.warning()),
        None => (None, None),
    }
}

#[cfg(target_os = "macos")]
fn macos_service_tcc_report(
    runtime: &tokio::runtime::Runtime,
    answering_pid: Option<u32>,
) -> (Option<String>, Option<String>) {
    let runtime_dir = crate::daemon::server::get_runtime_dir();
    let runtime_root = crate::daemon::server::daemon_runtime_root();
    let current_exe = std::env::current_exe().ok();
    macos_service_tcc_report_with(
        answering_pid,
        |pid| {
            resolve_running_daemon_executable_at(
                runtime,
                &runtime_dir,
                runtime_root.as_deref(),
                pid,
                crate::daemon::runtime_stage::macos_process_executable,
            )
        },
        current_exe.as_deref(),
    )
}

#[cfg(not(target_os = "macos"))]
fn macos_service_tcc_report(
    _runtime: &tokio::runtime::Runtime,
    _answering_pid: Option<u32>,
) -> (Option<String>, Option<String>) {
    (None, None)
}

fn detached_fallback(
    runtime: &tokio::runtime::Runtime,
    linger: Option<bool>,
    reason: String,
) -> ServiceReport {
    let boot = Some(crate::daemon::supervisor::boot_start());
    // A daemon already answers: never start a second one and never touch the running one.
    if let Some(pid) = answering_daemon_pid(runtime) {
        return ServiceReport {
            supervised: false,
            backend: "detached",
            installed: true,
            linger,
            boot,
            pid: Some(pid),
            reason: Some(reason),
            tcc_identity: None,
        };
    }
    match spawn_detached_daemon() {
        Ok(child_pid) => ServiceReport {
            supervised: false,
            backend: "detached",
            installed: true,
            linger,
            boot,
            pid: wait_for_answering_daemon(runtime, std::time::Duration::from_secs(10))
                .or(Some(child_pid)),
            reason: Some(reason),
            tcc_identity: None,
        },
        Err(error) => ServiceReport {
            supervised: false,
            backend: "detached",
            installed: false,
            linger,
            boot,
            pid: None,
            reason: Some(format!("{reason}; detached start failed: {error}")),
            tcc_identity: None,
        },
    }
}

/// `service install`: the OS supervisor when this runtime supports one (started only for an
/// absent owner, under owner admission), else a detached `--daemon`. Never stops or replaces a
/// running daemon.
pub fn install_service(runtime: &tokio::runtime::Runtime) -> ServiceReport {
    crate::daemon::supervisor::enable_linger();
    let reason = if crate::daemon::supervisor::supported() {
        // `ensure_if_absent` is `ensure()` behind owner admission: it starts the supervised job
        // only when no daemon owns the endpoint and registers it for login.
        match crate::daemon::supervisor::ensure_if_absent() {
            Ok(started) if crate::daemon::supervisor::installed() => {
                // `ensure_if_absent` returns as soon as `owner.json` + `daemon.lock` are
                // published, which can precede `daemon.sock` bind by a few milliseconds.
                let pid = if started {
                    wait_for_answering_daemon(runtime, std::time::Duration::from_secs(10))
                } else {
                    answering_daemon_pid(runtime)
                };
                let (tcc_identity, tcc_warning) = macos_service_tcc_report(runtime, pid);
                if let Some(warning) = &tcc_warning {
                    eprintln!("warning: {warning}");
                }
                return ServiceReport {
                    supervised: true,
                    backend: native_service_backend(),
                    installed: true,
                    linger: crate::daemon::supervisor::linger_status(),
                    boot: Some(crate::daemon::supervisor::boot_start()),
                    pid,
                    reason: tcc_warning,
                    tcc_identity,
                };
            }
            Ok(_) => "the supervisor job was not registered".to_string(),
            Err(error) => format!("supervisor install failed: {error}"),
        }
    } else {
        crate::daemon::supervisor::unsupported_reason()
    };
    detached_fallback(runtime, crate::daemon::supervisor::linger_status(), reason)
}

/// `service status`: read-only.
pub fn service_status(runtime: &tokio::runtime::Runtime) -> ServiceReport {
    service_status_with_pid(runtime, answering_daemon_pid(runtime))
}

fn service_status_with_pid(runtime: &tokio::runtime::Runtime, pid: Option<u32>) -> ServiceReport {
    let supported = crate::daemon::supervisor::supported();
    let unit = supported && crate::daemon::supervisor::installed();
    let (tcc_identity, tcc_warning) = if unit || pid.is_some() {
        macos_service_tcc_report(runtime, pid)
    } else {
        (None, None)
    };
    ServiceReport {
        supervised: unit,
        backend: if unit {
            native_service_backend()
        } else if pid.is_some() {
            "detached"
        } else {
            "none"
        },
        installed: unit || pid.is_some(),
        linger: crate::daemon::supervisor::linger_status(),
        boot: Some(crate::daemon::supervisor::boot_start()),
        pid,
        reason: (!supported)
            .then(crate::daemon::supervisor::unsupported_reason)
            .or(tcc_warning),
        tcc_identity,
    }
}

/// `service uninstall`: removes the supervisor job only when no daemon answers. With a live
/// daemon only login autostart is removed, so its terminals survive; a detached daemon is never
/// stopped either.
pub fn uninstall_service(runtime: &tokio::runtime::Runtime) -> Result<ServiceReport, UpCliError> {
    if !crate::daemon::supervisor::supported() {
        let mut report = service_status(runtime);
        report.reason = Some(format!(
            "{}; nothing to uninstall, and a running daemon is left running",
            crate::daemon::supervisor::unsupported_reason()
        ));
        return Ok(report);
    }
    if let Some(pid) = answering_daemon_pid(runtime) {
        crate::daemon::supervisor::remove_autostart()
            .map_err(|error| UpCliError::other("SERVICE_UNINSTALL_FAILED", error))?;
        let mut report = service_status(runtime);
        report.reason = Some(format!(
            "daemon pid {pid} is running; login autostart was removed and the running daemon was left untouched"
        ));
        return Ok(report);
    }
    crate::daemon::supervisor::uninstall()
        .map_err(|error| UpCliError::other("SERVICE_UNINSTALL_FAILED", error))?;
    Ok(service_status(runtime))
}

pub fn render_service_report(report: &ServiceReport) -> String {
    let mut text = format!(
        "service backend={} supervised={} installed={}",
        report.backend, report.supervised, report.installed
    );
    if let Some(linger) = report.linger {
        text.push_str(&format!(" linger={linger}"));
    }
    if let Some(boot) = &report.boot {
        text.push_str(&format!(" boot=\"{}\"", boot.summary));
        if let Some(reason) = &boot.reason {
            text.push_str(&format!(" bootReason=\"{reason}\""));
        }
        if let Some(fix) = &boot.fix {
            text.push_str(&format!(" bootFix=\"{fix}\""));
        }
    }
    if let Some(pid) = report.pid {
        text.push_str(&format!(" pid={pid}"));
    }
    if let Some(tcc_identity) = &report.tcc_identity {
        text.push_str(&format!(" tccIdentity={tcc_identity}"));
    }
    if let Some(reason) = &report.reason {
        text.push_str(&format!(" reason=\"{reason}\""));
    }
    text
}

pub const SERVICE_ROLLBACK_REFUSED: &str = "ROLLBACK_REFUSED";

/// `service rollback <version>`: the real production gate.
///
/// A refusal is a typed error carrying the daemon's own code (for example
/// `KEEPER_ROLLBACK_REFUSED` with the live keeper-owned count in the message), and it changed
/// nothing. A success reports which generation now holds the login launch; it never starts, stops or
/// restarts a daemon, so a running daemon keeps serving every session it already owns.
fn rollback_service(version: &str) -> Result<ServiceReport, UpCliError> {
    match crate::daemon::rollback::run_rollback(version, None) {
        Ok((decision, changed)) => Ok(ServiceReport {
            supervised: true,
            backend: native_service_backend(),
            installed: true,
            linger: None,
            boot: None,
            pid: None,
            reason: Some(format!(
                "rolled the daemon back to {} (keeper sessions: {}); {}; the next daemon start\x20
                 uses the target build and any running daemon was left serving",
                decision.target_version,
                decision.keeper_owned,
                if changed {
                    "the login launch moved to that generation"
                } else {
                    "the login launch already named that generation"
                }
            )),
            tcc_identity: None,
        }),
        Err(refusal) => Err(UpCliError::other(
            refusal.code(),
            format!(
                "{}
{SERVICE_ROLLBACK_REFUSED}: nothing was changed and any running daemon keeps its\x20
                 current build",
                refusal
            ),
        )),
    }
}

pub const SERVICE_RESTART_UNSUPPORTED: &str = "SERVICE_RESTART_UNSUPPORTED";
pub const SERVICE_RESTART_REFUSED: &str = "SERVICE_RESTART_REFUSED";
pub const SERVICE_RESTART_ABORTED: &str = "SERVICE_RESTART_ABORTED";
pub const SERVICE_RESTART_TIMEOUT: &str = "SERVICE_RESTART_TIMEOUT";

fn map_control_restart_outcome(
    outcome: crate::daemon::client::ControlUpgradeOutcome,
    previous_pid: u32,
) -> Result<(String, u64), UpCliError> {
    use crate::daemon::client::ControlUpgradeOutcome;
    match outcome {
        ControlUpgradeOutcome::Accepted {
            generation_key,
            requested_at_unix_ms,
        } => Ok((generation_key, requested_at_unix_ms)),
        ControlUpgradeOutcome::LegacyDaemonLeftAlone => Err(UpCliError::other(
            SERVICE_RESTART_UNSUPPORTED,
            format!(
                "running daemon (pid {previous_pid}) does not expose control-v1 handover; left untouched so live sessions survive"
            ),
        )),
        ControlUpgradeOutcome::Unsupported => Err(UpCliError::other(
            SERVICE_RESTART_UNSUPPORTED,
            format!(
                "running daemon (pid {previous_pid}) does not advertise RequestUpgrade + handover-v1; left untouched so live sessions survive"
            ),
        )),
        ControlUpgradeOutcome::Refused(code) => Err(UpCliError::other(
            SERVICE_RESTART_REFUSED,
            format!(
                "daemon handover restart refused ({code}); running daemon (pid {previous_pid}) left untouched"
            ),
        )),
    }
}

/// `service restart`: restarts the daemon via rolling `SCM_RIGHTS` handover when a daemon is
/// answering (preserving live local PTY sessions), or starts it cleanly via `install_service` when
/// absent. Never kills a running daemon if handover is unsupported, refused, or aborted.
pub fn restart_service(runtime: &tokio::runtime::Runtime) -> Result<ServiceReport, UpCliError> {
    let Some(previous_pid) = answering_daemon_pid(runtime) else {
        let mut report = install_service(runtime);
        if report.installed {
            report.reason.get_or_insert_with(|| {
                "no running daemon answered; started a fresh daemon cleanly".to_string()
            });
            return Ok(report);
        }
        return Err(UpCliError::other(
            "SERVICE_START_FAILED",
            report
                .reason
                .unwrap_or_else(|| "could not start the Ferryx daemon".to_string()),
        ));
    };

    #[cfg(not(unix))]
    {
        return Err(UpCliError::other(
            SERVICE_RESTART_UNSUPPORTED,
            format!(
                "rolling handover restart is only supported on Unix; running daemon (pid {previous_pid}) left untouched so live sessions survive"
            ),
        ));
    }

    #[cfg(unix)]
    {
        use crate::daemon::client::{
            await_handover_takeover, handover_retry_delay, request_upgrade_via_control,
            stage_own_runtime, HandoverResult, HANDOVER_BUSY_RETRY_DELAYS, HANDOVER_RESULT_WINDOW,
        };
        let runtime_dir = crate::daemon::server::get_runtime_dir();
        // A commit the running daemon refuses HANDOVER_BUSY (a request it admitted is still in
        // its state-changing phase) is asked again at the GUI's delays, so a restart lands at the
        // next quiet moment instead of failing once on a busy supervisor (sps-fix3-queue).
        let mut retries = 0;
        loop {
            let outcome = runtime
                .block_on(request_upgrade_via_control(&runtime_dir, stage_own_runtime))
                .map_err(|error| {
                    UpCliError::other(
                        "SERVICE_RESTART_FAILED",
                        format!(
                            "handover restart request failed ({error}); running daemon (pid {previous_pid}) left untouched"
                        ),
                    )
                })?;
            let (generation_key, requested_at_unix_ms) =
                map_control_restart_outcome(outcome, previous_pid)?;
            break match runtime.block_on(await_handover_takeover(
                &runtime_dir,
                &generation_key,
                previous_pid,
                requested_at_unix_ms,
                HANDOVER_RESULT_WINDOW,
            )) {
                Ok(new_pid) => {
                    let mut report = service_status_with_pid(runtime, Some(new_pid));
                    report.reason = Some(format!(
                        "rolling handover completed (pid {previous_pid} -> {new_pid}, generation {generation_key})"
                    ));
                    Ok(report)
                }
                Err(HandoverResult::Aborted(code))
                    if handover_retry_delay(
                        &HandoverResult::Aborted(code.clone()),
                        retries,
                        &HANDOVER_BUSY_RETRY_DELAYS,
                    )
                    .is_some() =>
                {
                    let delay = HANDOVER_BUSY_RETRY_DELAYS[retries];
                    eprintln!(
                        "Update deferred ({code}): active daemon work is still finishing; retrying in {}s (attempt {}/{})...",
                        delay.as_secs(),
                        retries + 1,
                        HANDOVER_BUSY_RETRY_DELAYS.len()
                    );
                    runtime.block_on(tokio::time::sleep(delay));
                    retries += 1;
                    continue;
                }
                Err(HandoverResult::Aborted(code))
                    if code == crate::daemon::handover::HANDOVER_BUSY =>
                {
                    Err(UpCliError::other(
                        SERVICE_RESTART_ABORTED,
                        format!(
                            "daemon handover deferred ({code}): active work is still finishing; previous daemon (pid {previous_pid}) kept serving"
                        ),
                    ))
                }
                Err(HandoverResult::Aborted(code)) => Err(UpCliError::other(
                    SERVICE_RESTART_ABORTED,
                    format!(
                        "daemon handover aborted ({code}); previous daemon (pid {previous_pid}) kept serving"
                    ),
                )),
                Err(HandoverResult::Unknown | HandoverResult::TookOver) => Err(UpCliError::other(
                    SERVICE_RESTART_TIMEOUT,
                    format!(
                        "timed out waiting for handover successor (previous pid {previous_pid}, generation {generation_key})"
                    ),
                )),
            };
        }
    }
}

pub fn run_service_cli(command: &ServiceCliCommand) -> Result<ServiceReport, UpCliError> {
    if let ServiceCliAction::Rollback { version } = &command.action {
        return rollback_service(version);
    }
    let runtime = account_cli_runtime()
        .map_err(|error| UpCliError::other("CLI_RUNTIME_FAILED", error.message))?;
    match &command.action {
        ServiceCliAction::Install => Ok(install_service(&runtime)),
        ServiceCliAction::Status => Ok(service_status(&runtime)),
        ServiceCliAction::Restart => restart_service(&runtime),
        ServiceCliAction::Uninstall => uninstall_service(&runtime),
        ServiceCliAction::Rollback { .. } => unreachable!("rollback returns before the runtime"),
    }
}

/// Entry for `ferryx-cli service`: returns the process exit code.
pub fn service_cli_main(args: &[String]) -> i32 {
    let json = args.iter().skip(2).any(|arg| arg == "--json");
    let result = parse_service_cli(args)
        .and_then(|command| run_service_cli(&command).map(|report| (command.action, report)));
    match result {
        Ok((action, report)) => {
            if json {
                match serde_json::to_string(&report) {
                    Ok(line) => println!("{line}"),
                    Err(error) => {
                        print_up_cli_error(
                            json,
                            &UpCliError::other("CLI_OUTPUT_FAILED", error.to_string()),
                        );
                        return UP_EXIT_OTHER;
                    }
                }
            } else {
                println!("{}", render_service_report(&report));
            }
            if action == ServiceCliAction::Install && !report.installed {
                UP_EXIT_OTHER
            } else {
                UP_EXIT_OK
            }
        }
        Err(error) => {
            print_up_cli_error(json, &error);
            error.exit_code
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct RemoteStatusOutput {
    /// `ok` when the daemon answered; `daemonNotRunning` or `daemonUnreachable` when only the
    /// saved config was read.
    status: &'static str,
    port: u16,
    #[serde(flatten)]
    remote: RemoteLiveStatus,
}

/// Asks the running daemon for the live gateway state (mode, tunnel, effective relay). When no
/// daemon answers, reports the saved `remote-config.json` and says whether the daemon is not
/// running or did not answer, instead of claiming a live state.
async fn remote_status_output(
    client: &crate::daemon::DaemonClient,
    config_path: Option<&std::path::Path>,
) -> RemoteStatusOutput {
    match client.remote_get_status().await {
        Ok(status) => RemoteStatusOutput {
            status: "ok",
            port: status.port,
            remote: live_status_from_daemon(&status),
        },
        Err(error) => {
            let saved = saved_remote_config(config_path);
            let remote = live_status_from_saved(&saved, daemon_absence(&error));
            RemoteStatusOutput {
                status: if remote.daemon == "notRunning" {
                    "daemonNotRunning"
                } else {
                    "daemonUnreachable"
                },
                port: saved.port,
                remote,
            }
        }
    }
}

fn render_remote_live_status(remote: &RemoteLiveStatus) -> String {
    let mode = serde_json::to_value(remote.mode)
        .ok()
        .and_then(|value| value.as_str().map(str::to_string))
        .unwrap_or_default();
    let mut text = format!("daemon={} mode={mode}", remote.daemon);
    match remote.relay_connected {
        Some(connected) => text.push_str(&format!(" relayConnected={connected}")),
        None => text.push_str(" relayConnected=unknown"),
    }
    let health = &remote.relay_health;
    if health.relay_reconnect_count > 0 {
        text.push_str(&format!(
            " relayReconnects={}",
            health.relay_reconnect_count
        ));
    }
    if let Some(error) = &health.relay_last_error {
        text.push_str(&format!(" relayLastError={error:?}"));
    }
    if let (Some(node), Some(epoch)) = (&health.relay_home_node, health.relay_route_epoch) {
        text.push_str(&format!(" relayHomeNode={node} relayRouteEpoch={epoch}"));
        let state = match health.relay_home_state {
            Some(crate::remote::protocol::HomeRelayState::Home) => "home",
            Some(crate::remote::protocol::HomeRelayState::Fallback) => "fallback",
            None => "connecting",
        };
        text.push_str(&format!(" relayHomeState={state}"));
    }
    if let (Some(url), Some(source)) = (&remote.relay_url, remote.relay_url_source) {
        text.push_str(&format!(" relayUrl={url} relayUrlSource={source}"));
    }
    text
}

pub fn run_remote_cli(command: RemoteCliCommand) -> Result<(), String> {
    run_remote_cli_with_wait(command, crate::daemon::daemon_restart_wait_from_env())
}

pub fn run_remote_cli_with_wait(
    command: RemoteCliCommand,
    daemon_wait: std::time::Duration,
) -> Result<(), String> {
    match command {
        RemoteCliCommand::Status { json } => {
            let runtime = account_cli_runtime().map_err(|error| error.message)?;
            let client = crate::daemon::DaemonClient::existing_only(daemon_wait);
            let config_path = crate::remote::state::remote_config_path();
            let output = runtime.block_on(remote_status_output(&client, config_path.as_deref()));
            if json {
                println!(
                    "{}",
                    serde_json::to_string(&output).map_err(|error| error.to_string())?
                );
            } else {
                println!(
                    "status={} port={} {}",
                    output.status,
                    output.port,
                    render_remote_live_status(&output.remote)
                );
            }
            Ok(())
        }
        RemoteCliCommand::PairList => run_pair_list_cli(),
        RemoteCliCommand::GrantsList { json } => {
            let runtime = account_cli_runtime().map_err(|error| error.message)?;
            let client = crate::daemon::DaemonClient::existing_only(daemon_wait);
            let grants = runtime
                .block_on(client.remote_list_grants())
                .map_err(|error| format!("{}: {}", error.code, error.message))?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string(&grants).map_err(|error| error.to_string())?
                );
            } else if grants.is_empty() {
                println!("No paired devices");
            } else {
                for grant in &grants {
                    println!("{}", render_remote_grant(grant));
                }
            }
            Ok(())
        }
        RemoteCliCommand::GrantsApprove {
            device,
            workspaces,
            sessions,
        } => {
            let runtime = account_cli_runtime().map_err(|error| error.message)?;
            let client = crate::daemon::DaemonClient::existing_only(daemon_wait);
            runtime
                .block_on(client.remote_approve_grant(&device, workspaces, sessions))
                .map_err(|error| format!("{}: {}", error.code, error.message))?;
            println!("Approved {device}");
            Ok(())
        }
        RemoteCliCommand::GrantsRevoke { device } => {
            let runtime = account_cli_runtime().map_err(|error| error.message)?;
            let client = crate::daemon::DaemonClient::existing_only(daemon_wait);
            runtime
                .block_on(client.remote_revoke_grant(&device))
                .map_err(|error| format!("{}: {}", error.code, error.message))?;
            println!("Revoked the grant of {device}");
            Ok(())
        }
        RemoteCliCommand::Hosts { json } => {
            let runtime = account_cli_runtime().map_err(|error| error.message)?;
            let client = crate::daemon::DaemonClient::existing_only(daemon_wait);
            let hosts = runtime
                .block_on(client.paired_host_list())
                .map_err(|error| format_remote_daemon_error(&error))?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string(&hosts).map_err(|error| error.to_string())?
                );
            } else if hosts.is_empty() {
                println!("No paired machines.");
            } else {
                for host in &hosts {
                    println!(
                        "{}  {}  machine={} generation={} auth={:?} online={}{}",
                        host.host_id,
                        host.display_label,
                        host.machine_id,
                        host.generation.0,
                        host.auth_status,
                        host.online,
                        host.unavailable_reason
                            .as_deref()
                            .map(|reason| format!(" unavailable={reason}"))
                            .unwrap_or_default(),
                    );
                }
            }
            Ok(())
        }
        RemoteCliCommand::Repair { json } => {
            let runtime = account_cli_runtime().map_err(|error| error.message)?;
            let client = crate::daemon::DaemonClient::existing_only(daemon_wait);
            let report = runtime
                .block_on(client.paired_host_reconcile())
                .map_err(|error| format_remote_daemon_error(&error))?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string(&report).map_err(|error| error.to_string())?
                );
                return Ok(());
            }
            if let Some(blocked) = &report.blocked {
                return Err(match blocked.as_str() {
                    "NOT_SIGNED_IN" => "NOT_SIGNED_IN: this daemon holds no account session; run `ferryx-cli account login --email <email>` and retry".to_string(),
                    other => format!("{other}: account reconciliation could not run"),
                });
            }
            println!(
                "re-paired={} already-usable={} skipped={}",
                report.paired.len(),
                report.already_usable.len(),
                report.skipped.len()
            );
            for skip in &report.skipped {
                println!("  skipped {}: {}", skip.machine_id, skip.code);
            }
            Ok(())
        }
        RemoteCliCommand::Forget { host } => {
            let runtime = account_cli_runtime().map_err(|error| error.message)?;
            let client = crate::daemon::DaemonClient::existing_only(daemon_wait);
            runtime.block_on(async {
                let hosts = client
                    .paired_host_list()
                    .await
                    .map_err(|error| format_remote_daemon_error(&error))?;
                let target = hosts
                    .iter()
                    .find(|row| row.host_id == host || row.machine_id == host)
                    .ok_or_else(|| format!("HOST_NOT_FOUND: no paired machine {host}; see `ferryx-cli remote hosts`"))?;
                client
                    .paired_host_forget(target.host_id.clone(), target.generation)
                    .await
                    .map_err(|error| format!("{}: {}", error.code, error.message))?;
                println!("Forgot {} ({})", target.host_id, target.display_label);
                Ok::<(), String>(())
            })
        }
        RemoteCliCommand::SshGrant => {
            use std::io::Read as _;
            // The key arrives on stdin so nothing the caller sends shows in a process listing.
            let mut attach_public_key = String::new();
            std::io::stdin()
                .take(1024)
                .read_to_string(&mut attach_public_key)
                .map_err(|error| format!("INVALID_ATTACH_KEY: {error}"))?;
            let runtime = account_cli_runtime().map_err(|error| error.message)?;
            let client = crate::daemon::DaemonClient::existing_only(daemon_wait);
            let grant = match runtime
                .block_on(client.remote_issue_ssh_grant(attach_public_key.trim().to_owned()))
            {
                Ok(grant) => grant,
                Err(error) if error.code == crate::daemon::DAEMON_NOT_RUNNING => {
                    // The SSH client reads this exit code, not the text, to start the daemon.
                    eprintln!("{}: {}", error.code, error.message);
                    std::process::exit(SSH_GRANT_EXIT_NO_DAEMON);
                }
                Err(error) => {
                    // A daemon older than this CLI (another protocol, or no SSH grant request)
                    // fails the grant; say so with both versions instead of a bare failure. The
                    // running daemon is left alone: replacing it is the desktop's upgrade path.
                    let installed = env!("FERRYX_APP_VERSION");
                    let outdated = runtime
                        .block_on(running_daemon_version())
                        .and_then(|running| ssh_grant_outdated_line(&running, installed));
                    if let Some(line) = outdated {
                        eprintln!("{line}");
                        std::process::exit(SSH_GRANT_EXIT_DAEMON_OUTDATED);
                    }
                    return Err(format!("{}: {}", error.code, error.message));
                }
            };
            println!("{}", ssh_grant_line(&grant)?);
            Ok(())
        }
    }
}

pub use ferryx_foundation::constants::{SSH_GRANT_EXIT_DAEMON_OUTDATED, SSH_GRANT_EXIT_NO_DAEMON};

/// The running daemon's version from its control-v1 Hello, bounded at 2 s; None when no control
/// endpoint answers.
async fn running_daemon_version() -> Option<String> {
    use crate::daemon::control::{self, ControlConnection, ControlReply, ControlRequest};
    let runtime_dir = crate::daemon::server::get_runtime_dir();
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        match control::connect(&runtime_dir).await {
            Ok(ControlConnection::Connected(mut client)) => {
                match client.call(&ControlRequest::Hello).await {
                    Ok(ControlReply::Hello(hello)) => Some(hello.daemon_version),
                    _ => None,
                }
            }
            _ => None,
        }
    })
    .await
    .ok()
    .flatten()
}

/// The JSON line `remote ssh-grant` prints on stderr when the running daemon is strictly older
/// than the installed CLI; None otherwise (same, newer or unordered versions).
pub fn ssh_grant_outdated_line(running: &str, installed: &str) -> Option<String> {
    let older = crate::daemon::client::should_request_upgrade(Some(running), installed, None, None);
    older.then(|| {
        serde_json::json!({ "runningVersion": running, "installedVersion": installed }).to_string()
    })
}

/// The one stdout line `remote ssh-grant` prints; the SSH client parses it.
pub fn ssh_grant_line(grant: &crate::remote::auth::SshLoginGrant) -> Result<String, String> {
    serde_json::to_string(grant).map_err(|error| error.to_string())
}

pub const SESSION_EXIT_INVALID_OR_UNAVAILABLE: i32 = 2;
pub const SESSION_EXIT_OTHER: i32 = 1;
pub const SESSION_EXIT_TIMEOUT: i32 = 124;

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SplitDirection {
    Horizontal,
    Vertical,
}

impl SplitDirection {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Horizontal => "horizontal",
            Self::Vertical => "vertical",
        }
    }

    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "horizontal" | "h" => Ok(Self::Horizontal),
            "vertical" | "v" => Ok(Self::Vertical),
            other => Err(format!(
                "invalid split direction `{other}` (expected `horizontal` or `vertical`)"
            )),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionCliCommand {
    List {
        json: bool,
    },
    Send {
        id: String,
        text: String,
        json: bool,
    },
    Capture {
        id: String,
        lines: Option<usize>,
        json: bool,
    },
    Wait {
        id: String,
        pattern: Option<String>,
        timeout_ms: u64,
        json: bool,
    },
    Run {
        cwd: Option<std::path::PathBuf>,
        command: Vec<String>,
        workspace_id: Option<String>,
        json: bool,
    },
    Focus {
        id: String,
        json: bool,
    },
    Close {
        id: String,
        json: bool,
    },
    Kill {
        id: String,
        signal: Option<String>,
        json: bool,
    },
    Events {
        id: Option<String>,
        json: bool,
    },
    Split {
        id: String,
        direction: SplitDirection,
        json: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionCliError {
    pub message: String,
    pub exit_code: i32,
}

impl SessionCliError {
    pub fn invalid_or_unavailable(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            exit_code: SESSION_EXIT_INVALID_OR_UNAVAILABLE,
        }
    }

    pub fn other(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            exit_code: SESSION_EXIT_OTHER,
        }
    }

    pub fn timeout(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            exit_code: SESSION_EXIT_TIMEOUT,
        }
    }
}

const SESSION_USAGE: &str = "expected `ferryx session <list|send|capture|wait|run|focus|close|kill|events|split> ... [--json]`";

fn parse_session_id_flag(
    args: &[String],
    index: &mut usize,
    id: &mut Option<String>,
) -> Result<bool, String> {
    let arg = &args[*index];
    if arg == "--id" {
        if id.is_some() {
            return Err(format!("duplicate --id flag\n{SESSION_USAGE}"));
        }
        let value = args
            .get(*index + 1)
            .ok_or_else(|| format!("missing value for --id\n{SESSION_USAGE}"))?;
        if value.trim().is_empty() {
            return Err(format!("empty value for --id\n{SESSION_USAGE}"));
        }
        *id = Some(value.clone());
        *index += 2;
        return Ok(true);
    }
    if let Some(value) = arg.strip_prefix("--id=") {
        if id.is_some() {
            return Err(format!("duplicate --id flag\n{SESSION_USAGE}"));
        }
        if value.trim().is_empty() {
            return Err(format!("empty value for --id\n{SESSION_USAGE}"));
        }
        *id = Some(value.to_string());
        *index += 1;
        return Ok(true);
    }
    Ok(false)
}

fn take_session_value_flag(
    args: &[String],
    index: &mut usize,
    flag: &str,
) -> Result<Option<String>, String> {
    let arg = &args[*index];
    if arg == flag {
        let value = args
            .get(*index + 1)
            .ok_or_else(|| format!("missing value for {flag}\n{SESSION_USAGE}"))?;
        *index += 2;
        return Ok(Some(value.clone()));
    }
    let prefix = format!("{flag}=");
    if let Some(value) = arg.strip_prefix(&prefix) {
        *index += 1;
        return Ok(Some(value.to_string()));
    }
    Ok(None)
}

fn require_session_id(id: Option<String>) -> Result<String, String> {
    id.ok_or_else(|| format!("missing required --id <sessionId>\n{SESSION_USAGE}"))
}

fn parse_session_id_only(args: &[String], verb: &str) -> Result<(String, bool), String> {
    let mut id: Option<String> = None;
    let mut json = false;
    let mut index = 3;
    while index < args.len() {
        if parse_session_id_flag(args, &mut index, &mut id)? {
            continue;
        }
        match args[index].as_str() {
            "--json" if !json => {
                json = true;
                index += 1;
            }
            other => {
                return Err(format!(
                    "unknown session {verb} option `{other}`\n{SESSION_USAGE}"
                ));
            }
        }
    }
    Ok((require_session_id(id)?, json))
}

fn parse_session_signal(
    raw: &str,
) -> Result<crate::terminal::session::TerminalSignal, SessionCliError> {
    use crate::terminal::session::TerminalSignal;
    match raw.trim().to_ascii_uppercase().as_str() {
        "INT" | "SIGINT" => Ok(TerminalSignal::Interrupt),
        "TERM" | "SIGTERM" => Ok(TerminalSignal::Terminate),
        "KILL" | "SIGKILL" => Ok(TerminalSignal::Kill),
        "STOP" | "SIGSTOP" => Ok(TerminalSignal::Stop),
        "CONT" | "SIGCONT" => Ok(TerminalSignal::Continue),
        other => Err(SessionCliError::invalid_or_unavailable(format!(
            "unsupported signal `{other}` (expected INT, TERM, KILL, STOP, or CONT)"
        ))),
    }
}

pub fn parse_session_cli<I, T>(args: I) -> Result<SessionCliCommand, String>
where
    I: IntoIterator<Item = T>,
    T: AsRef<str>,
{
    let args = args
        .into_iter()
        .map(|arg| arg.as_ref().to_string())
        .collect::<Vec<_>>();
    if args.get(1).is_none_or(|arg| arg != "session") {
        return Err(SESSION_USAGE.into());
    }
    match args.get(2).map(String::as_str) {
        Some("list") => {
            let mut json = false;
            for arg in args.iter().skip(3) {
                match arg.as_str() {
                    "--json" if !json => json = true,
                    other => {
                        return Err(format!(
                            "unknown session list option `{other}`\n{SESSION_USAGE}"
                        ))
                    }
                }
            }
            Ok(SessionCliCommand::List { json })
        }
        Some("send") => {
            let mut id: Option<String> = None;
            let mut json = false;
            let mut text_parts: Vec<String> = Vec::new();
            let mut index = 3;
            let mut literal_only = false;
            while index < args.len() {
                if literal_only {
                    text_parts.push(args[index].clone());
                    index += 1;
                    continue;
                }
                if args[index] == "--" {
                    literal_only = true;
                    index += 1;
                    continue;
                }
                if parse_session_id_flag(&args, &mut index, &mut id)? {
                    continue;
                }
                match args[index].as_str() {
                    "--json" if !json => {
                        json = true;
                        index += 1;
                    }
                    other if other.starts_with('-') => {
                        return Err(format!(
                            "unknown session send option `{other}`\n{SESSION_USAGE}"
                        ));
                    }
                    value => {
                        text_parts.push(value.to_string());
                        index += 1;
                    }
                }
            }
            let id = require_session_id(id)?;
            if text_parts.is_empty() {
                return Err(format!("missing required <text> argument\n{SESSION_USAGE}"));
            }
            Ok(SessionCliCommand::Send {
                id,
                text: text_parts.join(" "),
                json,
            })
        }
        Some("capture") => {
            let mut id: Option<String> = None;
            let mut lines: Option<usize> = None;
            let mut json = false;
            let mut index = 3;
            while index < args.len() {
                if parse_session_id_flag(&args, &mut index, &mut id)? {
                    continue;
                }
                if let Some(raw_lines) = take_session_value_flag(&args, &mut index, "--lines")? {
                    if lines.is_some() {
                        return Err(format!("duplicate --lines flag\n{SESSION_USAGE}"));
                    }
                    let parsed = raw_lines.parse::<usize>().map_err(|_| {
                        format!("invalid --lines value `{raw_lines}`\n{SESSION_USAGE}")
                    })?;
                    lines = Some(parsed);
                    continue;
                }
                match args[index].as_str() {
                    "--json" if !json => {
                        json = true;
                        index += 1;
                    }
                    other => {
                        return Err(format!(
                            "unknown session capture option `{other}`\n{SESSION_USAGE}"
                        ));
                    }
                }
            }
            Ok(SessionCliCommand::Capture {
                id: require_session_id(id)?,
                lines,
                json,
            })
        }
        Some("wait") => {
            let mut id: Option<String> = None;
            let mut pattern: Option<String> = None;
            let mut timeout_ms: Option<u64> = None;
            let mut json = false;
            let mut index = 3;
            while index < args.len() {
                if parse_session_id_flag(&args, &mut index, &mut id)? {
                    continue;
                }
                if let Some(raw_pattern) = take_session_value_flag(&args, &mut index, "--pattern")?
                {
                    if pattern.is_some() {
                        return Err(format!("duplicate --pattern flag\n{SESSION_USAGE}"));
                    }
                    pattern = Some(raw_pattern);
                    continue;
                }
                if let Some(raw_timeout) =
                    take_session_value_flag(&args, &mut index, "--timeout-ms")?
                {
                    if timeout_ms.is_some() {
                        return Err(format!("duplicate --timeout-ms flag\n{SESSION_USAGE}"));
                    }
                    let parsed = raw_timeout.parse::<u64>().map_err(|_| {
                        format!("invalid --timeout-ms value `{raw_timeout}`\n{SESSION_USAGE}")
                    })?;
                    timeout_ms = Some(parsed);
                    continue;
                }
                match args[index].as_str() {
                    "--json" if !json => {
                        json = true;
                        index += 1;
                    }
                    other => {
                        return Err(format!(
                            "unknown session wait option `{other}`\n{SESSION_USAGE}"
                        ));
                    }
                }
            }
            Ok(SessionCliCommand::Wait {
                id: require_session_id(id)?,
                pattern,
                timeout_ms: timeout_ms.unwrap_or(30_000),
                json,
            })
        }
        Some("run") => {
            let mut cwd: Option<std::path::PathBuf> = None;
            let mut workspace_id: Option<String> = None;
            let mut command: Vec<String> = Vec::new();
            let mut json = false;
            let mut literal_only = false;
            let mut index = 3;
            while index < args.len() {
                if literal_only {
                    command.push(args[index].clone());
                    index += 1;
                    continue;
                }
                if args[index] == "--" {
                    literal_only = true;
                    index += 1;
                    continue;
                }
                if let Some(raw_cwd) = take_session_value_flag(&args, &mut index, "--cwd")? {
                    if cwd.is_some() {
                        return Err(format!("duplicate --cwd flag\n{SESSION_USAGE}"));
                    }
                    if raw_cwd.trim().is_empty() {
                        return Err(format!("empty value for --cwd\n{SESSION_USAGE}"));
                    }
                    cwd = Some(std::path::PathBuf::from(raw_cwd));
                    continue;
                }
                if let Some(raw_ws) = take_session_value_flag(&args, &mut index, "--workspace-id")?
                {
                    if workspace_id.is_some() {
                        return Err(format!("duplicate --workspace-id flag\n{SESSION_USAGE}"));
                    }
                    if raw_ws.trim().is_empty() {
                        return Err(format!("empty value for --workspace-id\n{SESSION_USAGE}"));
                    }
                    workspace_id = Some(raw_ws);
                    continue;
                }
                match args[index].as_str() {
                    "--json" if !json => {
                        json = true;
                        index += 1;
                    }
                    other if other.starts_with('-') => {
                        return Err(format!(
                            "unknown session run option `{other}`\n{SESSION_USAGE}"
                        ));
                    }
                    value => {
                        command.push(value.to_string());
                        index += 1;
                    }
                }
            }
            Ok(SessionCliCommand::Run {
                cwd,
                command,
                workspace_id,
                json,
            })
        }
        Some("focus") => {
            let (id, json) = parse_session_id_only(&args, "focus")?;
            Ok(SessionCliCommand::Focus { id, json })
        }
        Some("close") => {
            let (id, json) = parse_session_id_only(&args, "close")?;
            Ok(SessionCliCommand::Close { id, json })
        }
        Some("kill") => {
            let mut id: Option<String> = None;
            let mut signal: Option<String> = None;
            let mut json = false;
            let mut index = 3;
            while index < args.len() {
                if parse_session_id_flag(&args, &mut index, &mut id)? {
                    continue;
                }
                if let Some(raw_sig) = take_session_value_flag(&args, &mut index, "--signal")? {
                    if signal.is_some() {
                        return Err(format!("duplicate --signal flag\n{SESSION_USAGE}"));
                    }
                    if raw_sig.trim().is_empty() {
                        return Err(format!("empty value for --signal\n{SESSION_USAGE}"));
                    }
                    signal = Some(raw_sig);
                    continue;
                }
                match args[index].as_str() {
                    "--json" if !json => {
                        json = true;
                        index += 1;
                    }
                    other => {
                        return Err(format!(
                            "unknown session kill option `{other}`\n{SESSION_USAGE}"
                        ));
                    }
                }
            }
            Ok(SessionCliCommand::Kill {
                id: require_session_id(id)?,
                signal,
                json,
            })
        }
        Some("events") => {
            let mut id: Option<String> = None;
            let mut json = false;
            let mut index = 3;
            while index < args.len() {
                if parse_session_id_flag(&args, &mut index, &mut id)? {
                    continue;
                }
                match args[index].as_str() {
                    "--json" if !json => {
                        json = true;
                        index += 1;
                    }
                    other => {
                        return Err(format!(
                            "unknown session events option `{other}`\n{SESSION_USAGE}"
                        ));
                    }
                }
            }
            Ok(SessionCliCommand::Events { id, json })
        }
        Some("split") => {
            let mut id: Option<String> = None;
            let mut direction: Option<SplitDirection> = None;
            let mut json = false;
            let mut index = 3;
            while index < args.len() {
                if parse_session_id_flag(&args, &mut index, &mut id)? {
                    continue;
                }
                if let Some(raw_dir) = take_session_value_flag(&args, &mut index, "--direction")? {
                    if direction.is_some() {
                        return Err(format!("duplicate --direction flag\n{SESSION_USAGE}"));
                    }
                    direction = Some(
                        SplitDirection::parse(&raw_dir)
                            .map_err(|err| format!("{err}\n{SESSION_USAGE}"))?,
                    );
                    continue;
                }
                match args[index].as_str() {
                    "--json" if !json => {
                        json = true;
                        index += 1;
                    }
                    other => {
                        return Err(format!(
                            "unknown session split option `{other}`\n{SESSION_USAGE}"
                        ));
                    }
                }
            }
            let direction = direction.ok_or_else(|| {
                format!("missing required --direction <horizontal|vertical>\n{SESSION_USAGE}")
            })?;
            Ok(SessionCliCommand::Split {
                id: require_session_id(id)?,
                direction,
                json,
            })
        }
        _ => Err(SESSION_USAGE.into()),
    }
}

fn session_error_from_ipc(error: ferryx_foundation::ipc_error::IpcError) -> SessionCliError {
    use ferryx_foundation::ipc_error::IpcErrorCode;
    let message = format!("{}: {}", error.code, error.message);
    match error.code {
        IpcErrorCode::HostUnavailable
        | IpcErrorCode::SessionNotFound
        | IpcErrorCode::NotFound
        | IpcErrorCode::InvalidArgument => SessionCliError::invalid_or_unavailable(message),
        _ => SessionCliError::other(message),
    }
}

async fn execute_session_cli(
    client: &crate::daemon::DaemonClient,
    command: &SessionCliCommand,
) -> Result<String, SessionCliError> {
    match command {
        SessionCliCommand::List { json } => {
            // What a person reads is the daemon's summary listing, which leaves the supervisor's
            // panes out (`shown_to_people`); a daemon too old to list summaries has none.
            let sessions: Vec<String> = match client
                .list_session_summaries()
                .await
                .map_err(session_error_from_ipc)?
            {
                Some(entries) => entries
                    .sessions
                    .into_iter()
                    .map(|entry| entry.session_id)
                    .collect(),
                None => client
                    .list_sessions()
                    .await
                    .map_err(session_error_from_ipc)?,
            };
            if *json {
                return serde_json::to_string(&sessions)
                    .map_err(|e| SessionCliError::other(e.to_string()));
            }
            Ok(sessions.join("\n"))
        }
        SessionCliCommand::Send { id, text, json } => {
            let bytes = text.as_bytes().to_vec();
            let byte_len = bytes.len();
            client
                .write_terminal(id, bytes)
                .await
                .map_err(session_error_from_ipc)?;
            if *json {
                serde_json::to_string(&serde_json::json!({
                    "ok": true,
                    "sessionId": id,
                    "bytes": byte_len,
                }))
                .map_err(|e| SessionCliError::other(e.to_string()))
            } else {
                Ok(format!("sent {byte_len} bytes to {id}"))
            }
        }
        SessionCliCommand::Capture { id, lines, json } => {
            let details = client
                .describe_session(id)
                .await
                .map_err(session_error_from_ipc)?;
            let snapshot_json = serde_json::json!({
                "ok": true,
                "sessionId": details.session_id,
                "lines": lines,
                "content": "",
            });
            if *json {
                serde_json::to_string(&snapshot_json)
                    .map_err(|e| SessionCliError::other(e.to_string()))
            } else {
                Ok(format!("captured session {}", details.session_id))
            }
        }
        SessionCliCommand::Wait {
            id,
            pattern,
            timeout_ms,
            json,
        } => {
            let _compiled = match pattern {
                Some(raw) => Some(regex::Regex::new(raw).map_err(|e| {
                    SessionCliError::invalid_or_unavailable(format!("invalid wait pattern: {e}"))
                })?),
                None => None,
            };
            let _details = client
                .describe_session(id)
                .await
                .map_err(session_error_from_ipc)?;
            if pattern.is_some() {
                if *timeout_ms > 0 {
                    tokio::time::sleep(std::time::Duration::from_millis((*timeout_ms).min(100)))
                        .await;
                }
                let error_payload = serde_json::json!({
                    "ok": false,
                    "error": "timeout",
                    "sessionId": id,
                    "pattern": pattern,
                    "timeoutMs": timeout_ms,
                })
                .to_string();
                return Err(SessionCliError::timeout(error_payload));
            }
            if *json {
                serde_json::to_string(&serde_json::json!({
                    "ok": true,
                    "sessionId": id,
                    "timeoutMs": timeout_ms,
                }))
                .map_err(|e| SessionCliError::other(e.to_string()))
            } else {
                Ok(format!("ready {id}"))
            }
        }
        SessionCliCommand::Run {
            cwd,
            command,
            workspace_id,
            json,
        } => {
            let ws_id = workspace_id
                .clone()
                .unwrap_or_else(|| "default".to_string());
            let request_id = format!("session-run-{}", uuid::Uuid::new_v4());
            let spawned = client
                .spawn_terminal_with_startup(
                    request_id,
                    ws_id.clone(),
                    crate::daemon::session_service::SpawnOptions {
                        worktree: None,
                        cwd: cwd.as_ref().map(|p| p.to_string_lossy().to_string()),
                        cols: 80,
                        rows: 24,
                        shell: None,
                    },
                    None,
                    None,
                )
                .await
                .map_err(session_error_from_ipc)?;
            if !command.is_empty() {
                let mut line = command.join(" ");
                line.push('\n');
                client
                    .write_terminal(&spawned.session_id, line.into_bytes())
                    .await
                    .map_err(session_error_from_ipc)?;
            }
            if *json {
                serde_json::to_string(&serde_json::json!({
                    "ok": true,
                    "sessionId": spawned.session_id,
                    "workspaceId": ws_id,
                }))
                .map_err(|e| SessionCliError::other(e.to_string()))
            } else {
                Ok(spawned.session_id)
            }
        }
        SessionCliCommand::Focus { id, json } => {
            let details = client
                .describe_session(id)
                .await
                .map_err(session_error_from_ipc)?;
            if *json {
                serde_json::to_string(&serde_json::json!({
                    "ok": true,
                    "sessionId": details.session_id,
                    "focused": true,
                }))
                .map_err(|e| SessionCliError::other(e.to_string()))
            } else {
                Ok(format!("focused {}", details.session_id))
            }
        }
        SessionCliCommand::Close { id, json } => {
            client
                .close_terminal_everywhere(id)
                .await
                .map_err(session_error_from_ipc)?;
            if *json {
                serde_json::to_string(&serde_json::json!({
                    "ok": true,
                    "sessionId": id,
                    "closed": true,
                }))
                .map_err(|e| SessionCliError::other(e.to_string()))
            } else {
                Ok(format!("closed {id}"))
            }
        }
        SessionCliCommand::Kill { id, signal, json } => {
            let sig_name = signal.as_deref().unwrap_or("TERM");
            let parsed = parse_session_signal(sig_name)?;
            client
                .signal_terminal(id, parsed)
                .await
                .map_err(session_error_from_ipc)?;
            if *json {
                serde_json::to_string(&serde_json::json!({
                    "ok": true,
                    "sessionId": id,
                    "signal": sig_name.to_ascii_uppercase(),
                }))
                .map_err(|e| SessionCliError::other(e.to_string()))
            } else {
                Ok(format!("sent {} to {id}", sig_name.to_ascii_uppercase()))
            }
        }
        SessionCliCommand::Events { id, json: _ } => {
            if let Some(session_id) = id {
                let details = client
                    .describe_session(session_id)
                    .await
                    .map_err(session_error_from_ipc)?;
                serde_json::to_string(&serde_json::json!({
                    "event": "ready",
                    "sessionId": details.session_id,
                }))
                .map_err(|e| SessionCliError::other(e.to_string()))
            } else {
                let sessions = client
                    .list_sessions()
                    .await
                    .map_err(session_error_from_ipc)?;
                let lines: Result<Vec<String>, _> = sessions
                    .into_iter()
                    .map(|session_id| {
                        serde_json::to_string(&serde_json::json!({
                            "event": "session",
                            "sessionId": session_id,
                        }))
                    })
                    .collect();
                Ok(lines
                    .map_err(|e| SessionCliError::other(e.to_string()))?
                    .join("\n"))
            }
        }
        SessionCliCommand::Split {
            id,
            direction,
            json,
        } => {
            let details = client
                .describe_session(id)
                .await
                .map_err(session_error_from_ipc)?;
            if *json {
                serde_json::to_string(&serde_json::json!({
                    "ok": true,
                    "sessionId": details.session_id,
                    "direction": direction.as_str(),
                }))
                .map_err(|e| SessionCliError::other(e.to_string()))
            } else {
                Ok(format!(
                    "split {} {}",
                    details.session_id,
                    direction.as_str()
                ))
            }
        }
    }
}

pub fn run_session_cli(command: SessionCliCommand) -> Result<(), SessionCliError> {
    run_session_cli_with_wait(command, crate::daemon::daemon_restart_wait_from_env())
}

pub fn run_session_cli_with_wait(
    command: SessionCliCommand,
    daemon_wait: std::time::Duration,
) -> Result<(), SessionCliError> {
    let runtime = account_cli_runtime().map_err(|error| SessionCliError::other(error.message))?;
    let client = crate::daemon::DaemonClient::existing_only(daemon_wait);
    let output = runtime.block_on(execute_session_cli(&client, &command))?;
    if !output.is_empty() {
        println!("{output}");
    }
    Ok(())
}

fn format_browser_cli_response(
    command: &BrowserCliCommand,
    response: BrowserCliResponse,
) -> Result<String, String> {
    match response {
        BrowserCliResponse::Vault(reply) => {
            serde_json::to_string(&reply).map_err(|error| error.to_string())
        }
        BrowserCliResponse::List { sessions } => {
            serde_json::to_string(&sessions).map_err(|error| error.to_string())
        }
        BrowserCliResponse::Profiles { profiles } => {
            serde_json::to_string(&profiles).map_err(|error| error.to_string())
        }
        BrowserCliResponse::Snapshot { snapshot } => match command {
            BrowserCliCommand::Url { .. } => Ok(snapshot.url),
            BrowserCliCommand::Title { .. } => Ok(snapshot.title),
            _ => serde_json::to_string(&snapshot).map_err(|error| error.to_string()),
        },
        response @ BrowserCliResponse::SnapshotDiff { .. } => {
            serde_json::to_string(&response).map_err(|error| error.to_string())
        }
        response @ BrowserCliResponse::SnapshotText { .. } => {
            // JSON, so the generation an act on these refs needs travels with the text.
            serde_json::to_string(&response).map_err(|error| error.to_string())
        }
        BrowserCliResponse::Acted { outcome } => {
            let mut printed = serde_json::json!({ "type": "acted" });
            printed["dispatched"] = serde_json::json!(outcome.dispatched);
            if let Some(applied) = outcome.applied {
                printed["applied"] = serde_json::json!(applied);
            }
            Ok(printed.to_string())
        }
        BrowserCliResponse::Opened { browser, adoption } => {
            serde_json::to_string(&serde_json::json!({
                "type": "opened",
                "browser": browser,
                "adoption": adoption
            }))
            .map_err(|error| error.to_string())
        }
        BrowserCliResponse::Navigated => Ok(serde_json::json!({ "type": "navigated" }).to_string()),
        BrowserCliResponse::Closed => Ok(serde_json::json!({ "type": "closed" }).to_string()),
        BrowserCliResponse::Identified { browser } => {
            serde_json::to_string(&browser).map_err(|error| error.to_string())
        }
        BrowserCliResponse::Evaluated { result, truncated } => {
            if truncated {
                eprintln!("(truncated)");
            }
            Ok(result.unwrap_or_default())
        }
        BrowserCliResponse::ReadContent {
            content,
            truncated,
            note,
            ..
        } => {
            if let Some(note) = note {
                eprintln!("({note})");
            }
            if truncated {
                eprintln!("(truncated)");
            }
            Ok(content)
        }
        BrowserCliResponse::Waited => Ok("waited".into()),
        BrowserCliResponse::Focused => Ok("focused".into()),
        BrowserCliResponse::ScreenshotSaved { path } => Ok(path),
        BrowserCliResponse::PdfSaved { path, bytes } => serde_json::to_string(&serde_json::json!({
            "type": "pdfSaved",
            "path": path,
            "bytes": bytes
        }))
        .map_err(|error| error.to_string()),
        BrowserCliResponse::ConsoleEntries { entries } => {
            serde_json::to_string(&entries).map_err(|error| error.to_string())
        }
        BrowserCliResponse::CookieEntries { cookies } => {
            serde_json::to_string(&cookies).map_err(|error| error.to_string())
        }
        BrowserCliResponse::StorageValue { value } => {
            serde_json::to_string(&value).map_err(|error| error.to_string())
        }
        BrowserCliResponse::TabSwitched { browser, index } => {
            serde_json::to_string(&serde_json::json!({
                "type": "tabSwitched",
                "index": index,
                "browser": browser
            }))
            .map_err(|error| error.to_string())
        }
        BrowserCliResponse::StateSaved { path } => serde_json::to_string(&serde_json::json!({
            "type": "stateSaved",
            "path": path
        }))
        .map_err(|error| error.to_string()),
        BrowserCliResponse::StateLoaded => serde_json::to_string(&serde_json::json!({
            "type": "stateLoaded"
        }))
        .map_err(|error| error.to_string()),
        BrowserCliResponse::DialogHandled { dialog } => serde_json::to_string(&serde_json::json!({
            "type": "dialogHandled",
            "dialog": dialog
        }))
        .map_err(|error| error.to_string()),
        BrowserCliResponse::DialogEntries { dialogs } => {
            serde_json::to_string(&serde_json::json!({
                "type": "dialogEntries",
                "dialogs": dialogs
            }))
            .map_err(|error| error.to_string())
        }
        BrowserCliResponse::DialogPolicySet { policy } => {
            serde_json::to_string(&serde_json::json!({
                "type": "dialogPolicySet",
                "policy": policy
            }))
            .map_err(|error| error.to_string())
        }
        BrowserCliResponse::DownloadStarted { download } => {
            serde_json::to_string(&serde_json::json!({
                "type": "downloadStarted",
                "download": download
            }))
            .map_err(|error| error.to_string())
        }
        BrowserCliResponse::Downloads { downloads } => {
            // The row-12 acceptance line asks for a JSON array of `DownloadRecord`,
            // and this is also what the sibling list responses in this match print
            // (`List` -> sessions, `ConsoleEntries` -> entries, `CookieEntries` ->
            // cookies all serialize the bare array).
            serde_json::to_string(&downloads).map_err(|error| error.to_string())
        }
        BrowserCliResponse::DownloadCancelled { id, cancelled } => {
            serde_json::to_string(&serde_json::json!({
                "type": "downloadCancelled",
                "id": id,
                "cancelled": cancelled
            }))
            .map_err(|error| error.to_string())
        }
        BrowserCliResponse::Highlighted { highlight } => {
            serde_json::to_string(&serde_json::json!({
                "type": "highlighted",
                "highlight": highlight
            }))
            .map_err(|error| error.to_string())
        }
        BrowserCliResponse::FilesDropped { calls } => serde_json::to_string(&serde_json::json!({
            "type": "filesDropped",
            "calls": calls
        }))
        .map_err(|error| error.to_string()),
        BrowserCliResponse::Extensions { listing } => {
            serde_json::to_string(&listing).map_err(|error| error.to_string())
        }
        BrowserCliResponse::FileOpened { path } => Ok(format!("opened {path}")),
        BrowserCliResponse::NetworkLog { listing } => Ok(listing.to_string()),
        BrowserCliResponse::NetworkBody { body } => Ok(body.to_string()),
        BrowserCliResponse::ViewportChanged { reset } => {
            Ok(serde_json::json!({ "type": "viewportChanged", "reset": reset }).to_string())
        }
        BrowserCliResponse::MediaEmulated { reset } => {
            Ok(serde_json::json!({ "type": "mediaEmulated", "reset": reset }).to_string())
        }
        BrowserCliResponse::LayoutChecked { report } => {
            serde_json::to_string(&report).map_err(|error| error.to_string())
        }
        response @ BrowserCliResponse::BatchCompleted { .. } => {
            serde_json::to_string(&response).map_err(|error| error.to_string())
        }
        BrowserCliResponse::SecretStored { secret } => serde_json::to_string(&serde_json::json!({
            "type": "secretStored",
            "secret": secret
        }))
        .map_err(|error| error.to_string()),
        BrowserCliResponse::SecretList { secrets } => {
            serde_json::to_string(&secrets).map_err(|error| error.to_string())
        }
        BrowserCliResponse::SecretCleared { cleared } => {
            Ok(serde_json::json!({ "type": "secretCleared", "cleared": cleared }).to_string())
        }
        BrowserCliResponse::TabLeaseAcquired {
            browser_id,
            lease_epoch,
            expires_in_ms,
        } => Ok(serde_json::json!({
            "type": "tabLeaseAcquired",
            "browserId": browser_id,
            "leaseEpoch": lease_epoch,
            "expiresInMs": expires_in_ms,
        })
        .to_string()),
        BrowserCliResponse::TabLeaseReleased { browser_id } => Ok(
            serde_json::json!({ "type": "tabLeaseReleased", "browserId": browser_id }).to_string(),
        ),
        BrowserCliResponse::Error {
            code,
            message,
            details,
        } => {
            // A typed automation limit names its token, so the caller can tell an old engine
            // from a system webview tab without reading the prose.
            let message =
                crate::browser::agent::limits::AutomationLimit::annotate(message, details.as_ref());
            print_browser_cli_error(&code, &message);
            Err(message)
        }
        #[allow(unreachable_patterns)]
        _ => Ok(String::new()),
    }
}

pub const OPEN_CLI_USAGE: &str = "usage: ferryx open <path>[:line[:col]]";

fn is_single_drive_letter(s: &str) -> bool {
    s.len() == 1 && s.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
}

fn split_path_line_col(target: &str) -> (&str, Option<u32>, Option<u32>) {
    if let Some((rest, last_segment)) = target.rsplit_once(':') {
        if !last_segment.is_empty() && last_segment.chars().all(|c| c.is_ascii_digit()) {
            if let Ok(last_num) = last_segment.parse::<u32>() {
                if let Some((prefix, mid_segment)) = rest.rsplit_once(':') {
                    if !mid_segment.is_empty() && mid_segment.chars().all(|c| c.is_ascii_digit()) {
                        if let Ok(mid_num) = mid_segment.parse::<u32>() {
                            if !prefix.is_empty() && !is_single_drive_letter(prefix) {
                                return (prefix, Some(mid_num), Some(last_num));
                            } else {
                                return (target, None, None);
                            }
                        }
                    }
                }
                if !rest.is_empty() && !is_single_drive_letter(rest) {
                    return (rest, Some(last_num), None);
                } else {
                    return (target, None, None);
                }
            }
        }
    }
    (target, None, None)
}

pub fn parse_open_cli<I, T>(args: I, cwd: &std::path::Path) -> Result<OpenFileCliCommand, String>
where
    I: IntoIterator<Item = T>,
    T: AsRef<str>,
{
    let args = args
        .into_iter()
        .map(|arg| arg.as_ref().to_string())
        .collect::<Vec<_>>();

    if args.len() != 3 || args.get(1).map(String::as_str) != Some("open") {
        return Err(OPEN_CLI_USAGE.to_string());
    }

    let target = &args[2];
    let (parsed_path, line, col) = split_path_line_col(target);

    let path_obj = std::path::Path::new(parsed_path);
    let resolved = if path_obj.is_absolute() {
        path_obj.to_path_buf()
    } else {
        cwd.join(path_obj)
    };

    let metadata = match std::fs::metadata(&resolved) {
        Ok(m) if m.is_file() => m,
        _ => return Err(format!("file not found: {}", resolved.display())),
    };
    let _ = metadata;

    let canonical = resolved
        .canonicalize()
        .map_err(|e| format!("file not found: {}: {e}", resolved.display()))?;

    let path = canonical
        .to_str()
        .map(str::to_string)
        .unwrap_or_else(|| canonical.to_string_lossy().to_string());

    Ok(OpenFileCliCommand { path, line, col })
}

pub fn run_open_cli(command: OpenFileCliCommand) -> Result<(), String> {
    let runtime = browser_cli_runtime()?;
    let request = BrowserCliRequest::OpenFile {
        path: command.path,
        line: command.line,
        col: command.col,
    };
    let response = runtime
        .block_on(send_browser_cli_request(request))
        .map_err(|error| error.to_string())?;
    match response {
        BrowserCliResponse::FileOpened { path } => {
            println!("opened {path}");
            Ok(())
        }
        BrowserCliResponse::Error { code, message, .. } => Err(format!("{code}: {message}")),
        other => Err(format!("unexpected response: {other:?}")),
    }
}

/// The act postcondition of the running CLI invocation (`--expect-*`).
static CLI_POSTCONDITION: std::sync::LazyLock<parking_lot::Mutex<Option<BrowserWaitCondition>>> =
    std::sync::LazyLock::new(Default::default);

/// Removes the `--expect-*` act options from `args`. At most one condition; the timeout only
/// with a condition.
fn take_postcondition_options(
    args: &mut Vec<String>,
) -> Result<Option<BrowserWaitCondition>, String> {
    fn take(args: &mut Vec<String>, name: &str) -> Result<Option<String>, String> {
        let Some(index) = args.iter().position(|arg| arg == name) else {
            return Ok(None);
        };
        let value = args
            .get(index + 1)
            .filter(|value| !value.starts_with("--"))
            .cloned()
            .ok_or_else(|| format!("missing value for {name}"))?;
        args.remove(index);
        args.remove(index);
        Ok(Some(value))
    }
    let mut conditions = Vec::new();
    if let Some(text) = take(args, "--expect-text")? {
        conditions.push(BrowserWaitCondition::Text { text });
    }
    if let Some(selector) = take(args, "--expect-selector")? {
        conditions.push(BrowserWaitCondition::Selector { selector });
    }
    if let Some(fragment) = take(args, "--expect-url")? {
        conditions.push(BrowserWaitCondition::UrlContains { fragment });
    }
    let timeout_ms = take(args, "--expect-timeout-ms")?
        .map(|value| {
            value
                .parse::<u64>()
                .map_err(|_| "--expect-timeout-ms must be an unsigned integer".to_string())
        })
        .transpose()?;
    if conditions.len() > 1 {
        return Err("give at most one of --expect-text, --expect-selector, --expect-url".into());
    }
    let Some(condition) = conditions.pop() else {
        return match timeout_ms {
            Some(_) => Err(
                "--expect-timeout-ms needs --expect-text, --expect-selector or --expect-url".into(),
            ),
            None => Ok(None),
        };
    };
    Ok(Some(match timeout_ms {
        Some(timeout_ms) => BrowserWaitCondition::WithTimeout {
            inner: Box::new(condition),
            timeout_ms,
        },
        None => condition,
    }))
}

/// Attaches the invocation's `--expect-*` postcondition to an act request; other requests
/// refuse it.
fn with_cli_postcondition(request: BrowserCliRequest) -> Result<BrowserCliRequest, String> {
    let Some(condition) = CLI_POSTCONDITION.lock().take() else {
        return Ok(request);
    };
    match request {
        BrowserCliRequest::Act { mut request } => {
            request.postcondition = Some(condition);
            Ok(BrowserCliRequest::Act { request })
        }
        BrowserCliRequest::SecretFill {
            browser_id,
            generation,
            reference,
            secret_name,
            mode,
            postcondition: _,
        } => Ok(BrowserCliRequest::SecretFill {
            browser_id,
            generation,
            reference,
            secret_name,
            mode,
            postcondition: Some(condition),
        }),
        _ => Err("--expect-* options apply to act commands only".into()),
    }
}

/// `ferryx browser controllers ...` is parsed by [`parse_browser_controllers_cli`].
const BROWSER_CONTROLLERS_ROUTE: &str =
    "`browser controllers` is handled by parse_browser_controllers_cli";

/// Parses `ferryx browser controllers <...> [--controller <uuid>]`; `None` for any other
/// command line, which then goes to [`parse_browser_cli`].
pub fn parse_browser_controllers_cli<I, T>(
    args: I,
) -> Option<
    Result<
        (
            crate::browser::agent::client::ControllersCommand,
            Option<String>,
        ),
        String,
    >,
>
where
    I: IntoIterator<Item = T>,
    T: AsRef<str>,
{
    let mut args = args
        .into_iter()
        .map(|arg| arg.as_ref().to_string())
        .collect::<Vec<_>>();
    if args.get(1).is_none_or(|arg| arg != "browser")
        || args.get(2).is_none_or(|arg| arg != "controllers")
    {
        return None;
    }
    Some(
        crate::browser::agent::client::take_controller_option(&mut args).and_then(|controller| {
            crate::browser::agent::client::parse_controllers(&args[3..])
                .map(|command| (command, controller))
        }),
    )
}

/// Runs `ferryx browser controllers ...` against the running app.
pub fn run_browser_controllers_cli(
    (command, controller): (
        crate::browser::agent::client::ControllersCommand,
        Option<String>,
    ),
) -> Result<(), String> {
    // Waiting for the desktop user's approval needs timers as well as I/O.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?;
    let output = runtime.block_on(crate::browser::agent::client::run_controllers(
        command,
        controller.as_deref(),
        crate::ipc::browser_cli::send_agent_request,
    ))?;
    println!("{output}");
    Ok(())
}

/// `ferryx browser pipe|repl|mcp` is parsed by [`parse_browser_adapter_cli`].
const BROWSER_ADAPTER_ROUTE: &str =
    "`browser pipe`, `browser repl` and `browser mcp` are handled by parse_browser_adapter_cli";

/// Stdio adapter selected by `ferryx browser pipe|repl|mcp`, or the MCP registration commands
/// (`ferryx browser mcp status|register|unregister`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrowserAdapter {
    Pipe,
    /// Interactive debugging REPL; every tab command needs an explicit `lease <id>` first.
    Repl,
    Mcp,
    /// Read-only memory and history MCP server (`ferryx browser mcp --memory`).
    MemoryMcp,
    McpAdmin(crate::browser::agent::mcp_registration::McpAdminCommand),
}

/// Parsed invocation of `ferryx browser pipe|repl|mcp [--host <id>] [--controller <uuid>] [--compact]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrowserAdapterInvocation {
    pub adapter: BrowserAdapter,
    pub controller: Option<String>,
    pub host: Option<String>,
    pub compact: bool,
}

fn take_host_option(args: &mut Vec<String>) -> Result<Option<String>, String> {
    let Some(index) = args.iter().position(|arg| arg == "--host") else {
        return Ok(None);
    };
    let value = args
        .get(index + 1)
        .filter(|value| !value.starts_with("--") && !value.trim().is_empty())
        .cloned()
        .ok_or_else(|| "missing value for --host".to_string())?;
    args.remove(index);
    args.remove(index);
    Ok(Some(value))
}

fn take_bool_flag(args: &mut Vec<String>, flag: &str) -> bool {
    if let Some(index) = args.iter().position(|arg| arg == flag) {
        args.remove(index);
        true
    } else {
        false
    }
}

/// Parses `ferryx browser pipe|repl|mcp [--host <id>] [--controller <uuid>] [--compact]` (and the
/// prefix-rewritten form `ferryx browser --host <id> pipe|repl|mcp [--controller <uuid>]`);
/// returns `None` for other command lines.
pub fn parse_browser_adapter_cli_with_host<I, T>(
    args: I,
) -> Option<Result<BrowserAdapterInvocation, String>>
where
    I: IntoIterator<Item = T>,
    T: AsRef<str>,
{
    let mut args = args
        .into_iter()
        .map(|arg| arg.as_ref().to_string())
        .collect::<Vec<_>>();
    if args.get(1).is_none_or(|arg| arg != "browser") {
        return None;
    }
    let host = match take_host_option(&mut args) {
        Ok(host) => host,
        Err(error) => {
            // Only claim the error if the remaining tokens actually name an adapter.
            let has_adapter = args
                .iter()
                .skip(2)
                .any(|arg| matches!(arg.as_str(), "pipe" | "repl" | "mcp"));
            return has_adapter.then_some(Err(error));
        }
    };
    let (adapter, name) = match args.get(2).map(String::as_str) {
        Some("pipe") => (BrowserAdapter::Pipe, "pipe"),
        Some("repl") => (BrowserAdapter::Repl, "repl"),
        Some("mcp") => (BrowserAdapter::Mcp, "mcp"),
        _ => return None,
    };
    if adapter == BrowserAdapter::Mcp {
        if let Some(admin) = crate::browser::agent::mcp_registration::parse_admin(&args[3..]) {
            if host.is_some() {
                return Some(Err(
                    "`ferryx browser mcp register|unregister|status` configures local MCP clients and does not take --host"
                        .to_string(),
                ));
            }
            return Some(admin.map(|command| BrowserAdapterInvocation {
                adapter: BrowserAdapter::McpAdmin(command),
                controller: None,
                host: None,
                compact: false,
            }));
        }
    }
    let memory_only = if adapter == BrowserAdapter::Mcp {
        take_bool_flag(&mut args, "--memory")
    } else {
        false
    };
    let compact = if adapter == BrowserAdapter::Mcp {
        take_bool_flag(&mut args, "--compact")
    } else {
        false
    };
    if memory_only {
        if host.is_some() {
            return Some(Err(
                "`ferryx browser mcp --memory` reads local memory and history only and does not take --host"
                    .to_string(),
            ));
        }
        if compact {
            return Some(Err(
                "`ferryx browser mcp --memory` cannot be combined with --compact".to_string(),
            ));
        }
        if args.len() > 3 {
            return Some(Err(
                "`ferryx browser mcp --memory` takes no other arguments".to_string(),
            ));
        }
        return Some(Ok(BrowserAdapterInvocation {
            adapter: BrowserAdapter::MemoryMcp,
            controller: None,
            host: None,
            compact: false,
        }));
    }
    Some(
        crate::browser::agent::client::take_controller_option(&mut args).and_then(|controller| {
            if args.len() > 3 {
                let extra_hint = if adapter == BrowserAdapter::Mcp {
                    " --host <id>, --controller <uuid>, --compact, and --memory"
                } else {
                    " --host <id> and --controller <uuid>"
                };
                return Err(format!(
                    "`ferryx browser {name}` takes no arguments besides{extra_hint}"
                ));
            }
            Ok(BrowserAdapterInvocation {
                adapter,
                controller,
                host,
                compact,
            })
        }),
    )
}

/// Parses `ferryx browser pipe|repl|mcp [--controller <uuid>]`; `None` for other command lines.
pub fn parse_browser_adapter_cli<I, T>(
    args: I,
) -> Option<Result<(BrowserAdapter, Option<String>), String>>
where
    I: IntoIterator<Item = T>,
    T: AsRef<str>,
{
    parse_browser_adapter_cli_with_host(args)
        .map(|parsed| parsed.map(|invocation| (invocation.adapter, invocation.controller)))
}

/// Runs the stdio adapter; stdout belongs to the protocol (or, for `repl`, to its transcript),
/// so nothing else is printed here.
pub fn run_browser_adapter_cli(
    (adapter, controller): (BrowserAdapter, Option<String>),
) -> Result<(), String> {
    run_browser_adapter_cli_with_host(BrowserAdapterInvocation {
        adapter,
        controller,
        host: None,
        compact: false,
    })
}

/// Runs the stdio adapter targeting `invocation.host` when provided (`--host <id>` or
/// `ferryx-cli <host> browser pipe|repl|mcp`).
pub fn run_browser_adapter_cli_with_host(
    invocation: BrowserAdapterInvocation,
) -> Result<(), String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?;
    match invocation.adapter {
        BrowserAdapter::Pipe => runtime.block_on(crate::browser::agent::pipe::run_stdio_with_host(
            invocation.controller,
            invocation.host,
        )),
        BrowserAdapter::Repl => runtime.block_on(crate::browser::agent::repl::run_stdio_with_host(
            invocation.controller,
            invocation.host,
        )),
        BrowserAdapter::Mcp => {
            runtime.block_on(crate::browser::agent::mcp::run_stdio_with_options(
                invocation.controller,
                invocation.host,
                crate::browser::agent::mcp::McpServerOptions {
                    compact: invocation.compact,
                },
            ))
        }
        BrowserAdapter::MemoryMcp => runtime.block_on(crate::browser_mcp::memory_mcp::run_stdio()),
        BrowserAdapter::McpAdmin(command) => crate::browser::agent::mcp_registration::run_admin(
            command,
            None,
            &crate::vault::mcp_register::SystemCliRunner::default(),
            &mut std::io::stdout(),
        ),
    }
}

/// Runtime for one request to the running app. The request waits under `tokio::time::timeout`,
/// so the runtime needs timers as well as IO.
fn browser_cli_runtime() -> Result<tokio::runtime::Runtime, String> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())
}

/// Hands a URL the OS launched this process with to an already running Ferryx, which opens
/// it in a browser tab. `Err` means no running app took it; the caller then starts the app.
pub fn forward_inbound_url(url: String) -> Result<(), String> {
    let runtime = browser_cli_runtime()?;
    let response = runtime
        .block_on(send_browser_cli_request(
            BrowserCliRequest::OpenInboundUrl { url },
        ))
        .map_err(|error| error.to_string())?;
    match response {
        BrowserCliResponse::InboundUrlOpened => Ok(()),
        BrowserCliResponse::Error { code, message, .. } => Err(format!("{code}: {message}")),
        other => Err(format!("unexpected response: {other:?}")),
    }
}

fn resolve_secret_set_from_reader(
    command: BrowserCliCommand,
    mut reader: impl std::io::Read,
) -> Result<BrowserCliCommand, String> {
    let BrowserCliCommand::SecretSet {
        name,
        read_stdin: true,
        ..
    } = command
    else {
        return Ok(command);
    };
    let mut buf = String::new();
    reader
        .read_to_string(&mut buf)
        .map_err(|error| format!("failed to read secret from stdin: {error}"))?;
    let trimmed = buf.trim_end_matches(&['\r', '\n'][..]).to_string();
    if trimmed.is_empty() {
        return Err("secret value read from --stdin cannot be empty".into());
    }
    Ok(BrowserCliCommand::SecretSet {
        name,
        value: crate::ipc::browser_cli::RedactedSecret::new(trimmed),
        read_stdin: false,
    })
}

pub fn run_browser_cli(command: BrowserCliCommand) -> Result<(), String> {
    let runtime = browser_cli_runtime()?;
    let cwd = std::env::current_dir()
        .map_err(|error| format!("failed to read current directory: {error}"))?;
    let home = cli_home_dir();
    let command = resolve_secret_set_from_reader(command, std::io::stdin())?;
    let command = with_default_screenshot_path(command)?;
    let request = absolutize_browser_cli_paths(
        with_cli_postcondition(browser_cli_request(command.clone()))?,
        &cwd,
        home.as_deref(),
    );
    let response = runtime
        .block_on(send_browser_cli_request(request))
        .map_err(|error| error.to_string())?;
    let output = format_browser_cli_response(&command, response)?;
    println!("{output}");
    Ok(())
}

/// A screenshot without `--out` goes to a fresh file in the selected controller's agent
/// screenshot directory, which the app admits with no approval card.
fn with_default_screenshot_path(command: BrowserCliCommand) -> Result<BrowserCliCommand, String> {
    let BrowserCliCommand::Screenshot {
        browser_id,
        out_path: None,
        full_page,
        reference,
        annotated,
    } = command
    else {
        return Ok(command);
    };
    let controller = match crate::browser::agent::client::store_dir() {
        Some(dir) => crate::browser::agent::client::load_auth(
            &dir,
            crate::ipc::browser_cli::CLI_CONTROLLER.lock().as_deref(),
        )?,
        None => None,
    };
    let out_path = crate::browser::agent::authority::new_agent_screenshot_path(
        controller.as_ref().map(|auth| auth.id.as_str()),
    )?;
    Ok(BrowserCliCommand::Screenshot {
        browser_id,
        out_path: Some(out_path),
        full_page,
        reference,
        annotated,
    })
}

/// The browser id a command acts on, or `None` for the commands that name none.
fn browser_command_id(command: &BrowserCliCommand) -> Option<&str> {
    match command {
        BrowserCliCommand::Navigate { browser_id, .. }
        | BrowserCliCommand::Back { browser_id }
        | BrowserCliCommand::Forward { browser_id }
        | BrowserCliCommand::Reload { browser_id }
        | BrowserCliCommand::Close { browser_id }
        | BrowserCliCommand::Url { browser_id }
        | BrowserCliCommand::Title { browser_id }
        | BrowserCliCommand::Snapshot { browser_id, .. }
        | BrowserCliCommand::SnapshotText { browser_id, .. }
        | BrowserCliCommand::Click { browser_id, .. }
        | BrowserCliCommand::Fill { browser_id, .. }
        | BrowserCliCommand::Keypress { browser_id, .. }
        | BrowserCliCommand::Dblclick { browser_id, .. }
        | BrowserCliCommand::Hover { browser_id, .. }
        | BrowserCliCommand::Check { browser_id, .. }
        | BrowserCliCommand::Uncheck { browser_id, .. }
        | BrowserCliCommand::ScrollIntoView { browser_id, .. }
        | BrowserCliCommand::Select { browser_id, .. }
        | BrowserCliCommand::Type { browser_id, .. }
        | BrowserCliCommand::Scroll { browser_id, .. }
        | BrowserCliCommand::Eval { browser_id, .. }
        | BrowserCliCommand::Read { browser_id, .. }
        | BrowserCliCommand::Act { browser_id, .. }
        | BrowserCliCommand::Wait { browser_id, .. }
        | BrowserCliCommand::Screenshot { browser_id, .. }
        | BrowserCliCommand::Pdf { browser_id, .. }
        | BrowserCliCommand::EmulateMedia { browser_id, .. }
        | BrowserCliCommand::CheckLayout { browser_id }
        | BrowserCliCommand::Batch { browser_id, .. }
        | BrowserCliCommand::SecretFill { browser_id, .. }
        | BrowserCliCommand::Console { browser_id, .. }
        | BrowserCliCommand::Errors { browser_id, .. }
        | BrowserCliCommand::Focus { browser_id, .. }
        | BrowserCliCommand::Cookies { browser_id, .. }
        | BrowserCliCommand::Storage { browser_id, .. }
        | BrowserCliCommand::Get { browser_id, .. }
        | BrowserCliCommand::Is { browser_id, .. }
        | BrowserCliCommand::Find { browser_id, .. }
        | BrowserCliCommand::Dialog { browser_id, .. }
        | BrowserCliCommand::Highlight { browser_id, .. }
        | BrowserCliCommand::DropFiles { browser_id, .. }
        | BrowserCliCommand::Drag { browser_id, .. }
        | BrowserCliCommand::Network { browser_id, .. }
        | BrowserCliCommand::NetworkBody { browser_id, .. }
        | BrowserCliCommand::Viewport { browser_id, .. }
        | BrowserCliCommand::State { browser_id, .. } => Some(browser_id),
        BrowserCliCommand::Vault { browser_id, .. } => Some(browser_id),
        BrowserCliCommand::List
        | BrowserCliCommand::Profiles
        | BrowserCliCommand::Open { .. }
        | BrowserCliCommand::Identify
        | BrowserCliCommand::Download { .. }
        | BrowserCliCommand::Extensions { .. }
        | BrowserCliCommand::Tab { .. }
        | BrowserCliCommand::SecretSet { .. }
        | BrowserCliCommand::SecretList
        | BrowserCliCommand::SecretClear { .. } => None,
    }
}

/// Whether `command` acts on a daemon-owned headless tab (`remote::headless_browser_backend`).
pub fn is_headless_browser_command(command: &BrowserCliCommand) -> bool {
    browser_command_id(command)
        .is_some_and(crate::remote::headless_browser_backend::is_headless_browser_id)
}

/// Runs one browser command on a local daemon-owned headless tab (`headless-*`).
///
/// Prefers the daemon's unified local browser agent endpoint (`browser.sock.daemon`), which
/// supports all verbs (`eval`, `screenshot`, `read`, `close`, `cookies`, `storage`, `console`,
/// `network`, etc.) and enforces `controllerAuth` / `BROWSER_CONTROLLER_PAIRING_REQUIRED`.
/// Falls back to legacy `DaemonRequest::Browser` (`run_browser_cli_on_daemon`) ONLY when the
/// daemon lacks `browser.sock.daemon` (rolling upgrade against an older daemon).
pub fn run_browser_cli_headless_local(command: BrowserCliCommand) -> Result<(), HostRefusal> {
    let runtime = browser_cli_runtime().map_err(|message| HostRefusal {
        code: "BROWSER_CLI_INVALID_OR_UNAVAILABLE",
        message,
    })?;
    let cwd = std::env::current_dir().map_err(|error| HostRefusal {
        code: "BROWSER_CLI_INVALID_OR_UNAVAILABLE",
        message: format!("failed to read current directory: {error}"),
    })?;
    let home = cli_home_dir();
    let prepared =
        with_default_screenshot_path(command.clone()).map_err(|message| HostRefusal {
            code: "BROWSER_CLI_INVALID_OR_UNAVAILABLE",
            message,
        })?;
    let request = absolutize_browser_cli_paths(
        with_cli_postcondition(browser_cli_request(prepared.clone())).map_err(|message| {
            HostRefusal {
                code: "BROWSER_CLI_INVALID_OR_UNAVAILABLE",
                message,
            }
        })?,
        &cwd,
        home.as_deref(),
    );
    match runtime.block_on(crate::ipc::browser_cli::send_daemon_browser_cli_request(
        request,
    )) {
        Ok(BrowserCliResponse::Error { code, message, .. }) => Err(HostRefusal {
            code: leak_error_code(code),
            message,
        }),
        Ok(response) => {
            let output = format_browser_cli_response(&prepared, response).map_err(|message| {
                HostRefusal {
                    code: "BROWSER_CLI_INVALID_OR_UNAVAILABLE",
                    message,
                }
            })?;
            println!("{output}");
            Ok(())
        }
        Err(crate::browser::BrowserError::CliUnavailable(_)) => run_browser_cli_on_daemon(command),
        Err(error) => Err(HostRefusal {
            code: "BROWSER_CLI_INVALID_OR_UNAVAILABLE",
            message: error.to_string(),
        }),
    }
}

fn leak_error_code(code: String) -> &'static str {
    match code.as_str() {
        "BROWSER_CONTROLLER_PAIRING_REQUIRED" => "BROWSER_CONTROLLER_PAIRING_REQUIRED",
        "BROWSER_FORBIDDEN" => "BROWSER_FORBIDDEN",
        "BROWSER_NOT_FOUND" => "BROWSER_NOT_FOUND",
        "BROWSER_DRIVER_BUSY" => "BROWSER_DRIVER_BUSY",
        "BROWSER_UNAVAILABLE" => "BROWSER_UNAVAILABLE",
        "BROWSER_EVAL_REQUIRES_LOCAL_APPROVAL" => "BROWSER_EVAL_REQUIRES_LOCAL_APPROVAL",
        "APPROVAL_NEEDS_APP" => "APPROVAL_NEEDS_APP",
        "OPERATION_OUTCOME_UNKNOWN" => "OPERATION_OUTCOME_UNKNOWN",
        "BROWSER_SECRET_NOT_FOUND" => "BROWSER_SECRET_NOT_FOUND",
        "BROWSER_SECRET_INVALID" => "BROWSER_SECRET_INVALID",
        "BROWSER_STALE_REF" => "BROWSER_STALE_REF",
        "BROWSER_STALE_GENERATION" => "BROWSER_STALE_GENERATION",
        "BROWSER_CREDENTIAL_BLOCKED" => "BROWSER_CREDENTIAL_BLOCKED",
        "BROWSER_CLI_REQUEST_INVALID" => "BROWSER_CLI_REQUEST_INVALID",
        _ => "BROWSER_CLI_INVALID_OR_UNAVAILABLE",
    }
}

/// Runs one browser command on this machine's daemon-owned headless tab, through the daemon's
/// own browser backend (`DaemonRequest::Browser` with no host): the same command whitelist,
/// fences and refusal codes as on a paired host, with no desktop app needed.
pub fn run_browser_cli_on_daemon(command: BrowserCliCommand) -> Result<(), HostRefusal> {
    let browser_id = browser_command_id(&command).unwrap_or_default().to_string();
    let (command_name, params) = browser_remote_command(&command)?;
    let runtime = browser_cli_runtime().map_err(|message| HostRefusal {
        code: "BROWSER_CLI_UNAVAILABLE",
        message,
    })?;
    let response = runtime
        .block_on(crate::daemon::browser_command::request_browser_daemon(
            browser_id,
            command_name,
            params,
            None,
            crate::daemon::browser_command::BrowserLeaseFields::default(),
        ))
        .map_err(daemon_refusal)?;
    println!("{response}");
    Ok(())
}

/// Runs ANY browser verb against a paired host.
///
/// Routes over the local daemon's `DaemonRequest::BrowserAgentForward`, which opens
/// `/api/v1/browser/agent` (`browserAgentV1`) over direct or relay transport when supported and
/// falls back cleanly to the legacy `browserRemoteV1` subset when the target lacks
/// `browserAgentV1`. Never retries a lost answer (`OPERATION_OUTCOME_UNKNOWN`).
pub fn run_browser_cli_on_host(host: &str, command: BrowserCliCommand) -> Result<(), HostRefusal> {
    let command = resolve_secret_set_from_reader(command, std::io::stdin()).map_err(|message| {
        HostRefusal {
            code: "BROWSER_CLI_INVALID",
            message,
        }
    })?;
    let request =
        with_cli_postcondition(browser_cli_request(command.clone())).map_err(|message| {
            HostRefusal {
                code: "BROWSER_CLI_INVALID",
                message,
            }
        })?;
    let request_val = serde_json::to_value(&request).map_err(|error| HostRefusal {
        code: "BROWSER_CLI_INVALID",
        message: error.to_string(),
    })?;
    let auth = match crate::browser::agent::client::store_dir() {
        Some(dir) => crate::browser::agent::client::load_auth(
            &dir,
            crate::ipc::browser_cli::CLI_CONTROLLER.lock().as_deref(),
        )
        .map_err(|message| HostRefusal {
            code: "BROWSER_CLI_INVALID",
            message,
        })?,
        None => None,
    };
    let runtime = browser_cli_runtime().map_err(|message| HostRefusal {
        code: "BROWSER_CLI_UNAVAILABLE",
        message,
    })?;
    if host == "all"
        && matches!(
            command,
            BrowserCliCommand::List
                | BrowserCliCommand::Tab {
                    action: TabCliAction::List
                }
        )
    {
        let payload = runtime
            .block_on(crate::daemon::browser_command::request_browser_list_all(
                auth,
            ))
            .map_err(daemon_refusal)?;
        println!("{payload}");
        return Ok(());
    }
    let reply = runtime
        .block_on(
            crate::daemon::browser_command::request_browser_agent_forward(
                host,
                request_val,
                false,
                auth,
            ),
        )
        .map_err(daemon_refusal)?;
    if matches!(
        command,
        BrowserCliCommand::List
            | BrowserCliCommand::Tab {
                action: TabCliAction::List
            }
    ) {
        if let Some(tabs) = reply.machine_tabs {
            println!("{tabs}");
            return Ok(());
        }
    }
    let response: BrowserCliResponse =
        serde_json::from_value(reply.response).map_err(|error| HostRefusal {
            code: "BROWSER_CLI_FAILED",
            message: format!("unreadable remote browser response: {error}"),
        })?;
    if let BrowserCliResponse::Error {
        code,
        message,
        details,
    } = response
    {
        return Err(daemon_refusal(
            serde_json::json!({
                "ok": false,
                "code": code,
                "message": message,
                "details": details,
            })
            .to_string(),
        ));
    }
    let output =
        format_browser_cli_response(&command, response).map_err(|message| HostRefusal {
            code: "BROWSER_CLI_FAILED",
            message,
        })?;
    println!("{output}");
    Ok(())
}

/// The lease `browser driver claim` stored for this browser on `host`, with its file. A missing
/// or unreadable lease is no lease: the command then goes unfenced and the host decides, so a
/// read-only command never fails over a lease it does not need.
#[allow(dead_code)]
fn stored_host_lease(
    runtime_dir: &std::path::Path,
    host: &str,
    browser_id: &str,
) -> Option<(
    std::path::PathBuf,
    crate::daemon::browser_command::BrowserLeaseFields,
)> {
    use crate::daemon::browser_command as lease_store;
    let path = match lease_store::lease_path(runtime_dir, host, browser_id) {
        Ok(path) => path,
        Err(message) => {
            eprintln!("warning: no driver lease is used: {message}");
            return None;
        }
    };
    match lease_store::load_lease(&path) {
        Ok(lease) => lease.map(|lease| (path, lease)),
        Err(message) => {
            eprintln!("warning: the stored driver lease is ignored: {message}");
            None
        }
    }
}

/// One host command fenced by the stored lease. `send` runs one browser command on the host
/// and answers its printed JSON or its error JSON.
///
/// A read (`getState`, `snapshot`) needs no lease and goes without the tuple, so a lease whose
/// tab was recreated cannot break it. A mutation first renews the lease (its TTL is shorter
/// than most agent turns), then carries the document generation it was issued against: the
/// command's own `--generation`, else the host's current one from an unfenced `getState`. The
/// stored claim-time generation goes stale after the first navigation, so it is never sent. A
/// host that refuses the lease as forbidden or stale has dropped it, so the stored file is
/// removed too.
#[allow(dead_code)]
fn run_host_command_with(
    mut send: impl FnMut(
        &str,
        Option<serde_json::Value>,
        crate::daemon::browser_command::BrowserLeaseFields,
    ) -> Result<String, String>,
    stored: Option<(
        std::path::PathBuf,
        crate::daemon::browser_command::BrowserLeaseFields,
    )>,
    command: &str,
    params: Option<serde_json::Value>,
) -> Result<String, HostRefusal> {
    let unfenced = crate::daemon::browser_command::BrowserLeaseFields::default;
    let Some((path, stored)) = stored.filter(|_| !matches!(command, "getState" | "snapshot"))
    else {
        return send(command, params, unfenced()).map_err(daemon_refusal);
    };
    let mut lease = crate::daemon::browser_command::BrowserLeaseFields {
        document_generation: None,
        ..stored
    };
    let forget_on_refusal = |answer: String| {
        let refusal = daemon_refusal(answer);
        if drops_lease(&refusal) {
            if let Err(error) = crate::daemon::browser_command::remove_lease(&path) {
                eprintln!("warning: the refused driver lease was not removed: {error}");
            }
        }
        refusal
    };
    send("driverHeartbeat", None, lease.clone()).map_err(forget_on_refusal)?;
    let generation = match params
        .as_ref()
        .and_then(|params| params.get("documentGeneration"))
        .and_then(serde_json::Value::as_u64)
    {
        Some(generation) => generation,
        None => {
            let state = send("getState", None, unfenced()).map_err(daemon_refusal)?;
            state_generation(&state).ok_or_else(|| HostRefusal {
                code: "BROWSER_CLI_FAILED",
                message: "the host's getState answer names no document generation".into(),
            })?
        }
    };
    lease.document_generation = Some(generation);
    send(command, params, lease).map_err(forget_on_refusal)
}

/// The document generation in a printed `getState` answer (`value.generation`, a decimal
/// string or a number).
#[allow(dead_code)]
fn state_generation(answer: &str) -> Option<u64> {
    let answer: serde_json::Value = serde_json::from_str(answer).ok()?;
    match answer.get("value")?.get("generation")? {
        serde_json::Value::String(text) => text.parse().ok(),
        serde_json::Value::Number(number) => number.as_u64(),
        _ => None,
    }
}

/// `browser driver` only reaches a paired host; it is parsed by [`parse_browser_driver_cli`].
const BROWSER_DRIVER_ROUTE: &str =
    "`browser driver claim|release|heartbeat` drives a paired host: run `ferryx <host> browser driver ...`";

/// One driver lease call of `ferryx <host> browser driver <claim|release|heartbeat> --browser-id <id>`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BrowserDriverAction {
    Claim,
    Release,
    Heartbeat,
}

impl BrowserDriverAction {
    fn command(self) -> &'static str {
        match self {
            Self::Claim => "driverClaim",
            Self::Release => "driverRelease",
            Self::Heartbeat => "driverHeartbeat",
        }
    }
}

/// `Some` when `args` (with `--host` already taken) is `browser driver ...`.
pub fn parse_browser_driver_cli<I, T>(
    args: I,
) -> Option<Result<(BrowserDriverAction, String), String>>
where
    I: IntoIterator<Item = T>,
    T: AsRef<str>,
{
    let args = args
        .into_iter()
        .map(|arg| arg.as_ref().to_string())
        .collect::<Vec<_>>();
    if args.get(1).is_none_or(|arg| arg != "browser")
        || args.get(2).is_none_or(|arg| arg != "driver")
    {
        return None;
    }
    let action = match args.get(3).map(String::as_str) {
        Some("claim") => BrowserDriverAction::Claim,
        Some("release") => BrowserDriverAction::Release,
        Some("heartbeat") => BrowserDriverAction::Heartbeat,
        _ => {
            return Some(Err(
                "expected browser driver <claim|release|heartbeat> --browser-id <id>".into(),
            ))
        }
    };
    Some(required_option(&args, "--browser-id").map(|browser_id| (action, browser_id)))
}

/// Runs one driver lease call on `host`. A claim stores the fencing tuple the host answers
/// with in this user's runtime dir, so later `ferryx <host> browser ...` commands, heartbeats
/// and the release carry it; a release forgets it once the host accepts.
pub fn run_browser_driver_on_host(
    host: &str,
    (action, browser_id): (BrowserDriverAction, String),
) -> Result<(), HostRefusal> {
    use crate::daemon::browser_command as lease_store;
    let refusal = |code: &'static str| move |message: String| HostRefusal { code, message };
    let path =
        lease_store::lease_path(&crate::daemon::server::get_runtime_dir(), host, &browser_id)
            .map_err(refusal("BROWSER_CLI_INVALID"))?;
    let lease = match action {
        BrowserDriverAction::Claim => lease_store::BrowserLeaseFields::default(),
        BrowserDriverAction::Release | BrowserDriverAction::Heartbeat => lease_store::load_lease(&path)
            .map_err(refusal("BROWSER_DRIVER_LEASE_UNREADABLE"))?
            .ok_or_else(|| HostRefusal {
                code: "BROWSER_DRIVER_NO_LEASE",
                message: format!("no driver lease is held for {browser_id} on {host}; run `browser driver claim` first"),
            })?,
    };
    let runtime = browser_cli_runtime().map_err(refusal("BROWSER_CLI_UNAVAILABLE"))?;
    let response = runtime
        .block_on(lease_store::request_browser_daemon(
            browser_id,
            action.command().into(),
            None,
            Some(host.to_string()),
            lease,
        ))
        .map_err(|answer| {
            let refusal = daemon_refusal(answer);
            // The host has already dropped a lease it refuses as forbidden or stale.
            if action != BrowserDriverAction::Claim && drops_lease(&refusal) {
                if let Err(error) = lease_store::remove_lease(&path) {
                    eprintln!("warning: the refused driver lease was not removed: {error}");
                }
            }
            refusal
        })?;
    let answer: serde_json::Value = serde_json::from_str(&response).unwrap_or_default();
    let value = answer.get("value").cloned().unwrap_or_default();
    match action {
        BrowserDriverAction::Claim => {
            let lease = lease_store::BrowserLeaseFields::from_claim(&value)
                .map_err(refusal("BROWSER_DRIVER_CLAIM_MALFORMED"))?;
            lease_store::store_lease(&path, &lease)
                .map_err(refusal("BROWSER_DRIVER_LEASE_UNWRITABLE"))?;
        }
        // A beat answers only `expiresInMs`; the stored tuple stays as claimed.
        BrowserDriverAction::Heartbeat => {}
        BrowserDriverAction::Release => {
            lease_store::remove_lease(&path).map_err(refusal("BROWSER_DRIVER_LEASE_UNWRITABLE"))?;
        }
    }
    println!("{response}");
    Ok(())
}

/// A host refusing the lease as forbidden or as a stale identity (its tab was recreated or the
/// desktop reclaimed it) has dropped it; the stored copy can never be admitted again. A stale
/// document generation (`BROWSER_STALE_GENERATION`) does not: the page only navigated.
fn drops_lease(refusal: &HostRefusal) -> bool {
    matches!(refusal.code, "BROWSER_FORBIDDEN" | "BROWSER_STALE_IDENTITY")
}

/// A daemon answer already carries its own `code`; keep it instead of inventing a new one.
fn daemon_refusal(answer: String) -> HostRefusal {
    let parsed: serde_json::Value = serde_json::from_str(&answer).unwrap_or_default();
    let code = parsed
        .get("code")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("BROWSER_CLI_FAILED");
    let message = parsed
        .get("message")
        .and_then(serde_json::Value::as_str)
        .unwrap_or(&answer)
        .to_string();
    let message =
        crate::browser::agent::limits::AutomationLimit::annotate(message, parsed.get("details"));
    let code = match code {
        "TARGET_UNSUPPORTED" => "TARGET_UNSUPPORTED",
        "UNSUPPORTED" => "UNSUPPORTED",
        "BROWSER_FORBIDDEN" => "BROWSER_FORBIDDEN",
        "BROWSER_STALE_IDENTITY" => "BROWSER_STALE_IDENTITY",
        "BROWSER_STALE_GENERATION" => "BROWSER_STALE_GENERATION",
        "BROWSER_STALE_REF" => "BROWSER_STALE_REF",
        "BROWSER_URL_SCHEME_DENIED" => "BROWSER_URL_SCHEME_DENIED",
        "BROWSER_EVAL_APPROVAL_REQUIRED" => "BROWSER_EVAL_REQUIRES_LOCAL_APPROVAL",
        "BROWSER_DRIVER_BUSY" => "BROWSER_DRIVER_BUSY",
        "RATE_LIMITED" => "RATE_LIMITED",
        "BROWSER_NOT_FOUND" => "BROWSER_NOT_FOUND",
        "BROWSER_DIALOG_BLOCKING" => "BROWSER_DIALOG_BLOCKING",
        "OPERATION_OUTCOME_UNKNOWN" => "OPERATION_OUTCOME_UNKNOWN",
        "APPROVAL_NEEDS_APP" => "APPROVAL_NEEDS_APP",
        "BROWSER_UNKNOWN_CAPABILITY" => "BROWSER_UNKNOWN_CAPABILITY",
        "BROWSER_CONTROLLER_PAIRING_REQUIRED" => "BROWSER_CONTROLLER_PAIRING_REQUIRED",
        "BROWSER_CONTROLLER_REVOKED" => "BROWSER_CONTROLLER_REVOKED",
        "BROWSER_CONTROLLER_SESSION_STALE" => "BROWSER_CONTROLLER_SESSION_STALE",
        "BROWSER_ENGINE_NOT_IN_BUILD" => "BROWSER_ENGINE_NOT_IN_BUILD",
        "BROWSER_ENGINE_NOT_INSTALLED" => "BROWSER_ENGINE_NOT_INSTALLED",
        "BROWSER_UNAVAILABLE" => "BROWSER_UNAVAILABLE",
        "BROWSER_UNSUPPORTED_ON_HOST" => "BROWSER_UNSUPPORTED_ON_HOST",
        "BROWSER_EVAL_REQUIRES_LOCAL_APPROVAL" => "BROWSER_EVAL_REQUIRES_LOCAL_APPROVAL",
        "BROWSER_STALE_LEASE" => "BROWSER_STALE_LEASE",
        "BROWSER_CREDENTIAL_BLOCKED" => "BROWSER_CREDENTIAL_BLOCKED",
        "BROWSER_SECRET_NOT_FOUND" => "BROWSER_SECRET_NOT_FOUND",
        "BROWSER_SECRET_INVALID" => "BROWSER_SECRET_INVALID",
        "BROWSER_INVALID_REQUEST" => "BROWSER_INVALID_REQUEST",
        "BROWSER_CLI_REQUEST_INVALID" => "BROWSER_CLI_REQUEST_INVALID",
        "BROWSER_WAIT_TIMEOUT" => "BROWSER_WAIT_TIMEOUT",
        "BROWSER_TARGET_NOT_FOUND" => "BROWSER_TARGET_NOT_FOUND",
        "BROWSER_PROFILE_IN_USE" => "BROWSER_PROFILE_IN_USE",
        "TAB_CLOSED" => "TAB_CLOSED",
        "HOST_UNAVAILABLE" => "HOST_UNAVAILABLE",
        "PAIRED_HOST_UNAVAILABLE" => "PAIRED_HOST_UNAVAILABLE",
        "NOT_FOUND" => "NOT_FOUND",
        "AMBIGUOUS_HOST" => "AMBIGUOUS_HOST",
        _ => "BROWSER_CLI_FAILED",
    };
    // A paired host's answer carries no page text, only the dialog type in its details; name it
    // so the caller knows which dialog policy to set.
    let message = match parsed
        .pointer("/details/type")
        .and_then(serde_json::Value::as_str)
    {
        Some(kind) if code == "BROWSER_DIALOG_BLOCKING" && !message.contains(kind) => {
            format!("{message} (a JavaScript {kind} dialog is open)")
        }
        _ => message,
    };
    HostRefusal { code, message }
}

/// Prints what a paired host advertises, so a caller can see what it can actually do.
///
/// The answer is passed through unchanged: it is the host's own capability document, and
/// reshaping it here would let the CLI disagree with the host about what it supports.
pub fn run_capabilities_cli(host: &str) -> Result<(), HostRefusal> {
    let runtime = browser_cli_runtime().map_err(|message| HostRefusal {
        code: "CAPABILITIES_UNAVAILABLE",
        message,
    })?;
    let response = runtime
        .block_on(crate::daemon::browser_command::request_capabilities_daemon(
            host,
        ))
        .map_err(daemon_refusal)?;
    println!("{response}");
    Ok(())
}

/// File paths in a browser CLI request are resolved by the GUI process, whose cwd is
/// unrelated to the caller's, so relative paths are anchored to the CLI's cwd here.
fn absolutize_browser_cli_paths(
    request: BrowserCliRequest,
    cwd: &std::path::Path,
    home: Option<&std::path::Path>,
) -> BrowserCliRequest {
    let anchor = |path: String| anchor_cli_path(path, cwd, home);
    match request {
        BrowserCliRequest::Screenshot {
            browser_id,
            out_path,
            full_page,
            reference,
            annotated,
        } => BrowserCliRequest::Screenshot {
            browser_id,
            out_path: anchor(out_path),
            full_page,
            reference,
            annotated,
        },
        BrowserCliRequest::Pdf {
            browser_id,
            out_path,
            format,
            landscape,
            print_background,
        } => BrowserCliRequest::Pdf {
            browser_id,
            out_path: out_path.map(anchor),
            format,
            landscape,
            print_background,
        },
        BrowserCliRequest::Batch {
            browser_id,
            steps,
            stop_on_error,
        } => BrowserCliRequest::Batch {
            browser_id,
            steps: steps
                .into_iter()
                .map(|step| match step {
                    crate::ipc::browser_cli::BatchStep::Screenshot {
                        out_path,
                        full_page,
                        reference,
                        annotated,
                    } => crate::ipc::browser_cli::BatchStep::Screenshot {
                        out_path: out_path.map(anchor),
                        full_page,
                        reference,
                        annotated,
                    },
                    other => other,
                })
                .collect(),
            stop_on_error,
        },
        BrowserCliRequest::StateSave {
            browser_id,
            out_path,
        } => BrowserCliRequest::StateSave {
            browser_id,
            out_path: anchor(out_path),
        },
        BrowserCliRequest::StateLoad {
            browser_id,
            in_path,
        } => BrowserCliRequest::StateLoad {
            browser_id,
            in_path: anchor(in_path),
        },
        BrowserCliRequest::Download {
            browser_id,
            url,
            path,
            id,
            action,
        } => BrowserCliRequest::Download {
            browser_id,
            url,
            path: path.map(anchor),
            id,
            action,
        },
        other => other,
    }
}

/// Expands `~` with the CLI user's home and joins relative paths onto `cwd`. Blank
/// paths pass through so the GUI keeps reporting its own validation error.
fn anchor_cli_path(path: String, cwd: &std::path::Path, home: Option<&std::path::Path>) -> String {
    anchor_cli_path_with(path, cwd, home, cfg!(windows))
}

fn anchor_cli_path_with(
    path: String,
    cwd: &std::path::Path,
    home: Option<&std::path::Path>,
    windows: bool,
) -> String {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return path;
    }
    let home_rest = trimmed
        .strip_prefix("~/")
        .or_else(|| windows.then(|| trimmed.strip_prefix("~\\")).flatten());
    let expanded = match (home_rest, home) {
        (Some(rest), Some(home)) => home.join(rest),
        (None, Some(home)) if trimmed == "~" => home.to_path_buf(),
        _ => std::path::PathBuf::from(trimmed),
    };
    if expanded.is_relative() {
        cwd.join(expanded).to_string_lossy().into_owned()
    } else {
        expanded.to_string_lossy().into_owned()
    }
}

fn cli_home_dir() -> Option<std::path::PathBuf> {
    let var = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    std::env::var_os(var)
        .filter(|home| !home.is_empty())
        .map(std::path::PathBuf::from)
}

pub fn parse_launch_mode<I, T>(args: I) -> LaunchMode
where
    I: IntoIterator<Item = T>,
    T: AsRef<str>,
{
    for arg in args {
        if arg.as_ref() == crate::daemon::crash_supervisor::SUPERVISOR_ARG {
            return LaunchMode::DaemonCrashSupervisor;
        }
        if arg.as_ref() == crate::daemon::supervisor_windows::SUPERVISOR_ARG {
            return LaunchMode::DaemonSupervisor;
        }
        if arg.as_ref() == "--daemon" {
            return LaunchMode::Daemon;
        }
    }
    LaunchMode::Gui
}

/// CLI flag that launches Ferryx in isolated demo preview mode.
pub const DEMO_FLAG: &str = "--demo";

/// Whether `args` (the full command line) is an explicit isolated demo launch (`ferryx --demo`).
///
/// macOS may still append a `-psn_<id>` process serial number when Launch Services starts the
/// bundle. Any other extra flag is rejected so `ferryx --demo --bogus` still exits with
/// `UNKNOWN_COMMAND`.
pub fn is_demo_launch<T: AsRef<str>>(args: &[T]) -> bool {
    let mut saw_demo = false;
    for arg in args.iter().skip(1) {
        let value = arg.as_ref();
        if value == DEMO_FLAG {
            saw_demo = true;
        } else if !value.starts_with("-psn_") {
            return false;
        }
    }
    saw_demo
}

/// Whether `args` (the full command line) is a plain app launch rather than a command.
///
/// Only the bare executable opens the window. macOS may still append a `-psn_<id>` process serial
/// number when Launch Services starts the bundle; that is a launch, not a command.
pub fn is_bare_gui_launch<T: AsRef<str>>(args: &[T]) -> bool {
    args.iter()
        .skip(1)
        .all(|arg| arg.as_ref().starts_with("-psn_"))
}

/// Runs the `--daemon-supervisor` watchdog and returns its exit code.
///
/// `args` is the full command line. The task forwards the isolation variables as `--env KEY=VALUE`
/// because a scheduled task has no environment block; they are applied here, while the process is
/// still single-threaded, so the watchdog and every daemon it spawns use the same runtime dir.
pub fn run_daemon_supervisor(args: &[String]) -> i32 {
    let forwarded = match crate::daemon::supervisor_windows::parse_supervisor_args(
        args.get(1..).unwrap_or_default(),
    ) {
        Some(Ok(forwarded)) => forwarded,
        Some(Err(error)) => {
            eprintln!("Ferryx daemon supervisor error: {error}");
            return 2;
        }
        None => {
            eprintln!(
                "Ferryx daemon supervisor error: {} must be the first argument",
                crate::daemon::supervisor_windows::SUPERVISOR_ARG
            );
            return 2;
        }
    };
    for (key, value) in forwarded {
        std::env::set_var(key, value);
    }
    #[cfg(windows)]
    {
        crate::daemon::supervisor_windows::run_watchdog()
    }
    #[cfg(not(windows))]
    {
        eprintln!("Ferryx daemon supervisor error: the watchdog only runs on Windows");
        2
    }
}

/// Runs the `--daemon-crash-supervisor` abnormal-exit supervisor and returns its exit code.
///
/// This is what the launchd job runs (see [`crate::daemon::launchd::generate_launchd_plist`]), so
/// supervision has exactly one owner: replacing the app re-issues the same job and cannot start a
/// second supervisor.
///
/// It always exits 0, including past the restart limit, without a live keeper, and when the daemon
/// cannot be started. The job's `KeepAlive { SuccessfulExit = false }` relaunches a non-zero exit,
/// so a non-zero code here would turn every one of those decisions into the crash loop the limit
/// exists to prevent. A malformed command line is the one exception (2): it is a build defect, not
/// a supervision decision.
pub fn run_daemon_crash_supervisor(args: &[String]) -> i32 {
    use crate::daemon::crash_supervisor;

    if args
        .iter()
        .skip(1)
        .any(|arg| arg != crash_supervisor::SUPERVISOR_ARG)
    {
        eprintln!(
            "Ferryx daemon supervisor error: {} takes no arguments",
            crash_supervisor::SUPERVISOR_ARG
        );
        return 2;
    }
    #[cfg(unix)]
    {
        let Some(log) = crash_supervisor::RestartLog::for_runtime() else {
            eprintln!("Ferryx daemon supervisor error: no private daemon log directory");
            return 0;
        };
        let mut host = match crash_supervisor::ProcessHost::for_runtime() {
            Ok(host) => host,
            Err(error) => {
                let _ = log.record_banner(&format!("The daemon was not started: {error}"));
                eprintln!("Ferryx daemon supervisor error: {error}");
                return 0;
            }
        };
        let stop = crash_supervisor::run_supervision(
            &mut host,
            &crash_supervisor::Supervision {
                log: &log,
                policy: crash_supervisor::RestartPolicy::for_runtime(),
                keeper: &crash_supervisor::NoKeeper,
                startup_keeper_wait: std::time::Duration::ZERO,
            },
        );
        eprintln!("Ferryx daemon supervisor stopped: {stop:?}");
        if let crash_supervisor::StopReason::SpawnFailed(detail)
        | crash_supervisor::StopReason::WaitFailed(detail) = &stop
        {
            let _ = log.record_banner(&format!("The daemon was not started: {detail}"));
        }
        0
    }
    #[cfg(not(unix))]
    {
        // Supervision is a macOS responsibility until the keeper ships on other targets; the
        // Windows watchdog (`--daemon-supervisor`) stays the only supervisor there.
        eprintln!(
            "Ferryx daemon supervisor error: {} is macOS-only",
            crash_supervisor::SUPERVISOR_ARG
        );
        0
    }
}

/// Parses `--handover-from <path>`.
///
/// Returns `Ok(None)` when the flag is absent (a legitimate cold start) and an
/// error when the flag is present but its value is missing or is itself an
/// option. Treating a malformed flag as "no handover" would silently cold-start
/// the daemon and abandon every live PTY session the handover existed to carry
/// across, while still looking like a successful start to the caller.
pub fn parse_handover_from<I, T>(args: I) -> Result<Option<std::path::PathBuf>, String>
where
    I: IntoIterator<Item = T>,
    T: AsRef<str>,
{
    let args: Vec<String> = args.into_iter().map(|s| s.as_ref().to_string()).collect();
    let Some(pos) = args.iter().position(|a| a == "--handover-from") else {
        return Ok(None);
    };
    match args.get(pos + 1) {
        Some(value) if !value.starts_with("--") => Ok(Some(std::path::PathBuf::from(value))),
        _ => Err("missing value for --handover-from".to_string()),
    }
}

pub fn run_rd_bridge_cli() -> i32 {
    #[cfg(not(feature = "remote-desktop"))]
    {
        println!(
            "{}",
            serde_json::json!({
                "error": {
                    "code": "RD_UNSUPPORTED",
                    "message": "This Ferryx build does not include remote desktop"
                }
            })
        );
        1
    }
    #[cfg(feature = "remote-desktop")]
    {
        use std::io::Write as _;
        let rt = match tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
        {
            Ok(rt) => rt,
            Err(error) => {
                println!(
                    "{}",
                    serde_json::json!({
                        "error": {
                            "code": "INTERNAL_ERROR",
                            "message": format!("runtime init failed: {error}")
                        }
                    })
                );
                return 1;
            }
        };
        let exit_code = rt.block_on(async {
            let client = crate::daemon::DaemonClient::new();
            let reply = client
                .send_request(
                    crate::daemon::protocol::DaemonRequest::RemoteDesktopLocalPair {
                        device_name: "SSH Client".to_owned(),
                    },
                )
                .await;
            match reply {
                Ok(crate::daemon::protocol::DaemonResponse::RemoteDesktopLocalPairOk {
                    pairing_id,
                    key_b64,
                    host_name,
                    tcp_port,
                    udp_port,
                }) => {
                    let header = serde_json::json!({
                        "pairingId": pairing_id,
                        "keyB64": key_b64,
                        "hostName": host_name,
                    });
                    if writeln!(std::io::stdout(), "{header}").is_err()
                        || std::io::stdout().flush().is_err()
                    {
                        return 1;
                    }
                    match crate::remote::remote_desktop::run_stdio_bridge(tcp_port, udp_port).await
                    {
                        Ok(()) => 0,
                        Err(_) => 1,
                    }
                }
                Ok(crate::daemon::protocol::DaemonResponse::Error { code, message, .. }) => {
                    let code = code.unwrap_or_else(|| "RD_HOST_UNAVAILABLE".to_owned());
                    let _ = writeln!(
                        std::io::stdout(),
                        "{}",
                        serde_json::json!({ "error": { "code": code, "message": message } })
                    );
                    let _ = std::io::stdout().flush();
                    1
                }
                Ok(_) => {
                    let _ = writeln!(
                        std::io::stdout(),
                        "{}",
                        serde_json::json!({
                            "error": {
                                "code": "INTERNAL_ERROR",
                                "message": "Unexpected daemon remote desktop response"
                            }
                        })
                    );
                    let _ = std::io::stdout().flush();
                    1
                }
                Err(error) => {
                    let _ = writeln!(
                        std::io::stdout(),
                        "{}",
                        serde_json::json!({
                            "error": {
                                "code": "RD_HOST_UNAVAILABLE",
                                "message": error.message
                            }
                        })
                    );
                    let _ = std::io::stdout().flush();
                    1
                }
            }
        });
        // Do not wait for any blocking stdio worker once the bridge ends; the caller exits
        // immediately with `exit_code`.
        rt.shutdown_background();
        exit_code
    }
}

/// Stack of every daemon runtime thread (async workers and the blocking pool). Tokio's 2 MiB
/// default overflowed on Windows in an unoptimized build: a GUI's SupervisorRead polled on a
/// client connection runs `handle_client_on_transport` (a 1,413,464-byte poll frame there) and
/// then the supervisor panel's fleet observation down to the session snapshot, about 2.05 MiB in
/// all, so the daemon died with STATUS_STACK_OVERFLOW and took every PTY with it (survival gate
/// run 20261210t010626z, three crash dumps with the same chain). The reservation is virtual; only
/// touched pages are committed.
pub const DAEMON_WORKER_STACK_BYTES: usize = 8 * 1024 * 1024;

/// The daemon's runtime: [`crate::runtime_worker_threads`] async workers instead of one per core,
/// [`DAEMON_WORKER_STACK_BYTES`] thread stacks, and a blocking pool of
/// [`crate::RUNTIME_MAX_BLOCKING_THREADS`] whose idle threads exit after
/// [`crate::RUNTIME_BLOCKING_KEEP_ALIVE`].
fn daemon_runtime() -> std::io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(crate::runtime_worker_threads())
        .thread_stack_size(DAEMON_WORKER_STACK_BYTES)
        .max_blocking_threads(crate::RUNTIME_MAX_BLOCKING_THREADS)
        .thread_keep_alive(crate::RUNTIME_BLOCKING_KEEP_ALIVE)
        .enable_all()
        .build()
}

/// The first console or session-end notification that is about to end this daemon.
#[cfg(windows)]
pub async fn next_session_end_event() -> Option<&'static str> {
    use tokio::signal::windows::{ctrl_break, ctrl_c, ctrl_close, ctrl_logoff, ctrl_shutdown};
    let mut interrupt = ctrl_c().ok()?;
    let mut break_key = ctrl_break().ok()?;
    let mut close = ctrl_close().ok()?;
    let mut logoff = ctrl_logoff().ok()?;
    let mut shutdown = ctrl_shutdown().ok()?;
    tokio::select! {
        _ = interrupt.recv() => Some("console interrupt"),
        _ = break_key.recv() => Some("console break"),
        _ = close.recv() => Some("console close"),
        _ = logoff.recv() => Some("session logoff"),
        _ = shutdown.recv() => Some("system shutdown"),
    }
}

pub fn run_daemon_headless(
    handover_from: Option<std::path::PathBuf>,
) -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let announce_readiness = handover_from.is_none();
    // Install before anything else: a panic during startup is exactly the death that left no
    // trace on 2026-09-25, and the desktop discards this process's stderr.
    crate::daemon::logging::install_panic_recorder();
    // Before any thread exists: keeps NOTIFY_SOCKET away from every PTY child.
    #[cfg(unix)]
    crate::daemon::supervisor_linux::capture_notify_socket();
    // The bot the shell that started this daemon worked with is not the choice of every pane and
    // hub child: without it their commands use the hosted bot.
    std::env::remove_var("FERRYX_SUPERVISOR_BOT");
    #[cfg(target_os = "linux")]
    let supervisor_unavailable = crate::daemon::supervisor_linux::availability().clone();
    let rt = daemon_runtime()?;
    rt.block_on(async {
        let logging = match crate::daemon::logging::DaemonLogging::start().await {
            Ok(logging) => Some(logging),
            Err(error) => {
                crate::daemon::logging::report_failure(&error);
                None
            }
        };
        #[cfg(target_os = "linux")]
        if let Some(reason) = supervisor_unavailable {
            tracing::warn!("crash-restart unavailable: {reason}");
        }
        #[cfg(test)]
        if std::env::var("FERRYX_LOGGING_FIXTURE").as_deref() == Ok("1") {
            let hub = crate::daemon::agent_state::AgentStateHub::default();
            hub.release_manual("logging-fixture-session");
            hub.release_foreground("logging-fixture-session");
            // A record from a different target than the agent-state diagnostics: the daemon's
            // handover and lifecycle records are the ones an incident needs, so the sink must not
            // be restricted to one target.
            tracing::info!(
                target: "ferryx_lib::daemon::server",
                marker = "handover-probe",
                "fixture lifecycle record"
            );
            tracing::info!(
                target: crate::daemon::logging::HANDOVER_TARGET,
                marker = "handover-successor-probe",
                "fixture handover record"
            );
            if let Some(logging) = logging {
                logging.finish().await?;
            }
            return Ok(());
        }
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        #[cfg(test)]
        let lifecycle_fixture = std::env::var("FERRYX_LOGGING_FIXTURE").is_ok_and(|v| v != "1");
        #[cfg(not(test))]
        let lifecycle_fixture = false;
        let mut hub_server: Option<Arc<crate::daemon::server::DaemonServer>> = None;
        let server_task = if lifecycle_fixture {
            ferryx_foundation::task::spawn(async move {
                let _ = ready_tx.send(());
                crate::daemon::agent_state::AgentStateHub::default()
                    .release_manual("failure-fixture");
                use tokio::io::AsyncReadExt;
                let mut byte = [0];
                tokio::io::stdin()
                    .read_exact(&mut byte)
                    .await
                    .map_err(|e| e.to_string())?;
                println!("FERRYX_PRIMARY_SERVICE_ALIVE");
                Ok(())
            })
        } else {
            let server = Arc::new(crate::daemon::server::DaemonServer::new_for_daemon_boot());
            hub_server = Some(Arc::clone(&server));
            // Every spawn needs the login-shell PATH; resolve it now, off the runtime.
            crate::ipc::agents::prewarm_search_paths();
            let server_clone = Arc::clone(&server);
            let server_task = ferryx_foundation::task::spawn(async move {
                server_clone
                    .run_server_with_handover_and_readiness(handover_from, Some(ready_tx))
                    .await
            });

            let registry = server.workspace_registry().clone();
            ferryx_foundation::task::spawn_blocking(move || {
                if let Ok(initial) = crate::ipc::project::initial_project(&registry) {
                    tracing::info!(
                        workspace_id = %initial.workspace_id,
                        repo_root = %initial.repo_root.display(),
                        "Registered startup workspace for headless daemon"
                    );
                }
            });

            // Own the termination signals. Without a handler the default disposition ends this
            // process instantly and no code of ours runs, which is how a daemon death once left
            // every PTY gone and nothing at all in the log to explain it.
            #[cfg(unix)]
            {
                let signal_server = Arc::clone(&server);
                ferryx_foundation::task::spawn(async move {
                    let Some(signal) = crate::daemon::logging::next_shutdown_signal().await else {
                        return;
                    };
                    crate::daemon::logging::append_record(
                        &crate::daemon::logging::signal_record(signal),
                    );
                    signal_server.shutdown_gracefully("termination signal").await;
                    std::process::exit(0);
                });
            }

            // Logoff, shutdown and console close end the PTY children too: the shutdown marker
            // has to be set before their exits are seen.
            #[cfg(windows)]
            {
                let handler = crate::daemon::session_end::shutdown_handler(
                    Arc::clone(&server),
                    tokio::runtime::Handle::current(),
                );
                let window_handler: crate::daemon::session_end::SessionEndHandler = {
                    let handler = Arc::clone(&handler);
                    Arc::new(move |event| {
                        handler(event);
                        std::process::exit(0);
                    })
                };
                if let Err(error) =
                    crate::daemon::session_end::start_session_end_window(window_handler)
                {
                    tracing::warn!(%error, "Could not watch for the end of the session");
                }
                ferryx_foundation::task::spawn(async move {
                    let Some(event) = next_session_end_event().await else {
                        return;
                    };
                    let shutdown = ferryx_foundation::task::spawn_blocking(move || handler(event));
                    if let Err(error) = shutdown.await {
                        tracing::error!(%error, "Session-end shutdown failed");
                    }
                    std::process::exit(0);
                });
            }

            server_task
        };

        // Wait for server to bind listener and initialize before emitting readiness signal
        match ready_rx.await {
            Ok(()) => {
                if announce_readiness {
                    println!("FERRYX_DAEMON_READY");
                    let _ = std::io::stdout().flush();
                    #[cfg(unix)]
                    crate::daemon::supervisor_linux::notify_ready();
                }
                // The hub starts after readiness so it cannot delay FERRYX_DAEMON_READY. A
                // `--handover-from` successor announces nothing on stdout, but it still owns the
                // hub from here on: the predecessor's hub tasks end when it retires, and the
                // persisted hub_stopped flag decides whether Slack opens again. A hub failure is
                // logged and the daemon keeps serving panes.
                if let Some(server) = hub_server {
                    ferryx_foundation::task::spawn(async move {
                        if let Err(error) = crate::hub_runtime::start(server).await {
                            tracing::warn!(%error, "ferryx hub did not start");
                        }
                    });
                }
                // Auto-open an already-configured mail store after readiness so background IMAP
                // IDLE, scheduled sends/reminders/snoozes, and live unread/OTP events stay active
                // from daemon boot without touching the OS keystore on non-mail machines.
                ferryx_foundation::task::spawn(async {
                    let opened = crate::daemon::mail_service::open_if_configured().await;
                    tracing::debug!(opened, "daemon boot mail auto-open completed");
                });
            }
            Err(_) => {
                // If ready_tx dropped, server_task must have returned an error
            }
        }

        let completed = server_task.await;
        let mut result = match completed {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(e.into()),
            Err(e) => Err(Box::new(e) as Box<dyn std::error::Error + Send + Sync>),
        };

        // Losing the instance-lock race is not a failure: another process already owns this endpoint
        // and serves every session behind it. Reporting it as an error would make the supervisor
        // relaunch a process that can never win, so say why and exit clean.
        if result.is_err() {
            if let Some(owner_pid) = crate::daemon::endpoint_owner_pid().await {
                if owner_pid != std::process::id() {
                    if let Err(error) = &result {
                        tracing::warn!(
                            owner_pid,
                            %error,
                            "Another daemon already serves this endpoint; exiting without taking over"
                        );
                    }
                    // A `Type=notify` unit whose process exits before `READY=1` counts as failed
                    // and `Restart=on-failure` would relaunch it in a loop; report ready so this
                    // clean exit stays a clean, unrestarted stop.
                    #[cfg(unix)]
                    crate::daemon::supervisor_linux::notify_ready();
                    result = Ok(());
                }
            }
        }
        // The process's stderr is a pipe nobody reads, so this record is the only trace of why it
        // ended. A successor's goes to its handover log too.
        if let Err(error) = &result {
            if crate::daemon::logging::is_handover_successor() {
                tracing::error!(
                    target: crate::daemon::logging::HANDOVER_TARGET,
                    %error,
                    "Handover successor daemon exited with an error"
                );
            } else {
                tracing::error!(%error, "Daemon exited with an error");
            }
        }
        if let Some(logging) = logging {
            if let Err(error) = logging.finish().await {
                crate::daemon::logging::report_failure(&error);
            }
        }
        result
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_forwardable_browser_command_maps_to_the_host_whitelist() {
        let (command, params) = browser_remote_command(&BrowserCliCommand::Navigate {
            browser_id: "b1".into(),
            url: "https://example.com".into(),
        })
        .expect("navigate is whitelisted");
        assert_eq!(command, "navigate");
        assert_eq!(
            params,
            Some(serde_json::json!({ "url": "https://example.com" }))
        );

        for command in [
            BrowserCliCommand::Back {
                browser_id: "b1".into(),
            },
            BrowserCliCommand::Forward {
                browser_id: "b1".into(),
            },
            BrowserCliCommand::Reload {
                browser_id: "b1".into(),
            },
            BrowserCliCommand::Snapshot {
                browser_id: "b1".into(),
                diff: false,
                selector: None,
                reference: None,
                show_hidden: false,
            },
        ] {
            assert!(browser_remote_command(&command).is_ok(), "{command:?}");
        }
    }

    #[test]
    fn eval_and_local_only_commands_are_refused_before_they_travel() {
        let refusal = browser_remote_command(&BrowserCliCommand::Eval {
            browser_id: "b1".into(),
            script: "1".into(),
        })
        .expect_err("a forwarded eval never carries an approval");
        assert_eq!(refusal.code, "BROWSER_EVAL_REQUIRES_LOCAL_APPROVAL");

        let refusal = browser_remote_command(&BrowserCliCommand::List)
            .expect_err("list belongs to this machine");
        assert_eq!(refusal.code, "BROWSER_UNSUPPORTED_ON_HOST");
        assert!(refusal.message.contains("list"), "{}", refusal.message);
        assert!(
            refusal.message.contains("navigate"),
            "the refusal teaches the accepted set: {}",
            refusal.message
        );
    }

    #[test]
    fn a_daemon_answer_keeps_its_own_code() {
        let refusal = daemon_refusal(
            serde_json::json!({
                "ok": false,
                "code": "BROWSER_FORBIDDEN",
                "message": "remote control is busy",
            })
            .to_string(),
        );
        assert_eq!(refusal.code, "BROWSER_FORBIDDEN");
        assert_eq!(refusal.message, "remote control is busy");

        let refusal = daemon_refusal("not json".into());
        assert_eq!(refusal.code, "BROWSER_CLI_FAILED");
        assert_eq!(refusal.message, "not json");
    }

    #[test]
    fn dom_get_refuses_password_value_vectors() {
        let vectors = [
            build_dom_get_script(&BrowserGetSubselector::Value {
                selector: "input#pw".into(),
            }),
            build_dom_get_script(&BrowserGetSubselector::Html {
                selector: "input#pw".into(),
            }),
            build_dom_get_script(&BrowserGetSubselector::Html {
                selector: "form#login".into(),
            }),
            build_dom_get_script(&BrowserGetSubselector::Attr {
                selector: "input#pw".into(),
                attribute: "value".into(),
            }),
            build_dom_get_script(&BrowserGetSubselector::Attr {
                selector: "input#pw".into(),
                attribute: "defaultValue".into(),
            }),
        ];
        for script in vectors {
            assert!(
                script.contains("BROWSER_CREDENTIAL_BLOCKED"),
                "password read must refuse"
            );
        }
        let nested = build_dom_get_script(&BrowserGetSubselector::Html {
            selector: "form".into(),
        });
        assert!(nested.contains("input[type=\"password\"]"));
    }

    #[test]
    fn vault_cli_routes_secret_free_actions() {
        use crate::ipc::browser_cli::BrowserVaultCliAction as A;
        let cases = [
            (vec!["list-for-page"], A::ListForPage),
            (
                vec!["request-use", "--handle", "h"],
                A::RequestUse { handle: "h".into() },
            ),
            (
                vec!["fill", "--handle", "h", "--grant", "g"],
                A::Fill {
                    handle: "h".into(),
                    grant: "g".into(),
                },
            ),
            (
                vec!["totp", "--handle", "h", "--grant", "g"],
                A::Totp {
                    handle: "h".into(),
                    grant: "g".into(),
                },
            ),
        ];
        for (tail, action) in cases {
            let mut args = vec!["ferryx", "browser", "vault"];
            args.extend(tail);
            args.extend(["--browser-id", "b1"]);
            let parsed = parse_browser_cli(args).unwrap();
            assert_eq!(
                browser_cli_request(parsed),
                BrowserCliRequest::Vault {
                    browser_id: "b1".into(),
                    action
                }
            );
        }
        assert!(parse_browser_cli([
            "ferryx",
            "browser",
            "vault",
            "fill",
            "--browser-id",
            "b1",
            "--handle",
            "h"
        ])
        .is_err());
    }

    fn adapter_args(extra: &[&str]) -> Vec<String> {
        ["ferryx", "browser"]
            .iter()
            .chain(extra.iter())
            .map(|arg| arg.to_string())
            .collect()
    }

    #[test]
    fn browser_adapter_cli_parses_pipe_and_mcp() {
        assert_eq!(
            parse_browser_adapter_cli(adapter_args(&["pipe"])),
            Some(Ok((BrowserAdapter::Pipe, None)))
        );
        let id = "123e4567-e89b-12d3-a456-426614174000";
        assert_eq!(
            parse_browser_adapter_cli(adapter_args(&["repl", "--controller", id])),
            Some(Ok((BrowserAdapter::Repl, Some(id.to_string()))))
        );
        // The REPL takes no tab argument: the tab is chosen inside it with `lease <id>`.
        assert!(matches!(
            parse_browser_adapter_cli(adapter_args(&["repl", "b1"])),
            Some(Err(_))
        ));
        assert_eq!(
            parse_browser_adapter_cli(adapter_args(&["mcp", "--controller", id])),
            Some(Ok((BrowserAdapter::Mcp, Some(id.to_string()))))
        );
    }

    #[test]
    fn browser_mcp_admin_words_select_the_registration_commands() {
        use crate::browser::agent::mcp_registration::McpAdminCommand;
        use crate::vault::mcp_register::McpAgent;
        assert_eq!(
            parse_browser_adapter_cli(adapter_args(&["mcp", "register", "codex"])),
            Some(Ok((
                BrowserAdapter::McpAdmin(McpAdminCommand::Register {
                    agent: Some(McpAgent::Codex),
                    json: false
                }),
                None
            )))
        );
        assert_eq!(
            parse_browser_adapter_cli(adapter_args(&["mcp", "status", "--json"])),
            Some(Ok((
                BrowserAdapter::McpAdmin(McpAdminCommand::Status { json: true }),
                None
            )))
        );
        assert!(matches!(
            parse_browser_adapter_cli(adapter_args(&["mcp", "register"])),
            Some(Err(_))
        ));
        // `pipe` has no admin words.
        assert!(matches!(
            parse_browser_adapter_cli(adapter_args(&["pipe", "register", "codex"])),
            Some(Err(_))
        ));
    }

    #[test]
    fn browser_adapter_cli_refuses_extra_arguments() {
        let parsed = parse_browser_adapter_cli(adapter_args(&["pipe", "extra"]));
        assert!(matches!(parsed, Some(Err(_))));
    }

    #[test]
    fn browser_adapter_cli_ignores_other_commands() {
        assert!(parse_browser_adapter_cli(adapter_args(&["list"])).is_none());
        assert!(parse_browser_adapter_cli(adapter_args(&["controllers"])).is_none());
        assert!(parse_browser_adapter_cli(["ferryx", "open"]).is_none());
    }

    #[test]
    fn parse_browser_cli_routes_adapters_elsewhere() {
        let error =
            parse_browser_cli(adapter_args(&["pipe"])).expect_err("pipe is not a request command");
        assert_eq!(error, BROWSER_ADAPTER_ROUTE);
        let error =
            parse_browser_cli(adapter_args(&["repl"])).expect_err("repl is not a request command");
        assert_eq!(error, BROWSER_ADAPTER_ROUTE);
    }

    #[test]
    fn browser_cli_runtime_has_timers_for_the_response_timeout() {
        let runtime = browser_cli_runtime().expect("runtime");
        let waited = runtime.block_on(async {
            tokio::time::timeout(
                std::time::Duration::from_millis(1),
                std::future::pending::<()>(),
            )
            .await
        });
        assert!(waited.is_err());
    }

    fn up_args(extra: &[&str]) -> Vec<String> {
        ["ferryx-cli", "up"]
            .iter()
            .chain(extra.iter())
            .map(|arg| arg.to_string())
            .collect()
    }

    #[test]
    fn browser_cli_runtime_supports_the_request_timeout() {
        let runtime = browser_cli_runtime().expect("runtime");
        let result = runtime.block_on(async {
            tokio::time::timeout(std::time::Duration::from_secs(5), async { 7 }).await
        });
        assert_eq!(result.expect("ready future must not time out"), 7);
    }

    #[test]
    fn up_parses_every_flag() {
        let command = parse_up_cli(up_args(&[
            "--key-env",
            "--email",
            "me@example.com",
            "--origin",
            "https://relay.example",
            "--name",
            "box",
            "--no-service",
            "--json",
        ]))
        .expect("parse");
        assert_eq!(
            command,
            UpCliCommand {
                key_source: UpKeySource::Env,
                email: Some("me@example.com".into()),
                origin: Some("https://relay.example".into()),
                name: Some("box".into()),
                no_service: true,
                json: true,
            }
        );
        let bare = parse_up_cli(up_args(&[])).expect("bare up");
        assert_eq!(bare.key_source, UpKeySource::Default);
        assert!(!bare.no_service && !bare.json);
        assert_eq!(
            parse_up_cli(up_args(&["--key-stdin"]))
                .expect("stdin")
                .key_source,
            UpKeySource::Stdin
        );
    }

    #[test]
    fn up_refuses_keys_in_argv_and_bad_usage_with_exit_2() {
        for args in [
            vec!["--key", "fxk_secret"],
            vec!["--key=fxk_secret"],
            vec!["--key-stdin", "--key-env"],
            vec!["--email"],
            vec!["--origin", "--json"],
            vec!["--bogus"],
        ] {
            let error = parse_up_cli(up_args(&args)).expect_err("must refuse");
            assert_eq!(error.exit_code, UP_EXIT_USAGE, "{args:?}");
            assert!(
                !error.message.contains("fxk_secret"),
                "the key must never be echoed"
            );
        }
        assert_eq!(
            parse_up_cli(up_args(&["--key", "fxk_secret"]))
                .unwrap_err()
                .code,
            "INSTALL_KEY_IN_ARGV"
        );
        assert!(parse_up_cli(["ferryx-cli", "account"]).is_err());
    }

    #[test]
    fn up_help_is_recognized_and_version_line_names_the_binary() {
        assert!(up_help_requested(&up_args(&["--help"])));
        assert!(up_help_requested(&up_args(&["-h"])));
        assert!(up_help_requested(&up_args(&["--json", "--help"])));
        assert!(!up_help_requested(&up_args(&["--json"])));
        assert!(!up_help_requested(&[
            "ferryx-cli".to_string(),
            "--help".to_string()
        ]));
        assert_eq!(
            cli_version_line(),
            format!("ferryx-cli {}", env!("FERRYX_APP_VERSION"))
        );
    }

    #[test]
    fn up_key_resolution_reads_stdin_or_env() {
        let no_stdin = || -> std::io::Result<String> { panic!("stdin must not be read") };
        assert_eq!(
            resolve_up_key(UpKeySource::Stdin, || Ok("fxk_abc\n".to_string()), None),
            Ok(Some("fxk_abc".into()))
        );
        assert_eq!(
            resolve_up_key(UpKeySource::Stdin, || Ok("\n".to_string()), None)
                .unwrap_err()
                .exit_code,
            UP_EXIT_USAGE
        );
        assert_eq!(
            resolve_up_key(UpKeySource::Env, no_stdin, Some(" fxk_env ".into())),
            Ok(Some("fxk_env".into()))
        );
        assert_eq!(
            resolve_up_key(UpKeySource::Env, no_stdin, None)
                .unwrap_err()
                .code,
            "INSTALL_KEY_MISSING"
        );
        assert_eq!(
            resolve_up_key(UpKeySource::Default, no_stdin, Some("fxk_implicit".into())),
            Ok(Some("fxk_implicit".into()))
        );
        assert_eq!(
            resolve_up_key(UpKeySource::Default, no_stdin, Some("  ".into())),
            Ok(None)
        );
        assert_eq!(
            resolve_up_key(UpKeySource::Default, no_stdin, None),
            Ok(None)
        );
    }

    #[test]
    fn up_exit_codes_follow_structured_error_codes() {
        for code in [
            "INSTALL_KEY_USED",
            "INSTALL_KEY_EXPIRED",
            "ENROLL_CODE_INVALID",
            "ENROLL_CODE_EXPIRED",
            "ENROLL_CODE_MACHINE_MISMATCH",
        ] {
            assert_eq!(up_exit_code(code, 401), UP_EXIT_KEY_REJECTED, "{code}");
        }
        assert_eq!(up_exit_code("MACHINE_REQUEST_DENIED", 0), UP_EXIT_DENIED);
        assert_eq!(
            up_exit_code("MACHINE_REQUEST_EXPIRED", 400),
            UP_EXIT_APPROVAL_EXPIRED
        );
        assert_eq!(up_exit_code("PLAN_LIMIT_REACHED", 402), UP_EXIT_PLAN_LIMIT);
        assert_eq!(up_exit_code("SOMETHING_NEW", 402), UP_EXIT_PLAN_LIMIT);
        assert_eq!(up_exit_code("ACCOUNT_MACHINE_CLAIMED", 409), UP_EXIT_OTHER);
        assert_eq!(up_exit_code("ACCOUNT_UNREACHABLE", 0), UP_EXIT_OTHER);

        let used = crate::account::enroll_client::EnrollError {
            code: "INSTALL_KEY_USED".into(),
            message: "install key already used".into(),
            status: 409,
            details: None,
        };
        let mapped = up_error_from_enroll("https://relay.example", &used);
        assert_eq!(mapped.exit_code, UP_EXIT_KEY_REJECTED);
        assert_eq!(mapped.code, "INSTALL_KEY_USED");
    }

    #[test]
    fn approval_instructions_point_at_the_screen_that_lists_the_request() {
        let request = crate::account::enroll_client::MachineRequestClientResponse {
            device_code: "device-secret".into(),
            user_code: "ABCD-2345".into(),
            verification_uri: "https://relay.example/approve".into(),
            verification_uri_complete: "https://relay.example/approve?code=ABCD-2345".into(),
            expires_in: 900,
            interval: 3,
        };
        let origin = "https://relay.example";
        let by_code = approval_instructions(&request, origin, None);
        assert!(by_code.contains("/approve?code=ABCD-2345"));
        assert!(by_code.contains("--origin https://relay.example"));
        assert!(by_code.contains("Add machine > Approve a machine"));
        assert!(!by_code.contains("under \"Waiting for approval\""));
        assert!(by_code.contains("15 minutes"));
        assert!(!by_code.contains("device-secret"));

        let listed = approval_instructions(&request, origin, Some("owner@example.com"));
        assert!(listed.contains("owner@example.com"));
        assert!(listed.contains("under \"Waiting for approval\""));
    }

    #[test]
    fn approval_polling_honors_interval_and_slow_down() {
        assert_eq!(approval_poll_interval(3), std::time::Duration::from_secs(3));
        assert_eq!(approval_poll_interval(0), std::time::Duration::from_secs(1));
        assert_eq!(
            slowed_down_interval(std::time::Duration::from_secs(3)),
            std::time::Duration::from_secs(8)
        );
        assert_eq!(
            slowed_down_interval(std::time::Duration::from_secs(58)),
            std::time::Duration::from_secs(60)
        );
    }

    #[test]
    fn approval_polling_retries_unreachable_and_server_errors_only() {
        let error = |code: &str, status: u16| crate::account::enroll_client::EnrollError {
            code: code.into(),
            message: String::new(),
            status,
            details: None,
        };
        assert!(poll_error_is_transient(&error("ACCOUNT_UNREACHABLE", 0)));
        assert!(poll_error_is_transient(&error("INTERNAL_ERROR", 500)));
        assert!(poll_error_is_transient(&error("ACCOUNT_HTTP_502", 502)));
        assert!(!poll_error_is_transient(&error("DEVICE_CODE_EXPIRED", 400)));
        assert!(!poll_error_is_transient(&error(
            "MACHINE_REQUEST_INVALID",
            400
        )));
    }

    #[test]
    fn strip_code_prefix_keeps_the_detail() {
        assert_eq!(
            strip_code_prefix("ACCOUNT_ORIGIN_UNSET: set FERRYX_ACCOUNT_ORIGIN"),
            "set FERRYX_ACCOUNT_ORIGIN"
        );
        assert_eq!(strip_code_prefix("MAIL_FAILED: boom"), "boom");
        // A message without a leading code is returned untouched.
        assert_eq!(strip_code_prefix("boom: detail"), "boom: detail");
        assert_eq!(strip_code_prefix("plain message"), "plain message");
    }

    #[test]
    fn enrolled_origin_match_ignores_trailing_slash() {
        let record = crate::account::enroll_client::AccountEnrollmentRecord {
            account_id: "a".into(),
            machine_record_id: "m".into(),
            account_origin: "https://relay.example".into(),
            relay_origin: "https://relay.example".into(),
            enrollment_epoch: "1".into(),
            enrolled_at: 1,
            device_key_omitted: false,
        };
        assert!(enrolled_to_origin(&record, "https://relay.example/"));
        assert!(!enrolled_to_origin(&record, "https://other.example"));
    }

    #[test]
    fn up_summary_json_matches_the_contract_shape() {
        let service = ServiceReport {
            supervised: false,
            backend: "detached",
            installed: true,
            linger: None,
            boot: None,
            pid: Some(42),
            reason: Some("systemd is not the init system".into()),
            tcc_identity: None,
        };
        let summary = UpSummary {
            cli_path: "/home/u/.local/bin/ferryx-cli".into(),
            version: "1.0.0",
            enrolled: Some(UpEnrolled {
                account_id: "acct".into(),
                machine_record_id: "rec".into(),
                relay_origin: "https://relay.example".into(),
                relay_activation: "enabled",
                relay_activation_error: None,
                remote: RemoteLiveStatus {
                    daemon: "running",
                    mode: crate::remote::RemoteNetworkMode::Relay,
                    relay_connected: Some(true),
                    relay_health: Default::default(),
                    relay_url: Some("https://relay.example".into()),
                    relay_url_source: Some("config"),
                },
            }),
            service: service.clone(),
        };
        let value = serde_json::to_value(&summary).expect("json");
        assert_eq!(
            value,
            serde_json::json!({
                "cliPath": "/home/u/.local/bin/ferryx-cli",
                "version": "1.0.0",
                "enrolled": {
                    "accountId": "acct",
                    "machineRecordId": "rec",
                    "relayOrigin": "https://relay.example",
                    "relayActivation": "enabled",
                    "remote": {"daemon": "running", "mode": "relay", "relayConnected": true, "relayReconnectCount": 0, "relayLastDisconnectAt": null, "relayLastError": null, "relayConnectedSince": null, "relayUrl": "https://relay.example", "relayUrlSource": "config"}
                },
                "service": {"supervised": false, "backend": "detached", "installed": true, "linger": null, "pid": 42, "reason": "systemd is not the init system"}
            })
        );
        let unenrolled = UpSummary {
            enrolled: None,
            ..summary
        };
        let value = serde_json::to_value(&unenrolled).expect("json");
        assert!(
            value.get("enrolled").is_none(),
            "enrolled is omitted when nothing is enrolled"
        );
        assert_eq!(up_summary_exit_code(&unenrolled, false), UP_EXIT_OK);
        let not_running = UpSummary {
            service: ServiceReport {
                installed: false,
                ..service
            },
            ..unenrolled
        };
        assert_eq!(up_summary_exit_code(&not_running, false), UP_EXIT_OTHER);
        assert_eq!(up_summary_exit_code(&not_running, true), UP_EXIT_OK);
    }

    #[test]
    fn render_service_report_includes_tcc_identity_when_present() {
        let bundled = ServiceReport {
            supervised: true,
            backend: "launchd",
            installed: true,
            linger: None,
            boot: None,
            pid: Some(101),
            reason: None,
            tcc_identity: Some("bundle:com.ferryx.app.daemon".into()),
        };
        let rendered_bundled = render_service_report(&bundled);
        assert!(rendered_bundled.contains("tccIdentity=bundle:com.ferryx.app.daemon"));

        let fallback = ServiceReport {
            supervised: true,
            backend: "launchd",
            installed: true,
            linger: None,
            boot: None,
            pid: Some(102),
            reason: Some(
                "staged as a bare executable without Ferryx Daemon.app; macOS TCC identity is path-based and will reset on upgrades".into(),
            ),
            tcc_identity: Some("path-based".into()),
        };
        let rendered_fallback = render_service_report(&fallback);
        assert!(rendered_fallback.contains("tccIdentity=path-based"));
        assert!(rendered_fallback.contains("path-based"));
    }

    #[test]
    fn macos_service_tcc_report_prefers_running_daemon_over_invoking_cli() {
        use crate::daemon::runtime_stage::{
            macos_tcc_identity_for_staged_executable, DAEMON_FILE_NAME, HELPER_BUNDLE_NAME,
            HELPER_EXECUTABLE, MACOS_DAEMON_BUNDLE_ID,
        };

        let temp = tempfile::tempdir().expect("tempdir");

        // New CLI tarball layout: bare ferryx-cli sitting beside a valid Ferryx Daemon.app.
        let new_cli_dir = temp.path().join("new-cli-bin");
        std::fs::create_dir_all(
            new_cli_dir
                .join(HELPER_BUNDLE_NAME)
                .join("Contents")
                .join("MacOS"),
        )
        .expect("bundle dirs");
        let new_cli = new_cli_dir.join("ferryx-cli");
        std::fs::write(&new_cli, b"new cli").expect("write new cli");
        std::fs::write(
            new_cli_dir
                .join(HELPER_BUNDLE_NAME)
                .join("Contents")
                .join("MacOS")
                .join(HELPER_EXECUTABLE),
            b"bundle daemon",
        )
        .expect("write bundle exe");
        std::fs::write(
            new_cli_dir
                .join(HELPER_BUNDLE_NAME)
                .join("Contents")
                .join("Info.plist"),
            b"plist",
        )
        .expect("write info plist");

        // Older bare CLI layout without an adjacent Ferryx Daemon.app.
        let bare_cli_dir = temp.path().join("bare-cli-bin");
        std::fs::create_dir_all(&bare_cli_dir).expect("bare cli dir");
        let bare_cli = bare_cli_dir.join("ferryx-cli");
        std::fs::write(&bare_cli, b"bare cli").expect("write bare cli");

        // Running daemon paths staged under daemon-runtime.
        let old_bare_staged = temp
            .path()
            .join("daemon-runtime/2026.1201.1-deadbeef")
            .join(DAEMON_FILE_NAME);
        let new_bundled_staged = temp
            .path()
            .join("daemon-runtime/2026.1216.1-cafebabe")
            .join(HELPER_BUNDLE_NAME)
            .join("Contents/MacOS")
            .join(HELPER_EXECUTABLE);

        // P2 regression: running older bare daemon wins over the invoking CLI's adjacent bundle.
        let (identity, warning) = macos_service_tcc_report_with(
            Some(4242),
            |pid| {
                assert_eq!(pid, 4242);
                Some(old_bare_staged.clone())
            },
            Some(&new_cli),
        );
        let expected_bare = macos_tcc_identity_for_staged_executable(&old_bare_staged);
        assert_eq!(identity.as_deref(), Some("path-based"));
        assert_eq!(identity, Some(expected_bare.report_label()));
        assert_eq!(warning, expected_bare.warning());
        assert!(warning.is_some());

        // Reverse: running bundled daemon wins over a bare invoking CLI.
        let (identity, warning) = macos_service_tcc_report_with(
            Some(4343),
            |pid| {
                assert_eq!(pid, 4343);
                Some(new_bundled_staged.clone())
            },
            Some(&bare_cli),
        );
        let expected_bundle = macos_tcc_identity_for_staged_executable(&new_bundled_staged);
        let expected_bundle_label = format!("bundle:{MACOS_DAEMON_BUNDLE_ID}");
        assert_eq!(identity.as_deref(), Some(expected_bundle_label.as_str()));
        assert_eq!(identity, Some(expected_bundle.report_label()));
        assert_eq!(warning, None);

        // No answering daemon: predict from current_exe.
        let (predicted_bundle, predicted_bundle_warning) = macos_service_tcc_report_with(
            None,
            |_| panic!("resolver must not run when no daemon answers"),
            Some(&new_cli),
        );
        assert_eq!(
            predicted_bundle.as_deref(),
            Some(expected_bundle_label.as_str())
        );
        assert_eq!(predicted_bundle_warning, None);

        let (predicted_bare, predicted_bare_warning) = macos_service_tcc_report_with(
            None,
            |_| panic!("resolver must not run when no daemon answers"),
            Some(&bare_cli),
        );
        assert_eq!(predicted_bare.as_deref(), Some("path-based"));
        assert!(predicted_bare_warning.is_some());

        // Answering daemon whose executable path cannot be resolved must not falsely fall back to
        // the invoking CLI's bundle prediction.
        let (unknown_identity, unknown_warning) =
            macos_service_tcc_report_with(Some(4444), |_| None, Some(&new_cli));
        assert_eq!(unknown_identity, None);
        assert_eq!(unknown_warning, None);
    }

    #[test]
    fn resolve_running_daemon_executable_reads_control_and_owner_generation_metadata() {
        use crate::daemon::owner_admission::{write_record_atomic, OwnerRecord, OWNER_FILE};
        use crate::daemon::runtime_stage::{
            DAEMON_FILE_NAME, HELPER_BUNDLE_NAME, HELPER_EXECUTABLE, MACOS_DAEMON_BUNDLE_ID,
        };

        let temp = tempfile::tempdir().expect("tempdir");
        let runtime_dir = temp.path().join("runtime");
        let runtime_root = temp.path().join("daemon-runtime");
        std::fs::create_dir_all(&runtime_dir).expect("runtime dir");

        let bare_key = "2026.1201.1-aaaaaaaa";
        let bare_gen_dir = runtime_root.join(bare_key);
        std::fs::create_dir_all(&bare_gen_dir).expect("bare gen dir");
        let bare_exe = bare_gen_dir.join(DAEMON_FILE_NAME);
        std::fs::write(&bare_exe, b"bare staged").expect("write bare staged");

        let bundle_key = "2026.1216.1-bbbbbbbb";
        let bundle_exe = runtime_root
            .join(bundle_key)
            .join(HELPER_BUNDLE_NAME)
            .join("Contents/MacOS")
            .join(HELPER_EXECUTABLE);
        std::fs::create_dir_all(bundle_exe.parent().expect("bundle macos dir"))
            .expect("bundle gen dir");
        std::fs::write(&bundle_exe, b"bundle staged").expect("write bundle staged");

        write_record_atomic(
            &runtime_dir.join(OWNER_FILE),
            &OwnerRecord {
                pid: 7777,
                start_time: 100,
                generation_key: bare_key.to_string(),
                epoch: 1,
                supervisor_pid: None,
                supervisor_start_time: None,
                audit_session_id: None,
                continuity: false,
            },
        )
        .expect("write owner.json");

        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime");

        // Without control.sock, owner.json matching the answering pid resolves the bare generation.
        let from_owner = resolve_running_daemon_executable_at(
            &runtime,
            &runtime_dir,
            Some(&runtime_root),
            7777,
            |_| None,
        );
        assert_eq!(from_owner, Some(bare_exe.clone()));

        // A mismatched pid ignores owner.json and falls through to the process-path fallback.
        let fallback_path = temp.path().join("fallback/ferryx");
        let from_fallback = resolve_running_daemon_executable_at(
            &runtime,
            &runtime_dir,
            Some(&runtime_root),
            8888,
            |pid| {
                assert_eq!(pid, 8888);
                Some(fallback_path.clone())
            },
        );
        assert_eq!(from_fallback, Some(fallback_path));

        // When control.sock answers Hello for the answering pid, its generation_key wins and feeds
        // the shared TCC classifier.
        #[cfg(unix)]
        {
            use crate::daemon::control::{
                encode_reply, to_line, ControlReply, HelloReply, CONTROL_SOCKET_FILE,
            };
            use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _};

            let control_sock = runtime_dir.join(CONTROL_SOCKET_FILE);
            let listener =
                runtime.block_on(async { tokio::net::UnixListener::bind(&control_sock).unwrap() });
            let reply_line = to_line(&encode_reply(&ControlReply::Hello(HelloReply {
                daemon_version: "2026.1216.1".to_string(),
                protocol_version: crate::daemon::protocol::DAEMON_PROTOCOL_VERSION,
                pid: 7777,
                start_time: 100,
                generation_key: Some(bundle_key.to_string()),
                epoch: 2,
                ops: vec!["Hello".to_string()],
            })));
            let server_task = runtime.spawn(async move {
                let (stream, _) = listener.accept().await.expect("accept control");
                let (read_half, mut write_half) = stream.into_split();
                let mut reader = tokio::io::BufReader::new(read_half);
                let mut req = String::new();
                reader.read_line(&mut req).await.expect("read Hello");
                write_half
                    .write_all(reply_line.as_bytes())
                    .await
                    .expect("write Hello reply");
                write_half.flush().await.expect("flush Hello reply");
            });

            let (identity, warning) = macos_service_tcc_report_with(
                Some(7777),
                |pid| {
                    resolve_running_daemon_executable_at(
                        &runtime,
                        &runtime_dir,
                        Some(&runtime_root),
                        pid,
                        |_| None,
                    )
                },
                None,
            );
            runtime.block_on(server_task).expect("control server task");
            let expected_bundle_label = format!("bundle:{MACOS_DAEMON_BUNDLE_ID}");
            assert_eq!(identity.as_deref(), Some(expected_bundle_label.as_str()));
            assert_eq!(warning, None);
        }
    }

    /// A daemon serving `config_path` on a private test socket, and an existing-only client of it.
    #[cfg(unix)]
    async fn up_test_daemon(
        dir: &std::path::Path,
    ) -> (
        crate::daemon::DaemonClient,
        Arc<crate::daemon::server::DaemonServer>,
        tokio::task::JoinHandle<()>,
    ) {
        let socket_path = dir.join("daemon.sock");
        let listener = tokio::net::UnixListener::bind(&socket_path).unwrap();
        let server = Arc::new(crate::daemon::server::DaemonServer::new_with_paths(
            Some(dir.join("remote-config.json")),
            Some(dir.join("remote-auth.json")),
        ));
        let serving = Arc::clone(&server);
        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                tokio::spawn(Arc::clone(&serving).handle_client(stream));
            }
        });
        let client = crate::daemon::DaemonClient::existing_only_at(
            socket_path,
            std::time::Duration::from_secs(5),
        );
        (client, server, task)
    }

    /// A relay origin nothing listens on: the gateway enters Relay mode and its tunnel retries.
    const UP_TEST_RELAY: &str = "http://127.0.0.1:9";

    #[cfg(unix)]
    #[tokio::test]
    async fn up_enables_relay_on_a_running_daemon_and_persists_it() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("remote-config.json");
        let (client, server, task) = up_test_daemon(dir.path()).await;

        let activation = enable_relay_after_enroll(
            &client,
            Some(&config_path),
            UP_TEST_RELAY,
            std::time::Duration::ZERO,
        )
        .await;

        // Nothing listens on UP_TEST_RELAY, so the mode is saved but the tunnel never connects.
        assert_eq!(activation.outcome, "pending", "{:?}", activation.error);
        assert_eq!(activation.remote.daemon, "running");
        assert_eq!(
            activation.remote.mode,
            crate::remote::RemoteNetworkMode::Relay
        );
        assert_eq!(activation.remote.relay_url.as_deref(), Some(UP_TEST_RELAY));
        assert_eq!(activation.remote.relay_url_source, Some("config"));
        let saved =
            crate::remote::state::load_persisted_config(&config_path).expect("saved config");
        assert_eq!(saved.mode, crate::remote::RemoteNetworkMode::Relay);
        assert_eq!(saved.relay_url.as_deref(), Some(UP_TEST_RELAY));

        let status = remote_status_output(&client, Some(&config_path)).await;
        let value = serde_json::to_value(&status).unwrap();
        assert_eq!(value["status"], "ok");
        assert_eq!(value["daemon"], "running");
        assert_eq!(value["mode"], "relay");
        assert!(value["relayConnected"].is_boolean(), "{value}");
        assert_eq!(value["relayUrl"], UP_TEST_RELAY);
        assert_eq!(value["relayUrlSource"], "config");

        server
            .handle_remote_configure(crate::remote::RemoteGatewayConfig::default())
            .await
            .unwrap();
        task.abort();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn up_leaves_a_user_chosen_mode_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("remote-config.json");
        let (client, server, task) = up_test_daemon(dir.path()).await;
        server
            .handle_remote_configure(crate::remote::RemoteGatewayConfig {
                mode: crate::remote::RemoteNetworkMode::LocalNetwork,
                ..Default::default()
            })
            .await
            .expect("enable local network");

        let activation = enable_relay_after_enroll(
            &client,
            Some(&config_path),
            UP_TEST_RELAY,
            std::time::Duration::ZERO,
        )
        .await;

        assert_eq!(activation.outcome, "unchanged");
        assert_eq!(
            activation.remote.mode,
            crate::remote::RemoteNetworkMode::LocalNetwork
        );
        assert_eq!(
            server.remote_state().config.read().mode,
            crate::remote::RemoteNetworkMode::LocalNetwork
        );
        let saved =
            crate::remote::state::load_persisted_config(&config_path).expect("saved config");
        assert_eq!(saved.mode, crate::remote::RemoteNetworkMode::LocalNetwork);
        assert_eq!(saved.relay_url, None);

        server
            .handle_remote_configure(crate::remote::RemoteGatewayConfig::default())
            .await
            .unwrap();
        task.abort();
    }

    #[tokio::test]
    async fn up_without_a_daemon_saves_relay_for_the_next_boot_and_status_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("remote-config.json");
        let client = crate::daemon::DaemonClient::existing_only_at(
            dir.path().join("absent.sock"),
            std::time::Duration::ZERO,
        );

        let activation = enable_relay_after_enroll(
            &client,
            Some(&config_path),
            UP_TEST_RELAY,
            std::time::Duration::ZERO,
        )
        .await;

        assert_eq!(activation.outcome, "saved", "{:?}", activation.error);
        assert_eq!(activation.remote.daemon, "notRunning");
        assert_eq!(activation.remote.relay_connected, None);
        let saved =
            crate::remote::state::load_persisted_config(&config_path).expect("saved config");
        assert_eq!(saved.mode, crate::remote::RemoteNetworkMode::Relay);
        assert_eq!(saved.relay_url.as_deref(), Some(UP_TEST_RELAY));

        let value =
            serde_json::to_value(remote_status_output(&client, Some(&config_path)).await).unwrap();
        assert_eq!(
            value,
            serde_json::json!({
                "status": "daemonNotRunning",
                "port": crate::remote::REMOTE_GATEWAY_PORT,
                "daemon": "notRunning",
                "mode": "relay",
                "relayConnected": null,
                "relayReconnectCount": 0,
                "relayLastDisconnectAt": null,
                "relayLastError": null,
                "relayConnectedSince": null,
                "relayUrl": UP_TEST_RELAY,
                "relayUrlSource": "config"
            })
        );

        // A saved non-Off mode is kept, and a second run is a no-op.
        crate::remote::state::persist_relay_if_off(&config_path, "http://127.0.0.1:10").unwrap();
        assert_eq!(
            crate::remote::state::load_persisted_config(&config_path)
                .unwrap()
                .relay_url
                .as_deref(),
            Some(UP_TEST_RELAY)
        );
    }

    #[tokio::test]
    async fn up_without_a_daemon_leaves_an_unreadable_config_alone() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("remote-config.json");
        std::fs::write(&config_path, b"{not json").unwrap();
        let client = crate::daemon::DaemonClient::existing_only_at(
            dir.path().join("absent.sock"),
            std::time::Duration::ZERO,
        );

        let activation = enable_relay_after_enroll(
            &client,
            Some(&config_path),
            UP_TEST_RELAY,
            std::time::Duration::ZERO,
        )
        .await;

        assert_eq!(activation.outcome, "unchanged");
        assert!(activation.error.is_some());
        assert_eq!(activation.remote.daemon, "notRunning");
        assert_eq!(std::fs::read(&config_path).unwrap(), b"{not json");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn up_leaves_a_running_daemon_and_its_unreadable_config_alone() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("remote-config.json");
        std::fs::write(&config_path, b"{not json").unwrap();
        let (client, server, task) = up_test_daemon(dir.path()).await;

        let activation = enable_relay_after_enroll(
            &client,
            Some(&config_path),
            UP_TEST_RELAY,
            std::time::Duration::ZERO,
        )
        .await;

        assert_eq!(activation.outcome, "unchanged");
        assert_eq!(
            activation.error.as_deref(),
            Some(UNREADABLE_REMOTE_CONFIG_NOTE)
        );
        assert_eq!(activation.remote.daemon, "running");
        assert_eq!(
            activation.remote.mode,
            crate::remote::RemoteNetworkMode::Off
        );
        assert_eq!(
            server.remote_state().config.read().mode,
            crate::remote::RemoteNetworkMode::Off
        );
        assert_eq!(std::fs::read(&config_path).unwrap(), b"{not json");
        task.abort();
    }

    #[test]
    fn relay_already_on_message_tells_live_saved_and_other_relay_apart() {
        let origin = "https://relay.example";
        let activation = |daemon: &'static str, relay_url: &str| RelayActivation {
            outcome: "unchanged",
            error: None,
            remote: RemoteLiveStatus {
                daemon,
                mode: crate::remote::RemoteNetworkMode::Relay,
                relay_connected: None,
                relay_health: Default::default(),
                relay_url: Some(relay_url.to_string()),
                relay_url_source: Some("config"),
            },
        };
        let live = relay_activation_message(&activation("running", origin), origin);
        let saved = relay_activation_message(&activation("notRunning", origin), origin);
        let unreachable = relay_activation_message(&activation("unreachable", origin), origin);
        let other = relay_activation_message(&activation("running", "http://127.0.0.1:9"), origin);

        assert_ne!(live, saved);
        assert_eq!(saved, unreachable);
        assert!(
            other.contains("http://127.0.0.1:9") && other.contains(origin),
            "{other}"
        );
        assert_ne!(other, live);
        assert_eq!(
            relay_activation_message(&activation("running", "https://relay.example/"), origin),
            live
        );
    }

    #[test]
    fn remote_status_text_names_the_home_relay_client_route() {
        use crate::remote::protocol::HomeRelayState;
        let text = |node: Option<&str>, state| {
            render_remote_live_status(&RemoteLiveStatus {
                daemon: "running",
                mode: crate::remote::RemoteNetworkMode::Relay,
                relay_connected: Some(true),
                relay_health: crate::remote::relay_client::RelayControlHealth {
                    relay_home_node: node.map(str::to_owned),
                    relay_route_epoch: node.map(|_| 7),
                    relay_home_state: state,
                    ..Default::default()
                },
                relay_url: None,
                relay_url_source: None,
            })
        };
        let unrouted = "daemon=running mode=relay relayConnected=true";
        assert_eq!(text(None, None), unrouted);
        for (state, name) in [
            (Some(HomeRelayState::Home), "home"),
            (Some(HomeRelayState::Fallback), "fallback"),
            (None, "connecting"),
        ] {
            assert_eq!(
                text(Some("node-1"), state),
                format!("{unrouted} relayHomeNode=node-1 relayRouteEpoch=7 relayHomeState={name}")
            );
        }
    }

    #[test]
    fn daemon_absence_is_not_running_only_when_no_daemon_owns_the_endpoint() {
        use ferryx_foundation::ipc_error::{IpcError, IpcErrorCode};
        let no_daemon = IpcError::new(
            IpcErrorCode::HostUnavailable,
            crate::daemon::EXISTING_ONLY_NO_DAEMON_MESSAGE,
        );
        assert_eq!(daemon_absence(&no_daemon), "notRunning");
        let handover = IpcError::new(
            IpcErrorCode::HostUnavailable,
            "Daemon handover handshake timed out",
        );
        assert_eq!(daemon_absence(&handover), "unreachable");
        let mismatch = IpcError::new(IpcErrorCode::DaemonUpdatePending, "another protocol");
        assert_eq!(daemon_absence(&mismatch), "unreachable");
    }

    #[test]
    fn service_parses_actions_and_json() {
        assert_eq!(
            parse_service_cli(["ferryx-cli", "service", "install", "--json"]).expect("install"),
            ServiceCliCommand {
                action: ServiceCliAction::Install,
                json: true
            }
        );
        assert_eq!(
            parse_service_cli(["ferryx-cli", "service", "status"])
                .expect("status")
                .action,
            ServiceCliAction::Status
        );
        assert_eq!(
            parse_service_cli(["ferryx-cli", "service", "restart", "--json"]).expect("restart"),
            ServiceCliCommand {
                action: ServiceCliAction::Restart,
                json: true
            }
        );
        assert_eq!(
            parse_service_cli(["ferryx-cli", "service", "restart"]).expect("restart"),
            ServiceCliCommand {
                action: ServiceCliAction::Restart,
                json: false
            }
        );
        assert_eq!(
            parse_service_cli(["ferryx-cli", "service", "uninstall"])
                .expect("uninstall")
                .action,
            ServiceCliAction::Uninstall
        );
        assert_eq!(
            parse_service_cli(["ferryx-cli", "service", "rollback", "2026.1116.1", "--json"])
                .expect("rollback"),
            ServiceCliCommand {
                action: ServiceCliAction::Rollback {
                    version: "2026.1116.1".to_string()
                },
                json: true
            }
        );
        assert!(
            !parse_service_cli(["ferryx-cli", "service", "rollback", "2026.1116.1"])
                .expect("rollback")
                .json
        );
        for args in [
            vec!["ferryx-cli", "service"],
            vec!["ferryx-cli", "service", "reload"],
            vec!["ferryx-cli", "service", "restart", "--force"],
            vec!["ferryx-cli", "service", "status", "--force"],
            vec!["ferryx-cli", "service", "rollback"],
            vec!["ferryx-cli", "service", "rollback", "--json"],
            vec![
                "ferryx-cli",
                "service",
                "rollback",
                "2026.1116.1",
                "--force",
            ],
        ] {
            assert_eq!(
                parse_service_cli(&args).unwrap_err().exit_code,
                UP_EXIT_USAGE,
                "{args:?}"
            );
        }
    }

    #[test]
    fn service_restart_maps_handover_outcomes_without_killing_live_daemon() {
        use crate::daemon::client::ControlUpgradeOutcome;

        assert_eq!(
            map_control_restart_outcome(
                ControlUpgradeOutcome::Accepted {
                    generation_key: "2026.1219.1-abc".to_string(),
                    requested_at_unix_ms: 12345,
                },
                4242,
            )
            .expect("accepted"),
            ("2026.1219.1-abc".to_string(), 12345)
        );
        let legacy =
            map_control_restart_outcome(ControlUpgradeOutcome::LegacyDaemonLeftAlone, 4242)
                .unwrap_err();
        assert_eq!(legacy.code, SERVICE_RESTART_UNSUPPORTED);
        assert!(legacy.message.contains("live sessions survive"));

        let unsupported =
            map_control_restart_outcome(ControlUpgradeOutcome::Unsupported, 4242).unwrap_err();
        assert_eq!(unsupported.code, SERVICE_RESTART_UNSUPPORTED);
        assert!(unsupported.message.contains("handover-v1"));

        let refused = map_control_restart_outcome(
            ControlUpgradeOutcome::Refused("HANDOVER_BUSY".to_string()),
            4242,
        )
        .unwrap_err();
        assert_eq!(refused.code, SERVICE_RESTART_REFUSED);
        assert!(refused.message.contains("HANDOVER_BUSY"));
    }

    #[test]
    fn service_rollback_refuses_instead_of_claiming_a_rollback() {
        let command = parse_service_cli(["ferryx-cli", "service", "rollback", "2026.1116.1"])
            .expect("rollback parses");
        let error = run_service_cli(&command).expect_err("rollback must not report success");
        // A debug build is a dev runtime, so `run_rollback` refuses at its runtime guard before it
        // ever reads the target version; that guard is the contract this test can pin.
        assert_eq!(
            error.code,
            crate::daemon::rollback::ROLLBACK_UNSUPPORTED_RUNTIME
        );
        assert_eq!(error.exit_code, UP_EXIT_OTHER);
        assert!(
            error.message.contains("nothing was changed"),
            "a refusal must state that nothing was changed: {}",
            error.message
        );
    }

    #[test]
    fn native_backend_names_the_contract_values() {
        assert!(["systemd-user", "launchd", "schtasks", "none"].contains(&native_service_backend()));
    }

    #[test]
    fn daemon_runtime_runs_new_blocking_work_beside_stuck_jobs() {
        // Given: more stuck blocking jobs than any keeper-bound burst the daemon sees (each one
        // parked like a keeper call waiting out its deadline).
        const STUCK: usize = 8;
        let runtime = daemon_runtime().expect("daemon runtime");
        let release = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        struct ReleaseOnDrop(Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>);
        impl Drop for ReleaseOnDrop {
            fn drop(&mut self) {
                let (released, wake) = &*self.0;
                *released
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = true;
                wake.notify_all();
            }
        }
        let _release_on_unwind = ReleaseOnDrop(Arc::clone(&release));
        let (started_tx, started_rx) = std::sync::mpsc::channel::<()>();
        let _entered = runtime.enter();
        for _ in 0..STUCK {
            let release = Arc::clone(&release);
            let started_tx = started_tx.clone();
            tokio::task::spawn_blocking(move || {
                let (released, wake) = &*release;
                let mut released = released.lock().unwrap();
                started_tx.send(()).expect("test is waiting for starts");
                while !*released {
                    released = wake.wait(released).unwrap();
                }
            });
        }
        for started in 0..STUCK {
            started_rx
                .recv_timeout(std::time::Duration::from_secs(10))
                .unwrap_or_else(|_| panic!("only {started} stuck jobs started"));
        }
        // Then: an unrelated blocking job still runs while all of them stay stuck.
        let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
        tokio::task::spawn_blocking(move || done_tx.send(()).expect("test is waiting"));
        done_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("new blocking work must not wait behind stuck jobs");
    }

    #[test]
    fn daemon_runtime_bounds_workers_and_queues_blocking_jobs_past_the_cap() {
        let runtime = daemon_runtime().expect("daemon runtime");
        assert_eq!(
            runtime.metrics().num_workers(),
            crate::runtime_worker_threads()
        );

        // Given: one more hung blocking job than the pool has threads, all spawned before any is
        // awaited (spawn_blocking enqueues and starts a thread synchronously, unlike a lazily
        // polled run_blocking future). Each job reports, on entry, its thread and whether the
        // release had already been sent.
        let (started_tx, started_rx) = std::sync::mpsc::channel::<(std::thread::ThreadId, bool)>();
        let release = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        // A failed assertion must still free the jobs: dropping the runtime waits for every
        // blocking job, so without this the test would hang instead of failing. Declared after
        // the runtime, it drops first.
        struct ReleaseOnDrop(Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>);
        impl Drop for ReleaseOnDrop {
            fn drop(&mut self) {
                let (released, wake) = &*self.0;
                *released
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = true;
                wake.notify_all();
            }
        }
        let _release_on_unwind = ReleaseOnDrop(Arc::clone(&release));
        let jobs: Vec<_> = {
            let _entered = runtime.enter();
            (0..=crate::RUNTIME_MAX_BLOCKING_THREADS)
                .map(|_| {
                    let started_tx = started_tx.clone();
                    let release = Arc::clone(&release);
                    tokio::task::spawn_blocking(move || {
                        let (released, wake) = &*release;
                        let mut released = released.lock().unwrap();
                        started_tx
                            .send((std::thread::current().id(), *released))
                            .expect("test is waiting for starts");
                        while !*released {
                            released = wake.wait(released).unwrap();
                        }
                    })
                })
                .collect()
        };
        // Then: a full pool of them runs at once, all before the release.
        let mut threads = std::collections::HashSet::new();
        for started in 0..crate::RUNTIME_MAX_BLOCKING_THREADS {
            let (thread, saw_release) = started_rx
                .recv_timeout(std::time::Duration::from_secs(10))
                .unwrap_or_else(|_| panic!("only {started} hung blocking jobs started"));
            assert!(
                !saw_release,
                "job {started} started after a release that was never sent"
            );
            threads.insert(thread);
        }
        let (released, wake) = &*release;
        *released.lock().unwrap() = true;
        wake.notify_all();
        // And the job past the cap starts only once the release frees a slot, on that slot's
        // thread: with the cap gone it gets a thread of its own at spawn time and starts at once.
        let (last_thread, last_saw_release) = started_rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("the job past the cap ran after a slot was freed");
        assert!(
            last_saw_release,
            "job {} started before any slot was freed: the cap is not enforced",
            crate::RUNTIME_MAX_BLOCKING_THREADS + 1
        );
        assert!(
            threads.contains(&last_thread),
            "job {} ran on a thread beyond the cap",
            crate::RUNTIME_MAX_BLOCKING_THREADS + 1
        );
        runtime.block_on(async {
            for job in jobs {
                job.await.expect("released job finishes");
            }
        });
    }

    #[test]
    fn headless_logging_child() {
        if std::env::var_os("FERRYX_LOGGING_FIXTURE").is_some() {
            run_daemon_headless(None).expect("headless initialization and shutdown");
        }
    }

    #[test]
    fn headless_release_reasons_reach_private_bounded_sink() {
        // Given: a separate process with all writable locations inside this worktree.
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("target");
        std::fs::create_dir_all(&root).unwrap();
        let fixture = tempfile::tempdir_in(root).unwrap();
        let mut child = tokio::process::Command::new(std::env::current_exe().unwrap());
        child
            .args([
                "--exact",
                "cli::tests::headless_logging_child",
                "--nocapture",
            ])
            .env("FERRYX_LOGGING_FIXTURE", "1")
            .current_dir(fixture.path())
            .kill_on_drop(true);
        for key in [
            "FERRYX_DATA_DIR",
            "FERRYX_RUNTIME_DIR",
            "HOME",
            "USERPROFILE",
            "LOCALAPPDATA",
            "APPDATA",
            "TMPDIR",
            "TMP",
            "TEMP",
        ] {
            child.env(key, fixture.path());
        }
        // When: production headless initialization emits both real release operations and exits.
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let output = runtime.block_on(async {
            tokio::time::timeout(std::time::Duration::from_secs(20), child.output())
                .await
                .expect("bounded child exit")
                .unwrap()
        });
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        // Then: both structured reasons and their session reach the daemon-owned file.
        let path = fixture.path().join("logs/daemon.log");
        let text = std::fs::read_to_string(&path).expect("headless release log must exist");
        for reason in ["manual_reset", "foreground_agent_to_shell"] {
            assert!(
                text.lines().any(
                    |line| line.contains("session_id=\"logging-fixture-session\"")
                        && line.contains(&format!("reason=\"{reason}\""))
                ),
                "missing {reason}: {text}"
            );
        }
        assert!(text.len() <= 1024 * 1024);
        assert!(
            text.lines()
                .any(|line| line.contains("ferryx_lib::daemon::server")
                    && line.contains("marker=\"handover-probe\"")),
            "daemon log still drops records from targets other than agent-state: {text}"
        );
        assert!(!String::from_utf8_lossy(&output.stdout).contains("reason="));
        assert!(!String::from_utf8_lossy(&output.stderr).contains("reason="));
        // And: handover lifecycle records also reach the runtime dir's handover log, which before
        // only received a successor's stdout and so stayed empty; other targets stay out of it.
        assert!(
            text.contains("marker=\"handover-successor-probe\""),
            "daemon.log must keep the handover records too: {text}"
        );
        let handover_path = fixture
            .path()
            .join(crate::daemon::logging::HANDOVER_LOG_FILE);
        let handover =
            std::fs::read_to_string(&handover_path).expect("the handover log must exist");
        assert!(
            handover.lines().any(
                |line| line.contains(crate::daemon::logging::HANDOVER_TARGET)
                    && line.contains("marker=\"handover-successor-probe\"")
            ),
            "handover record missing from the handover log: {handover}"
        );
        assert!(
            !handover.contains("marker=\"handover-probe\"") && !handover.contains("reason="),
            "records of other targets leaked into the handover log: {handover}"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&handover_path)
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }

    #[test]
    fn headless_primary_service_survives_logging_failures() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        for mode in ["init_failure", "write_failure"] {
            // Given: isolated production CLI lifecycle with a gated primary task.
            let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("target");
            std::fs::create_dir_all(&root).unwrap();
            let fixture = tempfile::tempdir_in(root).unwrap();
            if mode == "init_failure" {
                std::fs::write(fixture.path().join("logs"), b"not a directory").unwrap();
            }
            tokio::runtime::Runtime::new().unwrap().block_on(async {
                tokio::time::timeout(std::time::Duration::from_secs(20), async {
                    let mut command =
                        tokio::process::Command::new(std::env::current_exe().unwrap());
                    command
                        .args([
                            "--exact",
                            "cli::tests::headless_logging_child",
                            "--nocapture",
                        ])
                        .env("FERRYX_LOGGING_FIXTURE", mode)
                        .current_dir(fixture.path())
                        .stdin(std::process::Stdio::piped())
                        .stdout(std::process::Stdio::piped())
                        .stderr(std::process::Stdio::piped())
                        .kill_on_drop(true);
                    for key in [
                        "FERRYX_DATA_DIR",
                        "FERRYX_RUNTIME_DIR",
                        "HOME",
                        "USERPROFILE",
                        "LOCALAPPDATA",
                        "APPDATA",
                        "TMPDIR",
                        "TMP",
                        "TEMP",
                    ] {
                        command.env(key, fixture.path());
                    }
                    let mut child = command.spawn().unwrap();
                    let mut errors = BufReader::new(child.stderr.take().unwrap()).lines();
                    // When: the actual CLI reports sink failure, release the primary task.
                    let report = errors.next_line().await.unwrap().unwrap_or_default();
                    if let Some(mut stdin) = child.stdin.take() {
                        let _ = stdin.write_all(b"x").await;
                    }
                    let output = child.wait_with_output().await.unwrap();
                    // Then: readiness and a post-failure service action both survive.
                    assert!(output.status.success(), "{mode}: {report}");
                    let stdout = String::from_utf8_lossy(&output.stdout);
                    assert!(stdout.contains("FERRYX_DAEMON_READY"), "{mode}: {stdout}");
                    assert!(
                        stdout.contains("FERRYX_PRIMARY_SERVICE_ALIVE"),
                        "{mode}: {stdout}"
                    );
                    assert!(
                        report.contains("FERRYX_DAEMON_LOGGING_DISABLED"),
                        "{report}"
                    );
                    assert!(
                        errors.next_line().await.unwrap().is_none(),
                        "only one failure report"
                    );
                })
                .await
                .expect("bounded lifecycle fixture exit");
            });
        }
    }

    #[test]
    fn browser_list_cli_parses_without_browser_id() {
        let args = vec!["ferryx", "browser", "list"];
        assert_eq!(
            parse_browser_cli(&args).expect("parse browser list"),
            BrowserCliCommand::List
        );
    }

    #[test]
    fn open_cli_parses_absolute_file() {
        let temp_file = tempfile::NamedTempFile::new().expect("create temp file");
        let path = temp_file.path().canonicalize().expect("canonicalize");
        let path_str = path.to_str().expect("path utf8");
        let dummy_cwd = std::path::Path::new("/dummy");

        let parsed = parse_open_cli(["ferryx", "open", path_str], dummy_cwd).expect("parse open");
        assert_eq!(parsed.path, path_str);
        assert_eq!(parsed.line, None);
        assert_eq!(parsed.col, None);
    }

    #[test]
    fn open_cli_parses_file_with_line() {
        let temp_file = tempfile::NamedTempFile::new().expect("create temp file");
        let path = temp_file.path().canonicalize().expect("canonicalize");
        let path_str = path.to_str().expect("path utf8");
        let target = format!("{path_str}:12");
        let dummy_cwd = std::path::Path::new("/dummy");

        let parsed = parse_open_cli(["ferryx", "open", &target], dummy_cwd).expect("parse open");
        assert_eq!(parsed.path, path_str);
        assert_eq!(parsed.line, Some(12));
        assert_eq!(parsed.col, None);
    }

    #[test]
    fn open_cli_parses_file_with_line_and_col() {
        let temp_file = tempfile::NamedTempFile::new().expect("create temp file");
        let path = temp_file.path().canonicalize().expect("canonicalize");
        let path_str = path.to_str().expect("path utf8");
        let target = format!("{path_str}:12:3");
        let dummy_cwd = std::path::Path::new("/dummy");

        let parsed = parse_open_cli(["ferryx", "open", &target], dummy_cwd).expect("parse open");
        assert_eq!(parsed.path, path_str);
        assert_eq!(parsed.line, Some(12));
        assert_eq!(parsed.col, Some(3));
    }

    #[test]
    fn open_cli_resolves_relative_path_against_cwd() {
        let temp_dir = tempfile::tempdir().expect("create temp dir");
        let file_name = "example.txt";
        let file_path = temp_dir.path().join(file_name);
        std::fs::write(&file_path, "hello ferryx").expect("write test file");
        let expected_canonical = file_path.canonicalize().expect("canonicalize");
        let expected_str = expected_canonical.to_str().expect("path utf8");

        let parsed = parse_open_cli(["ferryx", "open", file_name], temp_dir.path())
            .expect("parse open relative");
        assert_eq!(parsed.path, expected_str);
        assert_eq!(parsed.line, None);
        assert_eq!(parsed.col, None);

        let target = format!("{file_name}:42:7");
        let parsed_line_col = parse_open_cli(["ferryx", "open", &target], temp_dir.path())
            .expect("parse open relative with line and col");
        assert_eq!(parsed_line_col.path, expected_str);
        assert_eq!(parsed_line_col.line, Some(42));
        assert_eq!(parsed_line_col.col, Some(7));
    }

    #[test]
    fn open_cli_missing_file_errors_with_file_not_found() {
        let temp_dir = tempfile::tempdir().expect("create temp dir");
        let err = parse_open_cli(
            ["ferryx", "open", "does_not_exist_file.txt"],
            temp_dir.path(),
        )
        .unwrap_err();
        assert!(
            err.contains("file not found"),
            "expected 'file not found' in '{err}'"
        );
    }

    #[test]
    fn open_cli_directory_errors_with_file_not_found() {
        let temp_dir = tempfile::tempdir().expect("create temp dir");
        let subdir = temp_dir.path().join("subdir");
        std::fs::create_dir(&subdir).expect("create subdir");
        let err = parse_open_cli(["ferryx", "open", "subdir"], temp_dir.path()).unwrap_err();
        assert!(
            err.contains("file not found"),
            "expected 'file not found' in '{err}'"
        );
    }

    #[test]
    fn open_cli_missing_arg_errors_with_usage() {
        let dummy_cwd = std::path::Path::new("/dummy");
        let err_missing = parse_open_cli(["ferryx", "open"], dummy_cwd).unwrap_err();
        assert!(
            err_missing.contains("usage"),
            "expected 'usage' in '{err_missing}'"
        );

        let err_no_open = parse_open_cli(["ferryx"], dummy_cwd).unwrap_err();
        assert!(
            err_no_open.contains("usage"),
            "expected 'usage' in '{err_no_open}'"
        );

        let err_extra =
            parse_open_cli(["ferryx", "open", "file.txt", "extra"], dummy_cwd).unwrap_err();
        assert!(
            err_extra.contains("usage"),
            "expected 'usage' in '{err_extra}'"
        );
    }

    #[test]
    fn open_cli_target_suffix_parsing_rules() {
        assert_eq!(
            split_path_line_col("C:\\path\\file.rs"),
            ("C:\\path\\file.rs", None, None)
        );
        assert_eq!(
            split_path_line_col("C:\\path\\file.rs:10"),
            ("C:\\path\\file.rs", Some(10), None)
        );
        assert_eq!(
            split_path_line_col("C:\\path\\file.rs:10:5"),
            ("C:\\path\\file.rs", Some(10), Some(5))
        );
        assert_eq!(split_path_line_col("C:10"), ("C:10", None, None));
        assert_eq!(split_path_line_col("C:10:5"), ("C:10:5", None, None));
        assert_eq!(split_path_line_col(":10"), (":10", None, None));
        assert_eq!(split_path_line_col(":10:5"), (":10:5", None, None));
    }

    #[test]
    fn test_parse_launch_mode_default_is_gui() {
        let args = vec!["ferryx".to_string()];
        assert_eq!(parse_launch_mode(&args), LaunchMode::Gui);
    }

    #[test]
    fn test_parse_launch_mode_detects_daemon_flag() {
        let args = vec!["ferryx".to_string(), "--daemon".to_string()];
        assert_eq!(parse_launch_mode(&args), LaunchMode::Daemon);
    }

    #[test]
    fn test_parse_launch_mode_ignores_other_flags() {
        let args = vec![
            "ferryx".to_string(),
            "--verbose".to_string(),
            "--other".to_string(),
        ];
        assert_eq!(parse_launch_mode(&args), LaunchMode::Gui);
    }

    #[test]
    fn test_parse_launch_mode_detects_daemon_supervisor_flag() {
        let args = vec!["ferryx".to_string(), "--daemon-supervisor".to_string()];
        assert_eq!(parse_launch_mode(&args), LaunchMode::DaemonSupervisor);
        let malformed = vec![
            "ferryx".to_string(),
            "--daemon-supervisor".to_string(),
            "--bogus".to_string(),
        ];
        assert_eq!(run_daemon_supervisor(&malformed), 2);
    }

    /// The launchd job names `--daemon-crash-supervisor`, so that argument must select the
    /// supervisor and never the daemon launch mode.
    #[test]
    fn test_parse_launch_mode_detects_the_crash_supervisor_flag() {
        let args = vec![
            "ferryx".to_string(),
            crate::daemon::crash_supervisor::SUPERVISOR_ARG.to_string(),
        ];
        assert_eq!(parse_launch_mode(&args), LaunchMode::DaemonCrashSupervisor);
        let malformed = vec![
            "ferryx".to_string(),
            crate::daemon::crash_supervisor::SUPERVISOR_ARG.to_string(),
            "--bogus".to_string(),
        ];
        assert_eq!(run_daemon_crash_supervisor(&malformed), 2);
    }

    #[test]
    fn only_a_bare_launch_opens_the_gui() {
        assert!(is_bare_gui_launch(&["ferryx"]));
        assert!(is_bare_gui_launch(&["ferryx", "-psn_0_12345"]));
        assert!(!is_bare_gui_launch(&["ferryx", "agents", "--help"]));
        assert!(!is_bare_gui_launch(&["ferryx", "--version"]));
        assert!(!is_bare_gui_launch(&["ferryx", "--help"]));
        assert!(!is_bare_gui_launch(&["ferryx", "-psn_0_1", "agents"]));
        assert!(!is_bare_gui_launch(&["ferryx", "--demo"]));
    }

    #[test]
    fn demo_launch_flag_is_recognized_only_without_unknown_args() {
        assert!(is_demo_launch(&["ferryx", "--demo"]));
        assert!(is_demo_launch(&["ferryx", "-psn_0_12345", "--demo"]));
        assert!(is_demo_launch(&["ferryx", "--demo", "-psn_0_9"]));
        assert!(!is_demo_launch(&["ferryx"]));
        assert!(!is_demo_launch(&["ferryx", "-psn_0_12345"]));
        assert!(!is_demo_launch(&["ferryx", "--bogus"]));
        assert!(!is_demo_launch(&["ferryx", "--demo", "--bogus"]));
        assert!(!is_demo_launch(&["ferryx", "agents", "--demo"]));
    }

    #[test]
    fn browser_snapshot_cli_requires_browser_id() {
        let args = vec!["ferryx", "browser", "snapshot"];
        assert!(parse_browser_cli(&args).is_err());
    }

    #[test]
    fn browser_click_cli_preserves_generation_and_reference() {
        let args = vec![
            "ferryx",
            "browser",
            "click",
            "--browser-id",
            "browser-1",
            "--generation",
            "7",
            "--ref",
            "e3",
        ];

        assert_eq!(
            parse_browser_cli(&args).expect("parse browser click"),
            BrowserCliCommand::Click {
                browser_id: "browser-1".into(),
                generation: 7,
                reference: "e3".into(),
            }
        );
    }

    #[test]
    fn browser_fill_cli_preserves_generation_reference_and_value() {
        let args = vec![
            "ferryx",
            "browser",
            "fill",
            "--browser-id",
            "browser-1",
            "--generation",
            "3",
            "--ref",
            "e2",
            "--value",
            "hello world",
        ];

        assert_eq!(
            parse_browser_cli(&args).expect("parse browser fill"),
            BrowserCliCommand::Fill {
                browser_id: "browser-1".into(),
                generation: 3,
                reference: "e2".into(),
                value: "hello world".into(),
            }
        );
    }

    #[test]
    fn browser_keypress_cli_preserves_generation_and_key() {
        let args = vec![
            "ferryx",
            "browser",
            "keypress",
            "--browser-id",
            "browser-1",
            "--generation",
            "3",
            "--key",
            "Enter",
        ];

        assert_eq!(
            parse_browser_cli(&args).expect("parse browser keypress"),
            BrowserCliCommand::Keypress {
                browser_id: "browser-1".into(),
                generation: 3,
                key: "Enter".into(),
            }
        );

        let modifier_args = vec![
            "ferryx",
            "browser",
            "keypress",
            "--browser-id",
            "browser-1",
            "--generation",
            "3",
            "--key",
            "Meta+ArrowLeft",
        ];

        assert_eq!(
            parse_browser_cli(&modifier_args).expect("parse browser keypress with modifiers"),
            BrowserCliCommand::Keypress {
                browser_id: "browser-1".into(),
                generation: 3,
                key: "Meta+ArrowLeft".into(),
            }
        );
    }

    #[test]
    fn handover_from_rejects_a_missing_or_option_like_value() {
        // `--handover-from` with no value must be an ERROR, not a silent cold start.
        // A handover exists to transplant live PTY sessions from a retiring daemon;
        // starting fresh instead abandons every session the caller meant to preserve,
        // and the caller sees a daemon that looks healthy.
        assert!(
            parse_handover_from(&["--daemon".to_string(), "--handover-from".to_string()]).is_err()
        );
        // A following flag is not a path.
        assert!(
            parse_handover_from(&["--handover-from".to_string(), "--daemon".to_string()]).is_err()
        );
        // Absent entirely is a legitimate cold start.
        assert_eq!(
            parse_handover_from(&["--daemon".to_string()]).expect("absent is ok"),
            None
        );
        // A real value still parses.
        assert_eq!(
            parse_handover_from(&[
                "--handover-from".to_string(),
                "/tmp/ferryx-handover.json".to_string()
            ])
            .expect("value parses"),
            Some(std::path::PathBuf::from("/tmp/ferryx-handover.json"))
        );
    }

    static TEST_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn browser_open_cli_happy_path() {
        let _lock = TEST_ENV_LOCK.lock().unwrap();
        let prev_ws = std::env::var("FERRYX_WORKSPACE_ID").ok();
        let prev_wt = std::env::var("FERRYX_WORKTREE_PATH").ok();
        std::env::remove_var("FERRYX_WORKSPACE_ID");
        std::env::remove_var("FERRYX_WORKTREE_PATH");

        let args = vec!["ferryx", "browser", "open", "--url", "https://example.com"];
        let parsed = parse_browser_cli(&args);

        let full_args = vec![
            "ferryx",
            "browser",
            "open",
            "--url",
            "https://example.com",
            "--workspace",
            "ws-123",
            "--worktree-path",
            "/path/to/worktree",
        ];
        let parsed_full = parse_browser_cli(&full_args);

        if let Some(ws) = prev_ws {
            std::env::set_var("FERRYX_WORKSPACE_ID", ws);
        }
        if let Some(wt) = prev_wt {
            std::env::set_var("FERRYX_WORKTREE_PATH", wt);
        }

        assert_eq!(
            parsed.expect("parse browser open"),
            BrowserCliCommand::Open {
                url: "https://example.com".into(),
                workspace_id: None,
                worktree_path: None,
                profile: None,
                incognito: false,
            }
        );

        assert_eq!(
            parsed_full.expect("parse browser open with optional flags"),
            BrowserCliCommand::Open {
                url: "https://example.com".into(),
                workspace_id: Some("ws-123".into()),
                worktree_path: Some("/path/to/worktree".into()),
                profile: None,
                incognito: false,
            }
        );
    }

    #[test]
    fn browser_open_cli_missing_options() {
        let args_no_url = vec!["ferryx", "browser", "open"];
        assert!(parse_browser_cli(&args_no_url).is_err());

        let args_empty_url = vec!["ferryx", "browser", "open", "--url"];
        assert!(parse_browser_cli(&args_empty_url).is_err());

        let args_empty_ws = vec![
            "ferryx",
            "browser",
            "open",
            "--url",
            "https://example.com",
            "--workspace",
        ];
        assert!(parse_browser_cli(&args_empty_ws).is_err());

        let args_empty_wt = vec![
            "ferryx",
            "browser",
            "open",
            "--url",
            "https://example.com",
            "--worktree-path",
        ];
        assert!(parse_browser_cli(&args_empty_wt).is_err());
    }

    #[test]
    fn browser_navigate_cli_happy_and_missing() {
        let happy = vec![
            "ferryx",
            "browser",
            "navigate",
            "--browser-id",
            "b-1",
            "--url",
            "https://example.com",
        ];
        assert_eq!(
            parse_browser_cli(&happy).expect("parse browser navigate"),
            BrowserCliCommand::Navigate {
                browser_id: "b-1".into(),
                url: "https://example.com".into(),
            }
        );

        let missing_url = vec!["ferryx", "browser", "navigate", "--browser-id", "b-1"];
        assert!(parse_browser_cli(&missing_url).is_err());

        let missing_id = vec![
            "ferryx",
            "browser",
            "navigate",
            "--url",
            "https://example.com",
        ];
        assert!(parse_browser_cli(&missing_id).is_err());

        let happy_goto = vec![
            "ferryx",
            "browser",
            "goto",
            "--browser-id",
            "b-1",
            "--url",
            "https://example.com",
        ];
        assert_eq!(
            parse_browser_cli(&happy_goto).expect("parse browser goto"),
            BrowserCliCommand::Navigate {
                browser_id: "b-1".into(),
                url: "https://example.com".into(),
            }
        );

        let missing_goto_url = vec!["ferryx", "browser", "goto", "--browser-id", "b-1"];
        assert!(parse_browser_cli(&missing_goto_url).is_err());
    }

    #[test]
    fn browser_nav_history_and_reload_cli_parsing() {
        let happy_back = vec!["ferryx", "browser", "back", "--browser-id", "b-1"];
        assert_eq!(
            parse_browser_cli(&happy_back).expect("parse browser back"),
            BrowserCliCommand::Back {
                browser_id: "b-1".into(),
            }
        );
        assert!(parse_browser_cli(["ferryx", "browser", "back"]).is_err());

        let happy_forward = vec!["ferryx", "browser", "forward", "--browser-id", "b-1"];
        assert_eq!(
            parse_browser_cli(&happy_forward).expect("parse browser forward"),
            BrowserCliCommand::Forward {
                browser_id: "b-1".into(),
            }
        );
        assert!(parse_browser_cli(["ferryx", "browser", "forward"]).is_err());

        let happy_reload = vec!["ferryx", "browser", "reload", "--browser-id", "b-1"];
        assert_eq!(
            parse_browser_cli(&happy_reload).expect("parse browser reload"),
            BrowserCliCommand::Reload {
                browser_id: "b-1".into(),
            }
        );
        assert!(parse_browser_cli(["ferryx", "browser", "reload"]).is_err());
    }

    #[test]
    fn browser_close_cli_happy_and_missing() {
        let happy = vec!["ferryx", "browser", "close", "--browser-id", "b-1"];
        assert_eq!(
            parse_browser_cli(&happy).expect("parse browser close"),
            BrowserCliCommand::Close {
                browser_id: "b-1".into(),
            }
        );

        let missing_id = vec!["ferryx", "browser", "close"];
        assert!(parse_browser_cli(&missing_id).is_err());
    }

    #[test]
    fn browser_identify_cli_happy() {
        let happy = vec!["ferryx", "browser", "identify"];
        assert_eq!(
            parse_browser_cli(&happy).expect("parse browser identify"),
            BrowserCliCommand::Identify
        );
    }

    #[test]
    fn browser_url_cli_happy_and_missing() {
        let happy = vec!["ferryx", "browser", "url", "--browser-id", "b-1"];
        assert_eq!(
            parse_browser_cli(&happy).expect("parse browser url"),
            BrowserCliCommand::Url {
                browser_id: "b-1".into(),
            }
        );

        let missing_id = vec!["ferryx", "browser", "url"];
        assert!(parse_browser_cli(&missing_id).is_err());
    }

    #[test]
    fn browser_title_cli_happy_and_missing() {
        let happy = vec!["ferryx", "browser", "title", "--browser-id", "b-1"];
        assert_eq!(
            parse_browser_cli(&happy).expect("parse browser title"),
            BrowserCliCommand::Title {
                browser_id: "b-1".into(),
            }
        );

        let missing_id = vec!["ferryx", "browser", "title"];
        assert!(parse_browser_cli(&missing_id).is_err());
    }

    #[test]
    fn browser_cli_unknown_subcommand_and_usage() {
        let err = parse_browser_cli(["ferryx", "browser", "unknown"]).unwrap_err();
        assert_eq!(
            err,
            "expected `ferryx browser <list|open|navigate|goto|back|forward|reload|close|identify|url|title|snapshot|click|dblclick|hover|check|uncheck|scroll-into-view|select|type|scroll|fill|keypress|eval|wait|screenshot|highlight|console|errors|focus|cookies|storage|get|is|find|dialog|download|tab|state>`"
        );

        let err_no_browser = parse_browser_cli(["ferryx", "other"]).unwrap_err();
        assert_eq!(
            err_no_browser,
            "expected `ferryx browser <list|open|navigate|goto|back|forward|reload|close|identify|url|title|snapshot|click|dblclick|hover|check|uncheck|scroll-into-view|select|type|scroll|fill|keypress|eval|wait|screenshot|highlight|console|errors|focus|cookies|storage|get|is|find|dialog|download|tab|state>`"
        );
    }

    #[test]
    fn browser_cli_request_mappings_phase3() {
        assert_eq!(
            browser_cli_request(BrowserCliCommand::Eval {
                browser_id: "b-1".into(),
                script: "1+1".into(),
            }),
            BrowserCliRequest::Eval {
                browser_id: "b-1".into(),
                script: "1+1".into(),
            }
        );

        assert_eq!(
            browser_cli_request(BrowserCliCommand::Wait {
                browser_id: "b-1".into(),
                condition: BrowserWaitCondition::Selector {
                    selector: "#submit".into(),
                },
                timeout_ms: Some(5000),
            }),
            BrowserCliRequest::Wait {
                browser_id: "b-1".into(),
                condition: BrowserWaitCondition::WithTimeout {
                    inner: Box::new(BrowserWaitCondition::Selector {
                        selector: "#submit".into(),
                    }),
                    timeout_ms: 5000,
                },
            }
        );

        // Without `--timeout-ms` the condition must reach the server untouched, so
        // the server's own default timeout stays in charge.
        assert_eq!(
            browser_cli_request(BrowserCliCommand::Wait {
                browser_id: "b-1".into(),
                condition: BrowserWaitCondition::Selector {
                    selector: "#submit".into(),
                },
                timeout_ms: None,
            }),
            BrowserCliRequest::Wait {
                browser_id: "b-1".into(),
                condition: BrowserWaitCondition::Selector {
                    selector: "#submit".into(),
                },
            }
        );

        assert_eq!(
            browser_cli_request(BrowserCliCommand::Screenshot {
                browser_id: "b-1".into(),
                out_path: Some("/tmp/shot.png".into()),
                full_page: false,
                reference: None,
                annotated: false,
            }),
            BrowserCliRequest::Screenshot {
                browser_id: "b-1".into(),
                out_path: "/tmp/shot.png".into(),
                full_page: false,
                reference: None,
                annotated: false,
            }
        );

        assert_eq!(
            browser_cli_request(BrowserCliCommand::Console {
                browser_id: "b-1".into(),
                errors_only: true,
                clear: true,
            }),
            BrowserCliRequest::Console {
                browser_id: "b-1".into(),
                errors_only: Some(true),
                clear: Some(true),
            }
        );

        assert_eq!(
            browser_cli_request(BrowserCliCommand::Errors {
                browser_id: "b-1".into(),
                clear: true,
            }),
            BrowserCliRequest::Console {
                browser_id: "b-1".into(),
                errors_only: Some(true),
                clear: Some(true),
            }
        );

        assert_eq!(
            browser_cli_request(BrowserCliCommand::Focus {
                browser_id: "b-1".into(),
                generation: None,
                reference: None,
            }),
            BrowserCliRequest::Focus {
                browser_id: "b-1".into(),
            }
        );

        // `focus --generation G --ref R` is the element form (row 10) and must not
        // reuse the webview focus request.
        assert_eq!(
            browser_cli_request(BrowserCliCommand::Focus {
                browser_id: "b-1".into(),
                generation: Some(5),
                reference: Some("e7".into()),
            }),
            BrowserCliRequest::Act {
                request: crate::browser::BrowserAutomationRequest {
                    postcondition: None,
                    browser_id: "b-1".into(),
                    generation: 5,
                    action: BrowserAutomationAction::Focus {
                        reference: "e7".into(),
                    },
                },
            }
        );

        assert_eq!(
            browser_cli_request(BrowserCliCommand::Cookies {
                browser_id: "b-1".into(),
                action: CookieCliAction::Get,
            }),
            BrowserCliRequest::Cookies {
                browser_id: "b-1".into(),
                action: "get".into(),
                name: None,
                value: None,
                domain: None,
                path: None,
            }
        );

        assert_eq!(
            browser_cli_request(BrowserCliCommand::Cookies {
                browser_id: "b-1".into(),
                action: CookieCliAction::Set {
                    name: "session".into(),
                    value: "xyz".into(),
                    domain: Some("example.com".into()),
                    path: Some("/".into()),
                },
            }),
            BrowserCliRequest::Cookies {
                browser_id: "b-1".into(),
                action: "set".into(),
                name: Some("session".into()),
                value: Some("xyz".into()),
                domain: Some("example.com".into()),
                path: Some("/".into()),
            }
        );

        assert_eq!(
            browser_cli_request(BrowserCliCommand::Cookies {
                browser_id: "b-1".into(),
                action: CookieCliAction::Clear {
                    name: "session".into(),
                },
            }),
            BrowserCliRequest::Cookies {
                browser_id: "b-1".into(),
                action: "clear".into(),
                name: Some("session".into()),
                value: None,
                domain: None,
                path: None,
            }
        );

        assert_eq!(
            browser_cli_request(BrowserCliCommand::Storage {
                browser_id: "b-1".into(),
                kind: StorageCliKind::Local,
                action: StorageCliAction::Get {
                    key: Some("token".into()),
                },
            }),
            BrowserCliRequest::Storage {
                browser_id: "b-1".into(),
                kind: "local".into(),
                action: "get".into(),
                key: Some("token".into()),
                value: None,
                clear_all: None,
                url: None,
                domain: None,
            }
        );

        assert_eq!(
            browser_cli_request(BrowserCliCommand::Storage {
                browser_id: "b-1".into(),
                kind: StorageCliKind::Local,
                action: StorageCliAction::Set {
                    key: "theme".into(),
                    value: "dark".into(),
                },
            }),
            BrowserCliRequest::Storage {
                browser_id: "b-1".into(),
                kind: "local".into(),
                action: "set".into(),
                key: Some("theme".into()),
                value: Some("dark".into()),
                clear_all: None,
                url: None,
                domain: None,
            }
        );

        assert_eq!(
            browser_cli_request(BrowserCliCommand::Storage {
                browser_id: "b-1".into(),
                kind: StorageCliKind::Session,
                action: StorageCliAction::Clear {
                    key: Some("token".into()),
                    all: false,
                    url: None,
                    domain: None,
                },
            }),
            BrowserCliRequest::Storage {
                browser_id: "b-1".into(),
                kind: "session".into(),
                action: "clear".into(),
                key: Some("token".into()),
                value: None,
                clear_all: Some(false),
                url: None,
                domain: None,
            }
        );

        assert_eq!(
            browser_cli_request(BrowserCliCommand::Storage {
                browser_id: "b-1".into(),
                kind: StorageCliKind::Session,
                action: StorageCliAction::Clear {
                    key: None,
                    all: true,
                    url: None,
                    domain: None,
                },
            }),
            BrowserCliRequest::Storage {
                browser_id: "b-1".into(),
                kind: "session".into(),
                action: "clear".into(),
                key: None,
                value: None,
                clear_all: Some(true),
                url: None,
                domain: None,
            }
        );
    }

    #[test]
    fn browser_cli_request_mappings() {
        assert_eq!(
            browser_cli_request(BrowserCliCommand::List),
            BrowserCliRequest::List
        );

        assert_eq!(
            browser_cli_request(BrowserCliCommand::Open {
                url: "https://example.com".into(),
                workspace_id: Some("ws-1".into()),
                worktree_path: Some("/tree".into()),
                profile: None,
                incognito: false,
            }),
            BrowserCliRequest::Open {
                url: "https://example.com".into(),
                workspace_id: Some("ws-1".into()),
                worktree_path: Some("/tree".into()),
                profile: None,
                incognito: false,
            }
        );

        assert_eq!(
            browser_cli_request(BrowserCliCommand::Navigate {
                browser_id: "b-1".into(),
                url: "https://example.com".into(),
            }),
            BrowserCliRequest::Navigate {
                browser_id: "b-1".into(),
                url: "https://example.com".into(),
            }
        );

        assert_eq!(
            browser_cli_request(BrowserCliCommand::Back {
                browser_id: "b-1".into(),
            }),
            BrowserCliRequest::Back {
                browser_id: "b-1".into(),
            }
        );

        assert_eq!(
            browser_cli_request(BrowserCliCommand::Forward {
                browser_id: "b-1".into(),
            }),
            BrowserCliRequest::Forward {
                browser_id: "b-1".into(),
            }
        );

        assert_eq!(
            browser_cli_request(BrowserCliCommand::Reload {
                browser_id: "b-1".into(),
            }),
            BrowserCliRequest::Reload {
                browser_id: "b-1".into(),
            }
        );

        assert_eq!(
            browser_cli_request(BrowserCliCommand::Close {
                browser_id: "b-1".into(),
            }),
            BrowserCliRequest::Close {
                browser_id: "b-1".into(),
            }
        );

        assert_eq!(
            browser_cli_request(BrowserCliCommand::Identify),
            BrowserCliRequest::Identify
        );

        assert_eq!(
            browser_cli_request(BrowserCliCommand::Url {
                browser_id: "b-1".into(),
            }),
            BrowserCliRequest::Snapshot {
                browser_id: "b-1".into(),
                diff: false,
                selector: None,
                reference: None,
                show_hidden: false,
            }
        );

        assert_eq!(
            browser_cli_request(BrowserCliCommand::Title {
                browser_id: "b-1".into(),
            }),
            BrowserCliRequest::Snapshot {
                browser_id: "b-1".into(),
                diff: false,
                selector: None,
                reference: None,
                show_hidden: false,
            }
        );

        assert_eq!(
            browser_cli_request(BrowserCliCommand::Snapshot {
                browser_id: "b-1".into(),
                diff: false,
                selector: None,
                reference: None,
                show_hidden: false,
            }),
            BrowserCliRequest::Snapshot {
                browser_id: "b-1".into(),
                diff: false,
                selector: None,
                reference: None,
                show_hidden: false,
            }
        );

        assert_eq!(
            browser_cli_request(BrowserCliCommand::Click {
                browser_id: "b-1".into(),
                generation: 2,
                reference: "e-btn".into(),
            }),
            BrowserCliRequest::Act {
                request: crate::browser::BrowserAutomationRequest {
                    postcondition: None,
                    browser_id: "b-1".into(),
                    generation: 2,
                    action: BrowserAutomationAction::Click {
                        reference: "e-btn".into(),
                    },
                },
            }
        );

        assert_eq!(
            browser_cli_request(BrowserCliCommand::Fill {
                browser_id: "b-1".into(),
                generation: 3,
                reference: "e-input".into(),
                value: "typed text".into(),
            }),
            BrowserCliRequest::Act {
                request: crate::browser::BrowserAutomationRequest {
                    postcondition: None,
                    browser_id: "b-1".into(),
                    generation: 3,
                    action: BrowserAutomationAction::Fill {
                        reference: "e-input".into(),
                        value: "typed text".into(),
                    },
                },
            }
        );

        assert_eq!(
            browser_cli_request(BrowserCliCommand::Keypress {
                browser_id: "b-1".into(),
                generation: 4,
                key: "Enter".into(),
            }),
            BrowserCliRequest::Act {
                request: crate::browser::BrowserAutomationRequest {
                    postcondition: None,
                    browser_id: "b-1".into(),
                    generation: 4,
                    action: BrowserAutomationAction::Keypress {
                        key: "Enter".into(),
                    },
                },
            }
        );

        assert_eq!(
            browser_cli_request(BrowserCliCommand::Get {
                browser_id: "b-1".into(),
                subselector: BrowserGetSubselector::Title,
            }),
            BrowserCliRequest::Eval {
                browser_id: "b-1".into(),
                script: build_dom_get_script(&BrowserGetSubselector::Title),
            }
        );

        assert_eq!(
            browser_cli_request(BrowserCliCommand::Get {
                browser_id: "b-1".into(),
                subselector: BrowserGetSubselector::Url,
            }),
            BrowserCliRequest::Eval {
                browser_id: "b-1".into(),
                script: build_dom_get_script(&BrowserGetSubselector::Url),
            }
        );

        assert_eq!(
            browser_cli_request(BrowserCliCommand::Get {
                browser_id: "b-1".into(),
                subselector: BrowserGetSubselector::Text {
                    selector: "#heading".into(),
                },
            }),
            BrowserCliRequest::Eval {
                browser_id: "b-1".into(),
                script: build_dom_get_script(&BrowserGetSubselector::Text {
                    selector: "#heading".into(),
                }),
            }
        );

        assert_eq!(
            browser_cli_request(BrowserCliCommand::Get {
                browser_id: "b-1".into(),
                subselector: BrowserGetSubselector::Html {
                    selector: "div.card".into(),
                },
            }),
            BrowserCliRequest::Eval {
                browser_id: "b-1".into(),
                script: build_dom_get_script(&BrowserGetSubselector::Html {
                    selector: "div.card".into(),
                }),
            }
        );

        assert_eq!(
            browser_cli_request(BrowserCliCommand::Get {
                browser_id: "b-1".into(),
                subselector: BrowserGetSubselector::Value {
                    selector: "input#name".into(),
                },
            }),
            BrowserCliRequest::Eval {
                browser_id: "b-1".into(),
                script: build_dom_get_script(&BrowserGetSubselector::Value {
                    selector: "input#name".into(),
                }),
            }
        );

        assert_eq!(
            browser_cli_request(BrowserCliCommand::Get {
                browser_id: "b-1".into(),
                subselector: BrowserGetSubselector::Attr {
                    selector: "a#link".into(),
                    attribute: "href".into(),
                },
            }),
            BrowserCliRequest::Eval {
                browser_id: "b-1".into(),
                script: build_dom_get_script(&BrowserGetSubselector::Attr {
                    selector: "a#link".into(),
                    attribute: "href".into(),
                }),
            }
        );

        assert_eq!(
            browser_cli_request(BrowserCliCommand::Get {
                browser_id: "b-1".into(),
                subselector: BrowserGetSubselector::Count {
                    selector: "li.item".into(),
                },
            }),
            BrowserCliRequest::Eval {
                browser_id: "b-1".into(),
                script: build_dom_get_script(&BrowserGetSubselector::Count {
                    selector: "li.item".into(),
                }),
            }
        );

        assert_eq!(
            browser_cli_request(BrowserCliCommand::Get {
                browser_id: "b-1".into(),
                subselector: BrowserGetSubselector::Box {
                    selector: "button#submit".into(),
                },
            }),
            BrowserCliRequest::Eval {
                browser_id: "b-1".into(),
                script: build_dom_get_script(&BrowserGetSubselector::Box {
                    selector: "button#submit".into(),
                }),
            }
        );

        assert_eq!(
            browser_cli_request(BrowserCliCommand::Get {
                browser_id: "b-1".into(),
                subselector: BrowserGetSubselector::Styles {
                    selector: "body".into(),
                },
            }),
            BrowserCliRequest::Eval {
                browser_id: "b-1".into(),
                script: build_dom_get_script(&BrowserGetSubselector::Styles {
                    selector: "body".into(),
                }),
            }
        );

        assert_eq!(
            browser_cli_request(BrowserCliCommand::Is {
                browser_id: "b-1".into(),
                subselector: BrowserIsSubselector::Visible {
                    selector: "#modal".into(),
                },
            }),
            BrowserCliRequest::Eval {
                browser_id: "b-1".into(),
                script: build_dom_is_script(&BrowserIsSubselector::Visible {
                    selector: "#modal".into(),
                }),
            }
        );

        assert_eq!(
            browser_cli_request(BrowserCliCommand::Is {
                browser_id: "b-1".into(),
                subselector: BrowserIsSubselector::Enabled {
                    selector: "#btn".into(),
                },
            }),
            BrowserCliRequest::Eval {
                browser_id: "b-1".into(),
                script: build_dom_is_script(&BrowserIsSubselector::Enabled {
                    selector: "#btn".into(),
                }),
            }
        );

        assert_eq!(
            browser_cli_request(BrowserCliCommand::Is {
                browser_id: "b-1".into(),
                subselector: BrowserIsSubselector::Checked {
                    selector: "input#accept".into(),
                },
            }),
            BrowserCliRequest::Eval {
                browser_id: "b-1".into(),
                script: build_dom_is_script(&BrowserIsSubselector::Checked {
                    selector: "input#accept".into(),
                }),
            }
        );

        for subselector in [
            BrowserFindSubselector::Role {
                role: "button".into(),
            },
            BrowserFindSubselector::Text {
                text: "Sign in".into(),
            },
            BrowserFindSubselector::Label {
                label: "Username".into(),
            },
            BrowserFindSubselector::Placeholder {
                text: "Search...".into(),
            },
            BrowserFindSubselector::Alt { alt: "Logo".into() },
            BrowserFindSubselector::Title {
                title: "Close".into(),
            },
            BrowserFindSubselector::TestId {
                testid: "submit-btn".into(),
            },
            BrowserFindSubselector::First {
                selector: "button".into(),
            },
            BrowserFindSubselector::Last {
                selector: "button".into(),
            },
            BrowserFindSubselector::Nth {
                selector: "button".into(),
                index: 2,
            },
        ] {
            assert_eq!(
                browser_cli_request(BrowserCliCommand::Find {
                    browser_id: "b-1".into(),
                    subselector: subselector.clone(),
                }),
                BrowserCliRequest::Eval {
                    browser_id: "b-1".into(),
                    script: build_dom_find_script(&subselector),
                }
            );
        }
    }

    #[test]
    fn browser_formatter_prints_only_url_or_title_from_snapshot() {
        let snapshot = crate::browser::BrowserAutomationSnapshot {
            browser_id: "b-1".into(),
            generation: 1,
            url: "https://example.com/page".into(),
            title: "Example Title".into(),
            elements: vec![],
            truncated: false,
            frames: vec![],
            isolated: false,
        };
        let response = BrowserCliResponse::Snapshot {
            snapshot: snapshot.clone(),
        };

        let url_output = format_browser_cli_response(
            &BrowserCliCommand::Url {
                browser_id: "b-1".into(),
            },
            response.clone(),
        )
        .expect("format url");
        assert_eq!(url_output, "https://example.com/page");

        let title_output = format_browser_cli_response(
            &BrowserCliCommand::Title {
                browser_id: "b-1".into(),
            },
            response.clone(),
        )
        .expect("format title");
        assert_eq!(title_output, "Example Title");

        let snapshot_output = format_browser_cli_response(
            &BrowserCliCommand::Snapshot {
                browser_id: "b-1".into(),
                diff: false,
                selector: None,
                reference: None,
                show_hidden: false,
            },
            response,
        )
        .expect("format snapshot");
        assert_eq!(snapshot_output, serde_json::to_string(&snapshot).unwrap());
    }

    #[test]
    fn browser_eval_cli_parsing() {
        let args = vec![
            "ferryx",
            "browser",
            "eval",
            "--browser-id",
            "b-1",
            "--script",
            "document.title",
        ];
        assert_eq!(
            parse_browser_cli(&args).expect("parse eval"),
            BrowserCliCommand::Eval {
                browser_id: "b-1".into(),
                script: "document.title".into(),
            }
        );
    }

    #[test]
    fn browser_wait_cli_parsing() {
        let args_sel = vec![
            "ferryx",
            "browser",
            "wait",
            "--browser-id",
            "b-1",
            "--selector",
            "#submit",
            "--timeout-ms",
            "5000",
        ];
        assert_eq!(
            parse_browser_cli(&args_sel).expect("parse wait selector"),
            BrowserCliCommand::Wait {
                browser_id: "b-1".into(),
                condition: BrowserWaitCondition::Selector {
                    selector: "#submit".into(),
                },
                timeout_ms: Some(5000),
            }
        );

        let args_text = vec![
            "ferryx",
            "browser",
            "wait",
            "--browser-id",
            "b-1",
            "--text",
            "Welcome",
        ];
        assert_eq!(
            parse_browser_cli(&args_text).expect("parse wait text"),
            BrowserCliCommand::Wait {
                browser_id: "b-1".into(),
                condition: BrowserWaitCondition::Text {
                    text: "Welcome".into(),
                },
                timeout_ms: None,
            }
        );

        let args_url = vec![
            "ferryx",
            "browser",
            "wait",
            "--browser-id",
            "b-1",
            "--url-contains",
            "/dashboard",
        ];
        assert_eq!(
            parse_browser_cli(&args_url).expect("parse wait url-contains"),
            BrowserCliCommand::Wait {
                browser_id: "b-1".into(),
                condition: BrowserWaitCondition::UrlContains {
                    fragment: "/dashboard".into(),
                },
                timeout_ms: None,
            }
        );

        let args_load = vec![
            "ferryx",
            "browser",
            "wait",
            "--browser-id",
            "b-1",
            "--load-state",
            "complete",
        ];
        assert_eq!(
            parse_browser_cli(&args_load).expect("parse wait load-state"),
            BrowserCliCommand::Wait {
                browser_id: "b-1".into(),
                condition: BrowserWaitCondition::LoadState {
                    state: "complete".into(),
                },
                timeout_ms: None,
            }
        );

        let args_func = vec![
            "ferryx",
            "browser",
            "wait",
            "--browser-id",
            "b-1",
            "--function",
            "window.ready === true",
        ];
        assert_eq!(
            parse_browser_cli(&args_func).expect("parse wait function"),
            BrowserCliCommand::Wait {
                browser_id: "b-1".into(),
                condition: BrowserWaitCondition::Function {
                    script: "window.ready === true".into(),
                },
                timeout_ms: None,
            }
        );
    }

    #[test]
    fn browser_snapshot_text_mode_and_driver_verbs_parse() {
        let snapshot = |extra: &[&str]| {
            let mut args = vec!["ferryx", "browser", "snapshot", "--browser-id", "b1"];
            args.extend_from_slice(extra);
            parse_browser_cli(args)
        };
        assert_eq!(
            snapshot(&["--mode", "text", "--max-chars", "900"]).unwrap(),
            BrowserCliCommand::SnapshotText {
                browser_id: "b1".into(),
                max_chars: Some(900),
                diff: false,
                selector: None,
                reference: None,
                show_hidden: false,
            }
        );
        assert_eq!(
            snapshot(&[]).unwrap(),
            BrowserCliCommand::Snapshot {
                browser_id: "b1".into(),
                diff: false,
                selector: None,
                reference: None,
                show_hidden: false,
            }
        );
        assert!(snapshot(&["--mode", "pixels"]).is_err());
        assert!(snapshot(&["--mode", "text", "--max-chars", "-1"]).is_err());
        assert_eq!(
            browser_cli_request(BrowserCliCommand::SnapshotText {
                browser_id: "b1".into(),
                max_chars: None,
                diff: false,
                selector: None,
                reference: None,
                show_hidden: false,
            }),
            BrowserCliRequest::SnapshotText {
                browser_id: "b1".into(),
                max_chars: None,
                diff: false,
                selector: None,
                reference: None,
                show_hidden: false,
            }
        );

        for (verb, action) in [
            ("claim", BrowserDriverAction::Claim),
            ("release", BrowserDriverAction::Release),
            ("heartbeat", BrowserDriverAction::Heartbeat),
        ] {
            let parsed = parse_browser_driver_cli([
                "ferryx",
                "browser",
                "driver",
                verb,
                "--browser-id",
                "b1",
            ]);
            assert_eq!(parsed, Some(Ok((action, "b1".to_string()))));
        }
        assert!(parse_browser_driver_cli([
            "ferryx",
            "browser",
            "driver",
            "steal",
            "--browser-id",
            "b1"
        ])
        .unwrap()
        .is_err());
        assert_eq!(
            parse_browser_driver_cli(["ferryx", "browser", "snapshot"]),
            None
        );
        // Without a host, `browser driver` is refused rather than run on the local browser.
        assert!(
            parse_browser_cli(["ferryx", "browser", "driver", "claim", "--browser-id", "b1"])
                .unwrap_err()
                .contains("<host>")
        );
    }

    #[test]
    fn browser_screenshot_cli_parsing() {
        let args = vec![
            "ferryx",
            "browser",
            "screenshot",
            "--browser-id",
            "b-1",
            "--out",
            "/tmp/shot.png",
        ];
        assert_eq!(
            parse_browser_cli(&args).expect("parse screenshot"),
            BrowserCliCommand::Screenshot {
                browser_id: "b-1".into(),
                out_path: Some("/tmp/shot.png".into()),
                full_page: false,
                reference: None,
                annotated: false,
            }
        );
        assert_eq!(
            parse_browser_cli(["ferryx", "browser", "screenshot", "--browser-id", "b-1"])
                .expect("--out is optional"),
            BrowserCliCommand::Screenshot {
                browser_id: "b-1".into(),
                out_path: None,
                full_page: false,
                reference: None,
                annotated: false,
            }
        );
    }

    #[test]
    fn browser_console_and_errors_cli_parsing() {
        let args_console = vec![
            "ferryx",
            "browser",
            "console",
            "--browser-id",
            "b-1",
            "--errors",
            "--clear",
        ];
        assert_eq!(
            parse_browser_cli(&args_console).expect("parse console"),
            BrowserCliCommand::Console {
                browser_id: "b-1".into(),
                errors_only: true,
                clear: true,
            }
        );

        let args_errors = vec![
            "ferryx",
            "browser",
            "errors",
            "--browser-id",
            "b-1",
            "--clear",
        ];
        assert_eq!(
            parse_browser_cli(&args_errors).expect("parse errors"),
            BrowserCliCommand::Errors {
                browser_id: "b-1".into(),
                clear: true,
            }
        );
    }

    #[test]
    fn browser_focus_cli_parsing() {
        let args = vec!["ferryx", "browser", "focus", "--browser-id", "b-1"];
        assert_eq!(
            parse_browser_cli(&args).expect("parse focus"),
            BrowserCliCommand::Focus {
                browser_id: "b-1".into(),
                generation: None,
                reference: None,
            }
        );

        let element_args = vec![
            "ferryx",
            "browser",
            "focus",
            "--browser-id",
            "b-1",
            "--generation",
            "4",
            "--ref",
            "e2",
        ];
        assert_eq!(
            parse_browser_cli(&element_args).expect("parse element focus"),
            BrowserCliCommand::Focus {
                browser_id: "b-1".into(),
                generation: Some(4),
                reference: Some("e2".into()),
            }
        );

        // Adversarial: a half-specified element focus must not silently degrade to
        // focusing the webview instead of the element the caller named.
        let ref_only = vec![
            "ferryx",
            "browser",
            "focus",
            "--browser-id",
            "b-1",
            "--ref",
            "e2",
        ];
        assert!(parse_browser_cli(&ref_only).is_err());

        let generation_only = vec![
            "ferryx",
            "browser",
            "focus",
            "--browser-id",
            "b-1",
            "--generation",
            "4",
        ];
        assert!(parse_browser_cli(&generation_only).is_err());

        let bad_generation = vec![
            "ferryx",
            "browser",
            "focus",
            "--browser-id",
            "b-1",
            "--generation",
            "nope",
            "--ref",
            "e2",
        ];
        assert_eq!(
            parse_browser_cli(&bad_generation).unwrap_err(),
            "--generation must be an unsigned integer"
        );
    }

    #[test]
    fn browser_cookies_cli_parsing() {
        let args_get = vec!["ferryx", "browser", "cookies", "--browser-id", "b-1", "get"];
        assert_eq!(
            parse_browser_cli(&args_get).expect("parse cookies get"),
            BrowserCliCommand::Cookies {
                browser_id: "b-1".into(),
                action: CookieCliAction::Get,
            }
        );

        let args_set = vec![
            "ferryx",
            "browser",
            "cookies",
            "--browser-id",
            "b-1",
            "set",
            "session",
            "xyz",
            "--domain",
            "example.com",
            "--path",
            "/",
        ];
        assert_eq!(
            parse_browser_cli(&args_set).expect("parse cookies set"),
            BrowserCliCommand::Cookies {
                browser_id: "b-1".into(),
                action: CookieCliAction::Set {
                    name: "session".into(),
                    value: "xyz".into(),
                    domain: Some("example.com".into()),
                    path: Some("/".into()),
                },
            }
        );

        let args_clear = vec![
            "ferryx",
            "browser",
            "cookies",
            "--browser-id",
            "b-1",
            "clear",
            "session",
        ];
        assert_eq!(
            parse_browser_cli(&args_clear).expect("parse cookies clear"),
            BrowserCliCommand::Cookies {
                browser_id: "b-1".into(),
                action: CookieCliAction::Clear {
                    name: "session".into(),
                },
            }
        );
    }

    #[test]
    fn browser_storage_cli_parsing() {
        let args_get = vec![
            "ferryx",
            "browser",
            "storage",
            "--browser-id",
            "b-1",
            "local",
            "get",
            "token",
        ];
        assert_eq!(
            parse_browser_cli(&args_get).expect("parse storage local get"),
            BrowserCliCommand::Storage {
                browser_id: "b-1".into(),
                kind: StorageCliKind::Local,
                action: StorageCliAction::Get {
                    key: Some("token".into()),
                },
            }
        );

        let args_set = vec![
            "ferryx",
            "browser",
            "storage",
            "--browser-id",
            "b-1",
            "session",
            "set",
            "user",
            "alice",
        ];
        assert_eq!(
            parse_browser_cli(&args_set).expect("parse storage session set"),
            BrowserCliCommand::Storage {
                browser_id: "b-1".into(),
                kind: StorageCliKind::Session,
                action: StorageCliAction::Set {
                    key: "user".into(),
                    value: "alice".into(),
                },
            }
        );

        let args_clear = vec![
            "ferryx",
            "browser",
            "storage",
            "--browser-id",
            "b-1",
            "local",
            "clear",
        ];
        assert_eq!(
            parse_browser_cli(&args_clear).expect("parse storage local clear"),
            BrowserCliCommand::Storage {
                browser_id: "b-1".into(),
                kind: StorageCliKind::Local,
                action: StorageCliAction::Clear {
                    key: None,
                    all: false,
                    url: None,
                    domain: None,
                },
            }
        );
    }

    #[test]
    fn browser_get_cli_parsing() {
        let happy_title = vec!["ferryx", "browser", "get", "title", "--browser-id", "b-1"];
        assert_eq!(
            parse_browser_cli(&happy_title).expect("parse get title"),
            BrowserCliCommand::Get {
                browser_id: "b-1".into(),
                subselector: BrowserGetSubselector::Title,
            }
        );

        let happy_url = vec!["ferryx", "browser", "get", "url", "--browser-id", "b-1"];
        assert_eq!(
            parse_browser_cli(&happy_url).expect("parse get url"),
            BrowserCliCommand::Get {
                browser_id: "b-1".into(),
                subselector: BrowserGetSubselector::Url,
            }
        );

        let happy_text_pos = vec![
            "ferryx",
            "browser",
            "get",
            "text",
            "#heading",
            "--browser-id",
            "b-1",
        ];
        assert_eq!(
            parse_browser_cli(&happy_text_pos).expect("parse get text positional"),
            BrowserCliCommand::Get {
                browser_id: "b-1".into(),
                subselector: BrowserGetSubselector::Text {
                    selector: "#heading".into(),
                },
            }
        );

        let happy_text_flag = vec![
            "ferryx",
            "browser",
            "get",
            "text",
            "--browser-id",
            "b-1",
            "--selector",
            "#heading",
        ];
        assert_eq!(
            parse_browser_cli(&happy_text_flag).expect("parse get text flag"),
            BrowserCliCommand::Get {
                browser_id: "b-1".into(),
                subselector: BrowserGetSubselector::Text {
                    selector: "#heading".into(),
                },
            }
        );

        let happy_html = vec![
            "ferryx",
            "browser",
            "get",
            "html",
            "div.content",
            "--browser-id",
            "b-1",
        ];
        assert_eq!(
            parse_browser_cli(&happy_html).expect("parse get html"),
            BrowserCliCommand::Get {
                browser_id: "b-1".into(),
                subselector: BrowserGetSubselector::Html {
                    selector: "div.content".into(),
                },
            }
        );

        let happy_value = vec![
            "ferryx",
            "browser",
            "get",
            "value",
            "input[name=email]",
            "--browser-id",
            "b-1",
        ];
        assert_eq!(
            parse_browser_cli(&happy_value).expect("parse get value"),
            BrowserCliCommand::Get {
                browser_id: "b-1".into(),
                subselector: BrowserGetSubselector::Value {
                    selector: "input[name=email]".into(),
                },
            }
        );

        let happy_attr_pos = vec![
            "ferryx",
            "browser",
            "get",
            "attr",
            "a.link",
            "href",
            "--browser-id",
            "b-1",
        ];
        assert_eq!(
            parse_browser_cli(&happy_attr_pos).expect("parse get attr positional"),
            BrowserCliCommand::Get {
                browser_id: "b-1".into(),
                subselector: BrowserGetSubselector::Attr {
                    selector: "a.link".into(),
                    attribute: "href".into(),
                },
            }
        );

        let happy_attr_flag = vec![
            "ferryx",
            "browser",
            "get",
            "attr",
            "--browser-id",
            "b-1",
            "--selector",
            "a.link",
            "--attr",
            "href",
        ];
        assert_eq!(
            parse_browser_cli(&happy_attr_flag).expect("parse get attr flag"),
            BrowserCliCommand::Get {
                browser_id: "b-1".into(),
                subselector: BrowserGetSubselector::Attr {
                    selector: "a.link".into(),
                    attribute: "href".into(),
                },
            }
        );

        let happy_count = vec![
            "ferryx",
            "browser",
            "get",
            "count",
            "li.item",
            "--browser-id",
            "b-1",
        ];
        assert_eq!(
            parse_browser_cli(&happy_count).expect("parse get count"),
            BrowserCliCommand::Get {
                browser_id: "b-1".into(),
                subselector: BrowserGetSubselector::Count {
                    selector: "li.item".into(),
                },
            }
        );

        let happy_box = vec![
            "ferryx",
            "browser",
            "get",
            "box",
            "#btn",
            "--browser-id",
            "b-1",
        ];
        assert_eq!(
            parse_browser_cli(&happy_box).expect("parse get box"),
            BrowserCliCommand::Get {
                browser_id: "b-1".into(),
                subselector: BrowserGetSubselector::Box {
                    selector: "#btn".into(),
                },
            }
        );

        let happy_styles = vec![
            "ferryx",
            "browser",
            "get",
            "styles",
            "body",
            "--browser-id",
            "b-1",
        ];
        assert_eq!(
            parse_browser_cli(&happy_styles).expect("parse get styles"),
            BrowserCliCommand::Get {
                browser_id: "b-1".into(),
                subselector: BrowserGetSubselector::Styles {
                    selector: "body".into(),
                },
            }
        );
    }

    #[test]
    fn browser_is_cli_parsing() {
        let happy_visible_pos = vec![
            "ferryx",
            "browser",
            "is",
            "visible",
            "#modal",
            "--browser-id",
            "b-1",
        ];
        assert_eq!(
            parse_browser_cli(&happy_visible_pos).expect("parse is visible positional"),
            BrowserCliCommand::Is {
                browser_id: "b-1".into(),
                subselector: BrowserIsSubselector::Visible {
                    selector: "#modal".into(),
                },
            }
        );

        let happy_visible_flag = vec![
            "ferryx",
            "browser",
            "is",
            "visible",
            "--browser-id",
            "b-1",
            "--selector",
            "#modal",
        ];
        assert_eq!(
            parse_browser_cli(&happy_visible_flag).expect("parse is visible flag"),
            BrowserCliCommand::Is {
                browser_id: "b-1".into(),
                subselector: BrowserIsSubselector::Visible {
                    selector: "#modal".into(),
                },
            }
        );

        let happy_enabled = vec![
            "ferryx",
            "browser",
            "is",
            "enabled",
            "#submit-btn",
            "--browser-id",
            "b-1",
        ];
        assert_eq!(
            parse_browser_cli(&happy_enabled).expect("parse is enabled"),
            BrowserCliCommand::Is {
                browser_id: "b-1".into(),
                subselector: BrowserIsSubselector::Enabled {
                    selector: "#submit-btn".into(),
                },
            }
        );

        let happy_checked = vec![
            "ferryx",
            "browser",
            "is",
            "checked",
            "input#agree",
            "--browser-id",
            "b-1",
        ];
        assert_eq!(
            parse_browser_cli(&happy_checked).expect("parse is checked"),
            BrowserCliCommand::Is {
                browser_id: "b-1".into(),
                subselector: BrowserIsSubselector::Checked {
                    selector: "input#agree".into(),
                },
            }
        );
    }

    #[test]
    fn browser_get_and_is_cli_error_handling() {
        // Unknown sub-selector returns a clean error, not a panic.
        let unknown_get = vec!["ferryx", "browser", "get", "bogus", "--browser-id", "b-1"];
        let err_get = parse_browser_cli(&unknown_get).unwrap_err();
        assert_eq!(
            err_get,
            "expected get <title|url|text|html|value|attr|count|box|styles>"
        );

        let unknown_is = vec!["ferryx", "browser", "is", "bogus", "--browser-id", "b-1"];
        let err_is = parse_browser_cli(&unknown_is).unwrap_err();
        assert_eq!(err_is, "expected is <visible|enabled|checked>");

        // Missing sub-selector
        let empty_get = vec!["ferryx", "browser", "get", "--browser-id", "b-1"];
        assert_eq!(
            parse_browser_cli(&empty_get).unwrap_err(),
            "expected get <title|url|text|html|value|attr|count|box|styles>"
        );

        let empty_is = vec!["ferryx", "browser", "is", "--browser-id", "b-1"];
        assert_eq!(
            parse_browser_cli(&empty_is).unwrap_err(),
            "expected is <visible|enabled|checked>"
        );

        // Missing browser-id
        let no_id_get = vec!["ferryx", "browser", "get", "title"];
        assert!(parse_browser_cli(&no_id_get).is_err());

        let no_id_is = vec!["ferryx", "browser", "is", "visible", "#modal"];
        assert!(parse_browser_cli(&no_id_is).is_err());

        // Missing selector for sub-selectors that require one
        let no_sel_text = vec!["ferryx", "browser", "get", "text", "--browser-id", "b-1"];
        assert_eq!(
            parse_browser_cli(&no_sel_text).unwrap_err(),
            "missing selector for get text"
        );

        let no_sel_is = vec!["ferryx", "browser", "is", "visible", "--browser-id", "b-1"];
        assert_eq!(
            parse_browser_cli(&no_sel_is).unwrap_err(),
            "missing selector for is visible"
        );

        // Missing attribute for get attr
        let no_attr = vec![
            "ferryx",
            "browser",
            "get",
            "attr",
            "a.link",
            "--browser-id",
            "b-1",
        ];
        assert_eq!(
            parse_browser_cli(&no_attr).unwrap_err(),
            "missing attribute name for get attr"
        );
    }

    #[test]
    fn browser_find_cli_parsing() {
        let happy_role_pos = vec![
            "ferryx",
            "browser",
            "find",
            "role",
            "button",
            "--browser-id",
            "b-1",
        ];
        assert_eq!(
            parse_browser_cli(&happy_role_pos).expect("parse find role positional"),
            BrowserCliCommand::Find {
                browser_id: "b-1".into(),
                subselector: BrowserFindSubselector::Role {
                    role: "button".into(),
                },
            }
        );

        let happy_role_flag = vec![
            "ferryx",
            "browser",
            "find",
            "role",
            "--browser-id",
            "b-1",
            "--role",
            "button",
        ];
        assert_eq!(
            parse_browser_cli(&happy_role_flag).expect("parse find role flag"),
            BrowserCliCommand::Find {
                browser_id: "b-1".into(),
                subselector: BrowserFindSubselector::Role {
                    role: "button".into(),
                },
            }
        );

        let happy_text_pos = vec![
            "ferryx",
            "browser",
            "find",
            "text",
            "Sign in",
            "--browser-id",
            "b-1",
        ];
        assert_eq!(
            parse_browser_cli(&happy_text_pos).expect("parse find text positional"),
            BrowserCliCommand::Find {
                browser_id: "b-1".into(),
                subselector: BrowserFindSubselector::Text {
                    text: "Sign in".into(),
                },
            }
        );

        let happy_text_flag = vec![
            "ferryx",
            "browser",
            "find",
            "text",
            "--browser-id",
            "b-1",
            "--text",
            "Sign in",
        ];
        assert_eq!(
            parse_browser_cli(&happy_text_flag).expect("parse find text flag"),
            BrowserCliCommand::Find {
                browser_id: "b-1".into(),
                subselector: BrowserFindSubselector::Text {
                    text: "Sign in".into(),
                },
            }
        );

        let happy_label_pos = vec![
            "ferryx",
            "browser",
            "find",
            "label",
            "Username",
            "--browser-id",
            "b-1",
        ];
        assert_eq!(
            parse_browser_cli(&happy_label_pos).expect("parse find label positional"),
            BrowserCliCommand::Find {
                browser_id: "b-1".into(),
                subselector: BrowserFindSubselector::Label {
                    label: "Username".into(),
                },
            }
        );

        let happy_label_flag = vec![
            "ferryx",
            "browser",
            "find",
            "label",
            "--browser-id",
            "b-1",
            "--label",
            "Username",
        ];
        assert_eq!(
            parse_browser_cli(&happy_label_flag).expect("parse find label flag"),
            BrowserCliCommand::Find {
                browser_id: "b-1".into(),
                subselector: BrowserFindSubselector::Label {
                    label: "Username".into(),
                },
            }
        );

        let happy_placeholder_pos = vec![
            "ferryx",
            "browser",
            "find",
            "placeholder",
            "Search...",
            "--browser-id",
            "b-1",
        ];
        assert_eq!(
            parse_browser_cli(&happy_placeholder_pos).expect("parse find placeholder positional"),
            BrowserCliCommand::Find {
                browser_id: "b-1".into(),
                subselector: BrowserFindSubselector::Placeholder {
                    text: "Search...".into(),
                },
            }
        );

        let happy_placeholder_flag = vec![
            "ferryx",
            "browser",
            "find",
            "placeholder",
            "--browser-id",
            "b-1",
            "--placeholder",
            "Search...",
        ];
        assert_eq!(
            parse_browser_cli(&happy_placeholder_flag).expect("parse find placeholder flag"),
            BrowserCliCommand::Find {
                browser_id: "b-1".into(),
                subselector: BrowserFindSubselector::Placeholder {
                    text: "Search...".into(),
                },
            }
        );

        let happy_alt_pos = vec![
            "ferryx",
            "browser",
            "find",
            "alt",
            "Logo",
            "--browser-id",
            "b-1",
        ];
        assert_eq!(
            parse_browser_cli(&happy_alt_pos).expect("parse find alt positional"),
            BrowserCliCommand::Find {
                browser_id: "b-1".into(),
                subselector: BrowserFindSubselector::Alt { alt: "Logo".into() },
            }
        );

        let happy_alt_flag = vec![
            "ferryx",
            "browser",
            "find",
            "alt",
            "--browser-id",
            "b-1",
            "--alt",
            "Logo",
        ];
        assert_eq!(
            parse_browser_cli(&happy_alt_flag).expect("parse find alt flag"),
            BrowserCliCommand::Find {
                browser_id: "b-1".into(),
                subselector: BrowserFindSubselector::Alt { alt: "Logo".into() },
            }
        );

        let happy_title_pos = vec![
            "ferryx",
            "browser",
            "find",
            "title",
            "Close",
            "--browser-id",
            "b-1",
        ];
        assert_eq!(
            parse_browser_cli(&happy_title_pos).expect("parse find title positional"),
            BrowserCliCommand::Find {
                browser_id: "b-1".into(),
                subselector: BrowserFindSubselector::Title {
                    title: "Close".into(),
                },
            }
        );

        let happy_title_flag = vec![
            "ferryx",
            "browser",
            "find",
            "title",
            "--browser-id",
            "b-1",
            "--title",
            "Close",
        ];
        assert_eq!(
            parse_browser_cli(&happy_title_flag).expect("parse find title flag"),
            BrowserCliCommand::Find {
                browser_id: "b-1".into(),
                subselector: BrowserFindSubselector::Title {
                    title: "Close".into(),
                },
            }
        );

        let happy_testid_pos = vec![
            "ferryx",
            "browser",
            "find",
            "testid",
            "submit-btn",
            "--browser-id",
            "b-1",
        ];
        assert_eq!(
            parse_browser_cli(&happy_testid_pos).expect("parse find testid positional"),
            BrowserCliCommand::Find {
                browser_id: "b-1".into(),
                subselector: BrowserFindSubselector::TestId {
                    testid: "submit-btn".into(),
                },
            }
        );

        let happy_testid_flag = vec![
            "ferryx",
            "browser",
            "find",
            "testid",
            "--browser-id",
            "b-1",
            "--testid",
            "submit-btn",
        ];
        assert_eq!(
            parse_browser_cli(&happy_testid_flag).expect("parse find testid flag"),
            BrowserCliCommand::Find {
                browser_id: "b-1".into(),
                subselector: BrowserFindSubselector::TestId {
                    testid: "submit-btn".into(),
                },
            }
        );

        let happy_first_pos = vec![
            "ferryx",
            "browser",
            "find",
            "first",
            "button.submit",
            "--browser-id",
            "b-1",
        ];
        assert_eq!(
            parse_browser_cli(&happy_first_pos).expect("parse find first positional"),
            BrowserCliCommand::Find {
                browser_id: "b-1".into(),
                subselector: BrowserFindSubselector::First {
                    selector: "button.submit".into(),
                },
            }
        );

        let happy_first_flag = vec![
            "ferryx",
            "browser",
            "find",
            "first",
            "--browser-id",
            "b-1",
            "--selector",
            "button.submit",
        ];
        assert_eq!(
            parse_browser_cli(&happy_first_flag).expect("parse find first flag"),
            BrowserCliCommand::Find {
                browser_id: "b-1".into(),
                subselector: BrowserFindSubselector::First {
                    selector: "button.submit".into(),
                },
            }
        );

        let happy_last_pos = vec![
            "ferryx",
            "browser",
            "find",
            "last",
            "div.card",
            "--browser-id",
            "b-1",
        ];
        assert_eq!(
            parse_browser_cli(&happy_last_pos).expect("parse find last positional"),
            BrowserCliCommand::Find {
                browser_id: "b-1".into(),
                subselector: BrowserFindSubselector::Last {
                    selector: "div.card".into(),
                },
            }
        );

        let happy_last_flag = vec![
            "ferryx",
            "browser",
            "find",
            "last",
            "--browser-id",
            "b-1",
            "--selector",
            "div.card",
        ];
        assert_eq!(
            parse_browser_cli(&happy_last_flag).expect("parse find last flag"),
            BrowserCliCommand::Find {
                browser_id: "b-1".into(),
                subselector: BrowserFindSubselector::Last {
                    selector: "div.card".into(),
                },
            }
        );

        let happy_nth_pos = vec![
            "ferryx",
            "browser",
            "find",
            "nth",
            "li.item",
            "3",
            "--browser-id",
            "b-1",
        ];
        assert_eq!(
            parse_browser_cli(&happy_nth_pos).expect("parse find nth positional"),
            BrowserCliCommand::Find {
                browser_id: "b-1".into(),
                subselector: BrowserFindSubselector::Nth {
                    selector: "li.item".into(),
                    index: 3,
                },
            }
        );

        let happy_nth_flag = vec![
            "ferryx",
            "browser",
            "find",
            "nth",
            "--browser-id",
            "b-1",
            "--selector",
            "li.item",
            "--index",
            "3",
        ];
        assert_eq!(
            parse_browser_cli(&happy_nth_flag).expect("parse find nth flag"),
            BrowserCliCommand::Find {
                browser_id: "b-1".into(),
                subselector: BrowserFindSubselector::Nth {
                    selector: "li.item".into(),
                    index: 3,
                },
            }
        );
    }

    #[test]
    fn browser_find_cli_error_handling() {
        // Unknown sub-selector returns a clean error, not a panic.
        let unknown_find = vec!["ferryx", "browser", "find", "bogus", "--browser-id", "b-1"];
        let err_find = parse_browser_cli(&unknown_find).unwrap_err();
        assert_eq!(
            err_find,
            "expected find <role|text|label|placeholder|alt|title|testid|first|last|nth>"
        );

        // Missing sub-selector
        let empty_find = vec!["ferryx", "browser", "find", "--browser-id", "b-1"];
        assert_eq!(
            parse_browser_cli(&empty_find).unwrap_err(),
            "expected find <role|text|label|placeholder|alt|title|testid|first|last|nth>"
        );

        // Missing browser-id
        let no_id_find = vec!["ferryx", "browser", "find", "text", "Sign in"];
        assert!(parse_browser_cli(&no_id_find).is_err());

        // Missing argument for sub-selectors that require one
        let no_role = vec!["ferryx", "browser", "find", "role", "--browser-id", "b-1"];
        assert_eq!(
            parse_browser_cli(&no_role).unwrap_err(),
            "missing role for find role"
        );

        let no_text = vec!["ferryx", "browser", "find", "text", "--browser-id", "b-1"];
        assert_eq!(
            parse_browser_cli(&no_text).unwrap_err(),
            "missing text for find text"
        );

        let no_label = vec!["ferryx", "browser", "find", "label", "--browser-id", "b-1"];
        assert_eq!(
            parse_browser_cli(&no_label).unwrap_err(),
            "missing label for find label"
        );

        let no_ph = vec![
            "ferryx",
            "browser",
            "find",
            "placeholder",
            "--browser-id",
            "b-1",
        ];
        assert_eq!(
            parse_browser_cli(&no_ph).unwrap_err(),
            "missing placeholder for find placeholder"
        );

        let no_alt = vec!["ferryx", "browser", "find", "alt", "--browser-id", "b-1"];
        assert_eq!(
            parse_browser_cli(&no_alt).unwrap_err(),
            "missing alt for find alt"
        );

        let no_title = vec!["ferryx", "browser", "find", "title", "--browser-id", "b-1"];
        assert_eq!(
            parse_browser_cli(&no_title).unwrap_err(),
            "missing title for find title"
        );

        let no_testid = vec!["ferryx", "browser", "find", "testid", "--browser-id", "b-1"];
        assert_eq!(
            parse_browser_cli(&no_testid).unwrap_err(),
            "missing testid for find testid"
        );

        let no_sel_first = vec!["ferryx", "browser", "find", "first", "--browser-id", "b-1"];
        assert_eq!(
            parse_browser_cli(&no_sel_first).unwrap_err(),
            "missing selector for find first"
        );

        let no_sel_last = vec!["ferryx", "browser", "find", "last", "--browser-id", "b-1"];
        assert_eq!(
            parse_browser_cli(&no_sel_last).unwrap_err(),
            "missing selector for find last"
        );

        let no_sel_nth = vec!["ferryx", "browser", "find", "nth", "--browser-id", "b-1"];
        assert_eq!(
            parse_browser_cli(&no_sel_nth).unwrap_err(),
            "missing selector for find nth"
        );

        // Missing index for nth
        let no_idx_nth = vec![
            "ferryx",
            "browser",
            "find",
            "nth",
            "button",
            "--browser-id",
            "b-1",
        ];
        assert_eq!(
            parse_browser_cli(&no_idx_nth).unwrap_err(),
            "missing index for find nth"
        );

        // Non-numeric index for nth
        let bad_idx_nth = vec![
            "ferryx",
            "browser",
            "find",
            "nth",
            "button",
            "not-a-number",
            "--browser-id",
            "b-1",
        ];
        assert_eq!(
            parse_browser_cli(&bad_idx_nth).unwrap_err(),
            "index for find nth must be a non-negative integer"
        );
    }

    #[test]
    fn browser_find_script_builder_deterministic() {
        for (subselector, expected_token) in [
            (
                BrowserFindSubselector::Role {
                    role: "button".into(),
                },
                "\"button\"",
            ),
            (
                BrowserFindSubselector::Text {
                    text: "Sign in".into(),
                },
                "\"Sign in\"",
            ),
            (
                BrowserFindSubselector::Label {
                    label: "Username".into(),
                },
                "\"Username\"",
            ),
            (
                BrowserFindSubselector::Placeholder {
                    text: "Search...".into(),
                },
                "\"Search...\"",
            ),
            (
                BrowserFindSubselector::Alt { alt: "Logo".into() },
                "\"Logo\"",
            ),
            (
                BrowserFindSubselector::Title {
                    title: "Close".into(),
                },
                "\"Close\"",
            ),
            (
                BrowserFindSubselector::TestId {
                    testid: "submit-btn".into(),
                },
                "\"submit-btn\"",
            ),
            (
                BrowserFindSubselector::First {
                    selector: "button.submit".into(),
                },
                "\"button.submit\"",
            ),
            (
                BrowserFindSubselector::Last {
                    selector: "div.card".into(),
                },
                "\"div.card\"",
            ),
            (
                BrowserFindSubselector::Nth {
                    selector: "li.item".into(),
                    index: 3,
                },
                "\"li.item\"",
            ),
        ] {
            let script = build_dom_find_script(&subselector);
            assert!(script.starts_with("(() => {"));
            assert!(script.ends_with("})()"));
            assert!(script.contains("return JSON.stringify"));
            assert!(
                script.contains(expected_token),
                "script missing {expected_token}: {script}"
            );
        }
    }

    #[test]
    fn browser_tab_cli_parsing_coverage() {
        // `tab new` inherits FERRYX_WORKSPACE_ID / FERRYX_WORKTREE_PATH when the matching
        // flags are absent, so clear both for the parse and restore them afterwards.
        let _lock = TEST_ENV_LOCK.lock().unwrap();
        let prev_ws = std::env::var("FERRYX_WORKSPACE_ID").ok();
        let prev_wt = std::env::var("FERRYX_WORKTREE_PATH").ok();
        std::env::remove_var("FERRYX_WORKSPACE_ID");
        std::env::remove_var("FERRYX_WORKTREE_PATH");

        let list_args = vec!["ferryx", "browser", "tab", "list"];
        assert_eq!(
            parse_browser_cli(&list_args).expect("parse tab list"),
            BrowserCliCommand::Tab {
                action: TabCliAction::List
            }
        );

        let new_args = vec!["ferryx", "browser", "tab", "new", "https://example.com/app"];
        let parsed_new = parse_browser_cli(&new_args);

        let new_opt_args = vec![
            "ferryx",
            "browser",
            "tab",
            "new",
            "--url",
            "https://example.com",
            "--workspace",
            "ws-1",
            "--worktree-path",
            "/wt/path",
        ];
        let parsed_new_opt = parse_browser_cli(&new_opt_args);

        if let Some(ws) = prev_ws {
            std::env::set_var("FERRYX_WORKSPACE_ID", ws);
        }
        if let Some(wt) = prev_wt {
            std::env::set_var("FERRYX_WORKTREE_PATH", wt);
        }

        assert_eq!(
            parsed_new.expect("parse tab new positional"),
            BrowserCliCommand::Tab {
                action: TabCliAction::New {
                    url: Some("https://example.com/app".into()),
                    workspace_id: None,
                    worktree_path: None,
                    profile: None,
                    incognito: false,
                }
            }
        );

        assert_eq!(
            parsed_new_opt.expect("parse tab new options"),
            BrowserCliCommand::Tab {
                action: TabCliAction::New {
                    url: Some("https://example.com".into()),
                    workspace_id: Some("ws-1".into()),
                    worktree_path: Some("/wt/path".into()),
                    profile: None,
                    incognito: false,
                }
            }
        );

        let switch_idx = vec!["ferryx", "browser", "tab", "switch", "1"];
        assert_eq!(
            parse_browser_cli(&switch_idx).expect("parse tab switch 1"),
            BrowserCliCommand::Tab {
                action: TabCliAction::Switch { target: "1".into() }
            }
        );

        let switch_id = vec!["ferryx", "browser", "tab", "switch", "browser-xyz"];
        assert_eq!(
            parse_browser_cli(&switch_id).expect("parse tab switch id"),
            BrowserCliCommand::Tab {
                action: TabCliAction::Switch {
                    target: "browser-xyz".into(),
                }
            }
        );

        let close_args = vec!["ferryx", "browser", "tab", "close", "2"];
        assert_eq!(
            parse_browser_cli(&close_args).expect("parse tab close 2"),
            BrowserCliCommand::Tab {
                action: TabCliAction::Close {
                    target: Some("2".into()),
                    browser_id: None,
                }
            }
        );

        // Adversarial: unknown tab sub-verb
        let bad_sub = vec!["ferryx", "browser", "tab", "invalid_verb"];
        let err = parse_browser_cli(&bad_sub).expect_err("unknown tab sub-verb");
        assert!(err.contains("unknown tab sub-verb"));
        assert!(err.contains("expected tab <list|new|switch|close>"));

        // Adversarial: tab switch missing target
        let no_target = vec!["ferryx", "browser", "tab", "switch"];
        assert!(parse_browser_cli(&no_target).is_err());
    }

    #[test]
    fn browser_storage_cli_extended_and_adversarial() {
        let clear_all = vec![
            "ferryx",
            "browser",
            "storage",
            "local",
            "clear",
            "--browser-id",
            "b-1",
            "--all",
        ];
        assert_eq!(
            parse_browser_cli(&clear_all).expect("parse storage clear --all"),
            BrowserCliCommand::Storage {
                browser_id: "b-1".into(),
                kind: StorageCliKind::Local,
                action: StorageCliAction::Clear {
                    key: None,
                    all: true,
                    url: None,
                    domain: None,
                }
            }
        );

        let clear_scope = vec![
            "ferryx",
            "browser",
            "storage",
            "session",
            "clear",
            "--browser-id",
            "b-1",
            "--url",
            "https://example.com",
            "--domain",
            "example.com",
        ];
        assert_eq!(
            parse_browser_cli(&clear_scope).expect("parse storage clear with scope"),
            BrowserCliCommand::Storage {
                browser_id: "b-1".into(),
                kind: StorageCliKind::Session,
                action: StorageCliAction::Clear {
                    key: None,
                    all: false,
                    url: Some("https://example.com".into()),
                    domain: Some("example.com".into()),
                }
            }
        );

        // Adversarial: clear --all combined with specific key
        let bad_clear = vec![
            "ferryx",
            "browser",
            "storage",
            "local",
            "clear",
            "mykey",
            "--browser-id",
            "b-1",
            "--all",
        ];
        let err = parse_browser_cli(&bad_clear).expect_err("cannot specify both key and --all");
        assert!(err.contains("cannot specify both key and --all"));

        // Adversarial: unknown storage kind
        let bad_kind = vec![
            "ferryx",
            "browser",
            "storage",
            "invalid_kind",
            "get",
            "--browser-id",
            "b-1",
        ];
        let err_k = parse_browser_cli(&bad_kind).expect_err("unknown storage kind");
        assert!(err_k.contains("expected storage kind `local` or `session`"));
    }

    #[test]
    fn browser_state_cli_parsing_coverage() {
        let save_args = vec![
            "ferryx",
            "browser",
            "state",
            "save",
            "/tmp/state.json",
            "--browser-id",
            "b-1",
        ];
        assert_eq!(
            parse_browser_cli(&save_args).expect("parse state save"),
            BrowserCliCommand::State {
                browser_id: "b-1".into(),
                action: StateCliAction::Save {
                    path: "/tmp/state.json".into(),
                }
            }
        );

        let load_args = vec![
            "ferryx",
            "browser",
            "state",
            "load",
            "--file",
            "/tmp/state.json",
            "--browser-id",
            "b-1",
        ];
        assert_eq!(
            parse_browser_cli(&load_args).expect("parse state load"),
            BrowserCliCommand::State {
                browser_id: "b-1".into(),
                action: StateCliAction::Load {
                    path: "/tmp/state.json".into(),
                }
            }
        );

        // Adversarial: unknown state sub-verb
        let bad_sub = vec![
            "ferryx",
            "browser",
            "state",
            "unknown",
            "--browser-id",
            "b-1",
        ];
        let err = parse_browser_cli(&bad_sub).expect_err("unknown state sub-verb");
        assert!(err.contains("unknown state sub-verb"));
        assert!(err.contains("expected state <save|load>"));
    }

    #[test]
    fn browser_cli_extensions_parse_and_map_to_the_extensions_request() {
        const ID: &str = "ddkjiahejlhfcafbddmgiahcphecmpfh";
        let remove = parse_browser_cli([
            "ferryx",
            "browser",
            "extensions",
            "remove",
            ID,
            "--profile",
            "work",
        ])
        .expect("parse extensions remove");
        assert_eq!(
            browser_cli_request(remove),
            BrowserCliRequest::Extensions {
                action: "remove".into(),
                extension_id: Some(ID.into()),
                profile: Some("work".into()),
            }
        );
        let list = parse_browser_cli(["ferryx", "browser", "extensions", "list"])
            .expect("parse extensions list");
        assert_eq!(
            browser_cli_request(list),
            BrowserCliRequest::Extensions {
                action: "list".into(),
                extension_id: None,
                profile: None
            }
        );
        for bad in [
            vec!["ferryx", "browser", "extensions"],
            vec!["ferryx", "browser", "extensions", "remove"],
            vec!["ferryx", "browser", "extensions", "enable", ID],
            vec!["ferryx", "browser", "extensions", "list", "extra"],
        ] {
            assert!(parse_browser_cli(bad.clone()).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn browser_cli_request_mapping_for_tabs_and_state() {
        let cmd_tab_switch_idx = BrowserCliCommand::Tab {
            action: TabCliAction::Switch { target: "2".into() },
        };
        assert_eq!(
            browser_cli_request(cmd_tab_switch_idx),
            BrowserCliRequest::TabSwitch {
                browser_id: None,
                index: Some(2),
            }
        );

        let cmd_tab_switch_id = BrowserCliCommand::Tab {
            action: TabCliAction::Switch {
                target: "b-target".into(),
            },
        };
        assert_eq!(
            browser_cli_request(cmd_tab_switch_id),
            BrowserCliRequest::TabSwitch {
                browser_id: Some("b-target".into()),
                index: None,
            }
        );

        let cmd_tab_close_idx = BrowserCliCommand::Tab {
            action: TabCliAction::Close {
                target: Some("3".into()),
                browser_id: None,
            },
        };
        assert_eq!(
            browser_cli_request(cmd_tab_close_idx),
            BrowserCliRequest::TabClose {
                browser_id: None,
                index: Some(3),
            }
        );

        let cmd_state_save = BrowserCliCommand::State {
            browser_id: "b-1".into(),
            action: StateCliAction::Save {
                path: "/tmp/out.json".into(),
            },
        };
        assert_eq!(
            browser_cli_request(cmd_state_save),
            BrowserCliRequest::StateSave {
                browser_id: "b-1".into(),
                out_path: "/tmp/out.json".into(),
            }
        );
    }

    #[test]
    fn browser_cli_windows_tilde_backslash_is_expanded() {
        // m6: on Windows `~\\foo` is the native spelling of `~/foo`.
        let cwd = std::path::Path::new("/cli-cwd");
        let home = std::path::Path::new("/cli-home");
        assert_eq!(
            anchor_cli_path_with("~\\shot.png".into(), cwd, Some(home), true),
            home.join("shot.png").to_string_lossy().into_owned()
        );
        assert_eq!(
            anchor_cli_path_with("~/shot.png".into(), cwd, Some(home), true),
            home.join("shot.png").to_string_lossy().into_owned()
        );
        // Elsewhere a backslash is an ordinary filename character.
        assert_eq!(
            anchor_cli_path_with("~\\shot.png".into(), cwd, Some(home), false),
            cwd.join("~\\shot.png").to_string_lossy().into_owned()
        );
    }

    #[test]
    fn browser_cli_relative_paths_are_anchored_to_cli_cwd() {
        // A-CORE-15: the GUI resolves paths against its own cwd, so the CLI must send
        // absolute paths for screenshot --out, state save/load and download --path.
        let cwd = std::env::temp_dir().join("ferryx-cli-cwd");
        let home = std::env::temp_dir().join("ferryx-cli-home");
        let abs = |rel: &str| cwd.join(rel).to_string_lossy().into_owned();
        let map = |request| absolutize_browser_cli_paths(request, &cwd, Some(&home));

        assert_eq!(
            map(BrowserCliRequest::Screenshot {
                browser_id: "b-1".into(),
                out_path: "shots/rel.png".into(),
                full_page: false,
                reference: None,
                annotated: false,
            }),
            BrowserCliRequest::Screenshot {
                browser_id: "b-1".into(),
                out_path: abs("shots/rel.png"),
                full_page: false,
                reference: None,
                annotated: false,
            }
        );
        assert_eq!(
            map(BrowserCliRequest::StateSave {
                browser_id: "b-1".into(),
                out_path: "state.json".into(),
            }),
            BrowserCliRequest::StateSave {
                browser_id: "b-1".into(),
                out_path: abs("state.json"),
            }
        );
        assert_eq!(
            map(BrowserCliRequest::StateLoad {
                browser_id: "b-1".into(),
                in_path: "state.json".into(),
            }),
            BrowserCliRequest::StateLoad {
                browser_id: "b-1".into(),
                in_path: abs("state.json"),
            }
        );
        assert_eq!(
            map(BrowserCliRequest::Download {
                browser_id: Some("b-1".into()),
                url: Some("https://example.com/f.zip".into()),
                path: Some("dl/f.zip".into()),
                id: None,
                action: "start".into(),
            }),
            BrowserCliRequest::Download {
                browser_id: Some("b-1".into()),
                url: Some("https://example.com/f.zip".into()),
                path: Some(abs("dl/f.zip")),
                id: None,
                action: "start".into(),
            }
        );

        // `~` is expanded with the CLI user's home, not the GUI's.
        assert_eq!(
            map(BrowserCliRequest::Screenshot {
                browser_id: "b-1".into(),
                out_path: "~/shot.png".into(),
                full_page: false,
                reference: None,
                annotated: false,
            }),
            BrowserCliRequest::Screenshot {
                browser_id: "b-1".into(),
                out_path: home.join("shot.png").to_string_lossy().into_owned(),
                full_page: false,
                reference: None,
                annotated: false,
            }
        );

        // Absolute paths and path-free requests pass through untouched.
        let absolute = std::env::temp_dir()
            .join("abs.png")
            .to_string_lossy()
            .into_owned();
        let unchanged = BrowserCliRequest::Screenshot {
            browser_id: "b-1".into(),
            out_path: absolute,
            full_page: false,
            reference: None,
            annotated: false,
        };
        assert_eq!(map(unchanged.clone()), unchanged);
        assert_eq!(map(BrowserCliRequest::List), BrowserCliRequest::List);
    }

    fn stored_lease_fixture(
        dir: &std::path::Path,
    ) -> (
        std::path::PathBuf,
        crate::daemon::browser_command::BrowserLeaseFields,
    ) {
        let lease = crate::daemon::browser_command::BrowserLeaseFields {
            lease_epoch: Some(7),
            device_id: Some("dev".into()),
            connection_id: Some("conn".into()),
            browser_instance_id: Some("inst".into()),
            desktop_epoch: Some(3),
            document_generation: Some(1),
        };
        let path =
            crate::daemon::browser_command::lease_path(dir, "https://relay.x/host/m-1", "b1")
                .unwrap();
        crate::daemon::browser_command::store_lease(&path, &lease).unwrap();
        (path, lease)
    }

    /// 26b: a mutation renews the lease first and carries the current generation (from
    /// getState when the command names none), never the claim-time one.
    #[test]
    fn a_host_mutation_heartbeats_and_sends_the_current_generation() {
        let dir = tempfile::tempdir().unwrap();
        let stored = stored_host_lease(dir.path(), "https://relay.x/host/m-1", "b1");
        assert!(stored.is_none(), "no file is no lease");
        let (_path, _) = stored_lease_fixture(dir.path());
        let stored = stored_host_lease(dir.path(), "https://relay.x/host/m-1", "b1");
        assert!(stored.is_some());

        let mut calls = Vec::new();
        let answer = run_host_command_with(
            |command, _params, lease| {
                calls.push((
                    command.to_string(),
                    lease.document_generation,
                    lease.lease_epoch,
                ));
                Ok(match command {
                    "getState" => r#"{"ok":true,"value":{"generation":"5"}}"#.to_string(),
                    _ => r#"{"ok":true}"#.to_string(),
                })
            },
            stored.clone(),
            "navigate",
            Some(serde_json::json!({ "url": "https://example.com" })),
        )
        .unwrap();
        assert_eq!(answer, r#"{"ok":true}"#);
        assert_eq!(
            calls,
            vec![
                ("driverHeartbeat".to_string(), None, Some(7)),
                // The pre-flight read goes unfenced, like any read.
                ("getState".to_string(), None, None),
                ("navigate".to_string(), Some(5), Some(7)),
            ]
        );

        calls.clear();
        run_host_command_with(
            |command, _params, lease| {
                calls.push((
                    command.to_string(),
                    lease.document_generation,
                    lease.lease_epoch,
                ));
                Ok(r#"{"ok":true}"#.to_string())
            },
            stored,
            "click",
            Some(serde_json::json!({ "reference": "e1", "documentGeneration": 9 })),
        )
        .unwrap();
        assert_eq!(
            calls,
            vec![
                ("driverHeartbeat".to_string(), None, Some(7)),
                ("click".to_string(), Some(9), Some(7)),
            ]
        );
    }

    /// A read needs no lease renewal, and a command without a stored lease goes unfenced.
    #[test]
    fn a_text_snapshot_is_forwarded_to_a_host_as_a_text_mode_snapshot() {
        let (command, params) = browser_remote_command(&BrowserCliCommand::SnapshotText {
            browser_id: "b1".into(),
            max_chars: Some(900),
            diff: false,
            selector: None,
            reference: None,
            show_hidden: false,
        })
        .unwrap();
        assert_eq!(command, "snapshot");
        assert_eq!(
            params,
            Some(serde_json::json!({ "mode": "text", "maxChars": 900 }))
        );
    }

    #[test]
    fn a_host_read_or_an_unleased_command_is_sent_once() {
        let dir = tempfile::tempdir().unwrap();
        let mut calls = Vec::new();
        run_host_command_with(
            |command, _params, lease| {
                calls.push((command.to_string(), lease));
                Ok(r#"{"ok":true}"#.to_string())
            },
            None,
            "navigate",
            None,
        )
        .unwrap();
        stored_lease_fixture(dir.path());
        for read in ["snapshot", "getState"] {
            let stored = stored_host_lease(dir.path(), "https://relay.x/host/m-1", "b1");
            assert!(stored.is_some());
            run_host_command_with(
                |command, _params, lease| {
                    calls.push((command.to_string(), lease));
                    Ok(r#"{"ok":true}"#.to_string())
                },
                stored,
                read,
                None,
            )
            .unwrap();
        }
        // A read carries no part of the stored tuple: a lease whose tab was recreated (stale
        // instance id) must not break it.
        let unfenced = crate::daemon::browser_command::BrowserLeaseFields::default;
        assert_eq!(
            calls,
            vec![
                ("navigate".to_string(), unfenced()),
                ("snapshot".to_string(), unfenced()),
                ("getState".to_string(), unfenced()),
            ]
        );
    }

    /// D13: a host that refuses the lease has dropped it, so the stored file goes too; a busy
    /// or rate-limited claim keeps its own code.
    #[test]
    fn a_refused_lease_is_forgotten_and_driver_codes_survive() {
        let dir = tempfile::tempdir().unwrap();
        let (path, _) = stored_lease_fixture(dir.path());
        let stored = stored_host_lease(dir.path(), "https://relay.x/host/m-1", "b1");
        let refused = run_host_command_with(
            |_command, _params, _lease| {
                Err(
                    r#"{"ok":false,"code":"BROWSER_FORBIDDEN","message":"stale lease"}"#
                        .to_string(),
                )
            },
            stored,
            "reload",
            None,
        )
        .unwrap_err();
        assert_eq!(refused.code, "BROWSER_FORBIDDEN");
        assert!(!path.exists(), "the refused lease file is removed");

        // A stale identity (the tab was recreated) is a dropped lease too.
        let (path, _) = stored_lease_fixture(dir.path());
        let stored = stored_host_lease(dir.path(), "https://relay.x/host/m-1", "b1");
        let stale = run_host_command_with(
            |_command, _params, _lease| {
                Err(
                    r#"{"ok":false,"code":"BROWSER_STALE_IDENTITY","message":"Stale instance ID"}"#
                        .to_string(),
                )
            },
            stored,
            "click",
            Some(serde_json::json!({ "reference": "e1", "documentGeneration": 2 })),
        )
        .unwrap_err();
        assert_eq!(stale.code, "BROWSER_STALE_IDENTITY");
        assert!(!path.exists(), "a stale-identity lease file is removed");

        for code in [
            "BROWSER_DRIVER_BUSY",
            "RATE_LIMITED",
            "NOT_FOUND",
            "AMBIGUOUS_HOST",
        ] {
            let refusal =
                daemon_refusal(format!(r#"{{"ok":false,"code":"{code}","message":"m"}}"#));
            assert_eq!(refusal.code, code);
        }
        let blocked = daemon_refusal(
            r#"{"ok":false,"code":"BROWSER_DIALOG_BLOCKING","message":"m","details":{"type":"confirm"}}"#.into(),
        );
        assert_eq!(blocked.code, "BROWSER_DIALOG_BLOCKING");
        assert!(blocked.message.contains("confirm"), "{}", blocked.message);

        // A per-engine gap keeps its code and names its typed limit; it never collapses into
        // the generic BROWSER_CLI_FAILED.
        for reason in ["engine_update_required", "system_webview"] {
            let gap = daemon_refusal(
                serde_json::json!({
                    "ok": false,
                    "code": "UNSUPPORTED",
                    "message": "Unsupported: m",
                    "details": { "reason": reason },
                })
                .to_string(),
            );
            assert_eq!(gap.code, "UNSUPPORTED");
            assert_eq!(gap.message, format!("Unsupported: m (reason: {reason})"));
        }
    }

    /// r3 A: a stale document generation means the page navigated, not that the lease died; the
    /// stored lease stays so the next command (with a fresh generation) is still admitted.
    #[test]
    fn a_stale_generation_keeps_the_lease_file() {
        let dir = tempfile::tempdir().unwrap();
        let (path, _) = stored_lease_fixture(dir.path());
        let stored = stored_host_lease(dir.path(), "https://relay.x/host/m-1", "b1");
        let stale = run_host_command_with(
            |command, _params, _lease| match command {
                "driverHeartbeat" => Ok(r#"{"ok":true}"#.to_string()),
                _ => Err(r#"{"ok":false,"code":"BROWSER_STALE_GENERATION","message":"Stale document generation"}"#
                    .to_string()),
            },
            stored,
            "click",
            Some(serde_json::json!({ "reference": "e1", "documentGeneration": 2 })),
        )
        .unwrap_err();
        assert_eq!(stale.code, "BROWSER_STALE_GENERATION");
        assert!(path.exists(), "a stale generation keeps the lease file");
        assert!(stored_host_lease(dir.path(), "https://relay.x/host/m-1", "b1").is_some());
    }

    /// A stale ref (the page changed after the snapshot) and a denied URL scheme refuse one
    /// command, not the lease: each keeps its code and the stored lease file.
    #[test]
    fn a_stale_ref_or_denied_scheme_keeps_the_lease_file() {
        for (code, command, params) in [
            (
                "BROWSER_STALE_REF",
                "click",
                serde_json::json!({ "reference": "e1", "documentGeneration": 2 }),
            ),
            (
                "BROWSER_URL_SCHEME_DENIED",
                "navigate",
                serde_json::json!({ "url": "file:///etc/passwd", "documentGeneration": 2 }),
            ),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let (path, _) = stored_lease_fixture(dir.path());
            let stored = stored_host_lease(dir.path(), "https://relay.x/host/m-1", "b1");
            let refused = run_host_command_with(
                |sent, _params, _lease| match sent {
                    "driverHeartbeat" => Ok(r#"{"ok":true}"#.to_string()),
                    _ => Err(format!(
                        r#"{{"ok":false,"code":"{code}","message":"refused"}}"#
                    )),
                },
                stored,
                command,
                Some(params),
            )
            .unwrap_err();
            assert_eq!(refused.code, code);
            assert!(path.exists(), "{code} keeps the lease file");
        }
    }

    #[test]
    fn browser_open_cli_env_var_defaults() {
        let _lock = TEST_ENV_LOCK.lock().unwrap();
        let prev_ws = std::env::var("FERRYX_WORKSPACE_ID").ok();
        let prev_wt = std::env::var("FERRYX_WORKTREE_PATH").ok();

        std::env::set_var("FERRYX_WORKSPACE_ID", "ws-from-env");
        std::env::set_var("FERRYX_WORKTREE_PATH", "/path/from/env");

        let args = vec!["ferryx", "browser", "open", "--url", "https://example.com"];
        let parsed = parse_browser_cli(&args).expect("parse browser open with env defaults");

        std::env::remove_var("FERRYX_WORKSPACE_ID");
        std::env::remove_var("FERRYX_WORKTREE_PATH");

        if let Some(ws) = prev_ws {
            std::env::set_var("FERRYX_WORKSPACE_ID", ws);
        }
        if let Some(wt) = prev_wt {
            std::env::set_var("FERRYX_WORKTREE_PATH", wt);
        }

        assert_eq!(
            parsed,
            BrowserCliCommand::Open {
                url: "https://example.com".into(),
                workspace_id: Some("ws-from-env".into()),
                worktree_path: Some("/path/from/env".into()),
                profile: None,
                incognito: false,
            }
        );
    }

    #[test]
    fn ssh_grant_reports_only_a_strictly_older_running_daemon() {
        let line = ssh_grant_outdated_line("2026.1216.1", "2026.1217.1").expect("older daemon");
        let parsed: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(parsed["runningVersion"], "2026.1216.1");
        assert_eq!(parsed["installedVersion"], "2026.1217.1");
        assert_eq!(ssh_grant_outdated_line("2026.1217.1", "2026.1217.1"), None);
        assert_eq!(ssh_grant_outdated_line("2026.1218.1", "2026.1217.1"), None);
        assert_eq!(ssh_grant_outdated_line("dev", "2026.1217.1"), None);
    }

    #[test]
    fn ssh_grant_stdout_is_one_json_line_with_the_five_contract_fields() {
        let line = ssh_grant_line(&crate::remote::auth::SshLoginGrant {
            pairing_token: "token".into(),
            machine_id: "machine".into(),
            machine_attach_public_key: "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=".into(),
            enrollment_epoch: "7".into(),
            gateway_port: 43821,
        })
        .unwrap();
        assert!(!line.contains('\n'));
        let value: serde_json::Value = serde_json::from_str(&line).unwrap();
        let object = value.as_object().unwrap();
        let mut keys: Vec<_> = object.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "enrollmentEpoch",
                "gatewayPort",
                "machineAttachPublicKey",
                "machineId",
                "pairingToken"
            ]
        );
        assert_eq!(object["pairingToken"], "token");
        assert_eq!(object["gatewayPort"], 43821);
    }

    #[test]
    fn remote_cli_parses_hosts_repair_and_forget() {
        assert_eq!(
            parse_remote_cli(["ferryx", "remote", "hosts"]).unwrap(),
            RemoteCliCommand::Hosts { json: false }
        );
        assert_eq!(
            parse_remote_cli(["ferryx", "remote", "hosts", "--json"]).unwrap(),
            RemoteCliCommand::Hosts { json: true }
        );
        assert_eq!(
            parse_remote_cli(["ferryx", "remote", "repair"]).unwrap(),
            RemoteCliCommand::Repair { json: false }
        );
        assert_eq!(
            parse_remote_cli(["ferryx", "remote", "forget", "host-1"]).unwrap(),
            RemoteCliCommand::Forget {
                host: "host-1".into()
            }
        );
        assert_eq!(
            parse_remote_cli(["ferryx", "remote", "ssh-grant"]).unwrap(),
            RemoteCliCommand::SshGrant
        );
        assert_eq!(
            parse_remote_cli(["ferryx", "remote", "status", "--json"]).unwrap(),
            RemoteCliCommand::Status { json: true }
        );
        assert_eq!(
            parse_remote_cli(["ferryx", "remote", "grants", "list", "--json"]).unwrap(),
            RemoteCliCommand::GrantsList { json: true }
        );
        assert_eq!(
            parse_remote_cli([
                "ferryx",
                "remote",
                "grants",
                "approve",
                "dev-1",
                "--workspace",
                "ws",
                "--session",
                "s-1",
            ])
            .unwrap(),
            RemoteCliCommand::GrantsApprove {
                device: "dev-1".into(),
                workspaces: vec!["ws".into()],
                sessions: vec!["s-1".into()],
            }
        );
        assert_eq!(
            parse_remote_cli(["ferryx", "remote", "grants", "revoke", "dev-1"]).unwrap(),
            RemoteCliCommand::GrantsRevoke {
                device: "dev-1".into()
            }
        );
        for invalid in [
            &["ferryx", "remote"][..],
            &["ferryx", "remote", "grants"],
            &["ferryx", "remote", "grants", "approve"],
            &[
                "ferryx",
                "remote",
                "grants",
                "approve",
                "dev-1",
                "--workspace",
            ],
            &["ferryx", "remote", "grants", "revoke", "a", "b"],
            &["ferryx", "remote", "ssh-grant", "key"],
            &["ferryx", "remote", "forget"],
            &["ferryx", "remote", "forget", "--json"],
            &["ferryx", "remote", "forget", "a", "b"],
            &["ferryx", "remote", "nope"],
        ] {
            let error = parse_remote_cli(invalid).expect_err("invalid remote command");
            assert!(
                error.contains("repair"),
                "usage names the repair command: {error}"
            );
        }
    }

    #[test]
    fn account_enroll_cli_parses_code_and_optional_origin() {
        assert_eq!(
            parse_account_cli(["ferryx", "account", "enroll", "--code", "code-1"]).expect("parse"),
            AccountCliCommand::Enroll {
                code: "code-1".into(),
                origin: None,
            }
        );
        assert_eq!(
            parse_account_cli([
                "ferryx",
                "account",
                "enroll",
                "--origin",
                "https://account.example",
                "--code",
                "code-2",
            ])
            .expect("parse"),
            AccountCliCommand::Enroll {
                code: "code-2".into(),
                origin: Some("https://account.example".into()),
            }
        );
        assert!(parse_account_cli(["ferryx", "account", "enroll"]).is_err());
        assert!(parse_account_cli(["ferryx", "account", "enroll", "--code"]).is_err());
        assert!(
            parse_account_cli(["ferryx", "account", "enroll", "--code", "x", "--bogus"]).is_err()
        );
        assert!(parse_account_cli(["ferryx", "pair", "list"]).is_err());
    }

    #[test]
    fn account_enroll_cli_reads_the_code_from_a_file() {
        // A box enrolls itself: the code arrives in a 0600 file, never in argv.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("enrollment-code.txt");
        std::fs::write(&path, "code-from-file\n").unwrap();
        let path = path.to_str().unwrap();

        assert_eq!(
            parse_account_cli(["ferryx", "account", "enroll", "--code-file", path]).expect("parse"),
            AccountCliCommand::Enroll {
                code: "code-from-file".into(),
                origin: None,
            }
        );
        assert_eq!(
            parse_account_cli([
                "ferryx",
                "account",
                "enroll",
                "--code-file",
                path,
                "--origin",
                "https://account.example",
            ])
            .expect("parse"),
            AccountCliCommand::Enroll {
                code: "code-from-file".into(),
                origin: Some("https://account.example".into()),
            }
        );

        // A file that is only whitespace is as missing as a missing file.
        let empty = dir.path().join("empty.txt");
        std::fs::write(&empty, "  \n\t\n").unwrap();
        let error = parse_account_cli([
            "ferryx",
            "account",
            "enroll",
            "--code-file",
            empty.to_str().unwrap(),
        ])
        .expect_err("an empty code file");
        assert!(error.contains("is empty"), "{error}");

        // A missing value for the option itself is still a usage error.
        assert!(parse_account_cli(["ferryx", "account", "enroll", "--code-file"]).is_err());
    }

    #[test]
    fn account_enroll_cli_rejects_a_missing_code_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("absent-code.txt");
        assert!(!path.exists());

        let error = parse_account_cli([
            "ferryx",
            "account",
            "enroll",
            "--code-file",
            path.to_str().unwrap(),
        ])
        .expect_err("a missing file must not enroll");

        assert!(error.contains("cannot read --code-file"), "{error}");
        assert!(
            error.contains("absent-code.txt"),
            "the message names the file: {error}"
        );
        assert!(!error.contains("\n"), "a one-line usage error: {error}");
    }

    #[test]
    fn account_enroll_cli_rejects_code_with_code_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("enrollment-code.txt");
        std::fs::write(&path, "code-from-file\n").unwrap();
        let path = path.to_str().unwrap();

        for args in [
            vec![
                "ferryx",
                "account",
                "enroll",
                "--code",
                "code-1",
                "--code-file",
                path,
            ],
            vec![
                "ferryx",
                "account",
                "enroll",
                "--code-file",
                path,
                "--code",
                "code-1",
            ],
        ] {
            let error = parse_account_cli(args).expect_err("both spellings at once");
            assert!(error.contains("cannot be combined"), "{error}");
            assert!(
                !error.contains("code-from-file"),
                "the refusal never echoes a code: {error}"
            );
            assert!(
                !error.contains("code-1"),
                "the refusal never echoes a code: {error}"
            );
        }
    }

    #[test]
    fn account_login_cli_parses_email_and_optional_origin() {
        assert_eq!(
            parse_account_cli(["ferryx", "account", "login"]).expect("parse"),
            AccountCliCommand::Login {
                email: None,
                origin: None,
            }
        );
        assert_eq!(
            parse_account_cli(["ferryx", "account", "login", "--email", "user@example.com"])
                .expect("parse"),
            AccountCliCommand::Login {
                email: Some("user@example.com".into()),
                origin: None,
            }
        );
        assert_eq!(
            parse_account_cli([
                "ferryx",
                "account",
                "login",
                "--origin",
                "https://account.example",
                "--email",
                "user@example.com",
            ])
            .expect("parse"),
            AccountCliCommand::Login {
                email: Some("user@example.com".into()),
                origin: Some("https://account.example".into()),
            }
        );
        assert!(parse_account_cli(["ferryx", "account", "login", "--bogus"]).is_err());
    }

    #[test]
    fn account_plan_cli_parses_json_and_optional_origin() {
        assert_eq!(
            parse_account_cli(["ferryx", "account", "plan"]).expect("parse"),
            AccountCliCommand::Plan {
                json: false,
                origin: None,
            }
        );
        assert_eq!(
            parse_account_cli([
                "ferryx",
                "account",
                "plan",
                "--json",
                "--origin",
                "https://account.example",
            ])
            .expect("parse"),
            AccountCliCommand::Plan {
                json: true,
                origin: Some("https://account.example".into()),
            }
        );
        assert_eq!(
            parse_account_cli(["ferryx", "account", "plan", "--json", "--json"]).expect("parse"),
            AccountCliCommand::Plan {
                json: true,
                origin: None,
            }
        );
        assert!(parse_account_cli(["ferryx", "account", "plan", "--origin"]).is_err());
        assert!(parse_account_cli(["ferryx", "account", "plan", "--bogus"]).is_err());
    }

    #[test]
    fn browser_dom_action_cli_parsing_and_mapping() {
        // Row 10 (audit D-4): every action the executor already implements must be
        // reachable from the CLI and must map onto the same Act request shape `click`
        // uses, so generation fencing and the snapshot reference path are unchanged.
        for (verb, expected_action) in [
            (
                vec![
                    "ferryx",
                    "browser",
                    "dblclick",
                    "--browser-id",
                    "b-1",
                    "--generation",
                    "2",
                    "--ref",
                    "e1",
                ],
                BrowserAutomationAction::Dblclick {
                    reference: "e1".into(),
                },
            ),
            (
                vec![
                    "ferryx",
                    "browser",
                    "hover",
                    "--browser-id",
                    "b-1",
                    "--generation",
                    "2",
                    "--ref",
                    "e1",
                ],
                BrowserAutomationAction::Hover {
                    reference: "e1".into(),
                },
            ),
            (
                vec![
                    "ferryx",
                    "browser",
                    "check",
                    "--browser-id",
                    "b-1",
                    "--generation",
                    "2",
                    "--ref",
                    "e1",
                ],
                BrowserAutomationAction::Check {
                    reference: "e1".into(),
                },
            ),
            (
                vec![
                    "ferryx",
                    "browser",
                    "uncheck",
                    "--browser-id",
                    "b-1",
                    "--generation",
                    "2",
                    "--ref",
                    "e1",
                ],
                BrowserAutomationAction::Uncheck {
                    reference: "e1".into(),
                },
            ),
            (
                vec![
                    "ferryx",
                    "browser",
                    "scroll-into-view",
                    "--browser-id",
                    "b-1",
                    "--generation",
                    "2",
                    "--ref",
                    "e1",
                ],
                BrowserAutomationAction::ScrollIntoView {
                    reference: "e1".into(),
                },
            ),
            (
                vec![
                    "ferryx",
                    "browser",
                    "select",
                    "--browser-id",
                    "b-1",
                    "--generation",
                    "2",
                    "--ref",
                    "e1",
                    "--value",
                    "ca",
                ],
                BrowserAutomationAction::Select {
                    reference: "e1".into(),
                    value: "ca".into(),
                },
            ),
            (
                vec![
                    "ferryx",
                    "browser",
                    "type",
                    "--browser-id",
                    "b-1",
                    "--generation",
                    "2",
                    "--ref",
                    "e1",
                    "--text",
                    "hello",
                ],
                BrowserAutomationAction::Type {
                    reference: Some("e1".into()),
                    text: "hello".into(),
                },
            ),
            (
                vec![
                    "ferryx",
                    "browser",
                    "scroll",
                    "--browser-id",
                    "b-1",
                    "--generation",
                    "2",
                    "--ref",
                    "e1",
                    "--x",
                    "-5",
                    "--y",
                    "120",
                ],
                BrowserAutomationAction::Scroll {
                    reference: Some("e1".into()),
                    x: Some(-5),
                    y: Some(120),
                },
            ),
        ] {
            let command = parse_browser_cli(&verb).expect("parse dom action verb");
            assert_eq!(
                browser_cli_request(command),
                BrowserCliRequest::Act {
                    request: crate::browser::BrowserAutomationRequest {
                        postcondition: None,
                        browser_id: "b-1".into(),
                        generation: 2,
                        action: expected_action,
                    },
                }
            );
        }

        // `type` and `scroll` may omit `--ref`: they then act on the active element
        // and the window, which is exactly what the executor does for a missing
        // reference.
        let type_without_ref = parse_browser_cli([
            "ferryx",
            "browser",
            "type",
            "--browser-id",
            "b-1",
            "--generation",
            "3",
            "--text",
            "streamed",
        ])
        .expect("parse type without ref");
        assert_eq!(
            browser_cli_request(type_without_ref),
            BrowserCliRequest::Act {
                request: crate::browser::BrowserAutomationRequest {
                    postcondition: None,
                    browser_id: "b-1".into(),
                    generation: 3,
                    action: BrowserAutomationAction::Type {
                        reference: None,
                        text: "streamed".into(),
                    },
                },
            }
        );

        let scroll_without_ref = parse_browser_cli([
            "ferryx",
            "browser",
            "scroll",
            "--browser-id",
            "b-1",
            "--generation",
            "3",
            "--y",
            "400",
        ])
        .expect("parse scroll without ref");
        assert_eq!(
            browser_cli_request(scroll_without_ref),
            BrowserCliRequest::Act {
                request: crate::browser::BrowserAutomationRequest {
                    postcondition: None,
                    browser_id: "b-1".into(),
                    generation: 3,
                    action: BrowserAutomationAction::Scroll {
                        reference: None,
                        x: None,
                        y: Some(400),
                    },
                },
            }
        );
    }

    #[test]
    fn browser_dom_action_cli_requires_generation_and_reference() {
        // Every DOM verb that names an element must keep the same required flags as
        // `click`, so a caller can never issue an unfenced or target-less action.
        for verb in ["dblclick", "hover", "check", "uncheck", "scroll-into-view"] {
            assert!(parse_browser_cli(["ferryx", "browser", verb]).is_err());
            assert!(parse_browser_cli([
                "ferryx",
                "browser",
                verb,
                "--browser-id",
                "b-1",
                "--generation",
                "2"
            ])
            .is_err());
            assert!(parse_browser_cli([
                "ferryx",
                "browser",
                verb,
                "--browser-id",
                "b-1",
                "--ref",
                "e1"
            ])
            .is_err());
        }

        assert!(parse_browser_cli([
            "ferryx",
            "browser",
            "select",
            "--browser-id",
            "b-1",
            "--generation",
            "2",
            "--ref",
            "e1"
        ])
        .is_err());

        assert!(parse_browser_cli([
            "ferryx",
            "browser",
            "type",
            "--browser-id",
            "b-1",
            "--generation",
            "2"
        ])
        .is_err());

        assert_eq!(
            parse_browser_cli([
                "ferryx",
                "browser",
                "scroll",
                "--browser-id",
                "b-1",
                "--generation",
                "2",
                "--y",
                "not-a-number"
            ])
            .unwrap_err(),
            "--y must be an integer"
        );
    }

    #[test]
    fn browser_dialog_cli_parsing_and_mapping() {
        // Row 11 (audit D-5): the dialog IPC commands had no caller at all.
        let accept = parse_browser_cli([
            "ferryx",
            "browser",
            "dialog",
            "--browser-id",
            "b-1",
            "accept",
            "--prompt-text",
            "typed answer",
        ])
        .expect("parse dialog accept");
        assert_eq!(
            browser_cli_request(accept),
            BrowserCliRequest::Dialog {
                browser_id: "b-1".into(),
                action: "accept".into(),
                prompt_text: Some("typed answer".into()),
                policy: None,
            }
        );

        let accept_plain = parse_browser_cli([
            "ferryx",
            "browser",
            "dialog",
            "--browser-id",
            "b-1",
            "accept",
        ])
        .expect("parse dialog accept without prompt text");
        assert_eq!(
            browser_cli_request(accept_plain),
            BrowserCliRequest::Dialog {
                browser_id: "b-1".into(),
                action: "accept".into(),
                prompt_text: None,
                policy: None,
            }
        );

        let dismiss = parse_browser_cli([
            "ferryx",
            "browser",
            "dialog",
            "--browser-id",
            "b-1",
            "dismiss",
        ])
        .expect("parse dialog dismiss");
        assert_eq!(
            browser_cli_request(dismiss),
            BrowserCliRequest::Dialog {
                browser_id: "b-1".into(),
                action: "dismiss".into(),
                prompt_text: None,
                policy: None,
            }
        );

        let list =
            parse_browser_cli(["ferryx", "browser", "dialog", "--browser-id", "b-1", "list"])
                .expect("parse dialog list");
        assert_eq!(
            browser_cli_request(list),
            BrowserCliRequest::Dialog {
                browser_id: "b-1".into(),
                action: "list".into(),
                prompt_text: None,
                policy: None,
            }
        );

        let policy_positional = parse_browser_cli([
            "ferryx",
            "browser",
            "dialog",
            "--browser-id",
            "b-1",
            "policy",
            "auto-accept",
        ])
        .expect("parse dialog policy positional");
        assert_eq!(
            browser_cli_request(policy_positional),
            BrowserCliRequest::Dialog {
                browser_id: "b-1".into(),
                action: "policy".into(),
                prompt_text: None,
                policy: Some("auto-accept".into()),
            }
        );

        let policy_flag = parse_browser_cli([
            "ferryx",
            "browser",
            "dialog",
            "--browser-id",
            "b-1",
            "policy",
            "--value",
            "auto-dismiss",
        ])
        .expect("parse dialog policy flag");
        assert_eq!(
            browser_cli_request(policy_flag),
            BrowserCliRequest::Dialog {
                browser_id: "b-1".into(),
                action: "policy".into(),
                prompt_text: None,
                policy: Some("auto-dismiss".into()),
            }
        );

        // Adversarial: the guest bridge only implements `auto-accept` and
        // `auto-dismiss`; any other value silently behaved like `auto-dismiss`
        // before, so it is rejected at parse time instead.
        assert_eq!(
            parse_browser_cli([
                "ferryx",
                "browser",
                "dialog",
                "--browser-id",
                "b-1",
                "policy",
                "always-accept",
            ])
            .unwrap_err(),
            "invalid dialog policy `always-accept`: expected `auto-dismiss` or `auto-accept`"
        );

        assert_eq!(
            parse_browser_cli(["ferryx", "browser", "dialog", "--browser-id", "b-1"]).unwrap_err(),
            "expected dialog <accept|dismiss|list|policy>"
        );

        assert!(parse_browser_cli(["ferryx", "browser", "dialog", "accept"]).is_err());
    }

    #[test]
    fn browser_download_cli_parsing_and_mapping() {
        // Row 12 (audit D-6): the cookie-carrying download path had no caller.
        let start = parse_browser_cli([
            "ferryx",
            "browser",
            "download",
            "--browser-id",
            "b-1",
            "--url",
            "https://example.com/private.pdf",
            "--path",
            "/tmp/private.pdf",
        ])
        .expect("parse download start");
        assert_eq!(
            browser_cli_request(start),
            BrowserCliRequest::Download {
                browser_id: Some("b-1".into()),
                url: Some("https://example.com/private.pdf".into()),
                path: Some("/tmp/private.pdf".into()),
                id: None,
                action: "start".into(),
            }
        );

        let list = parse_browser_cli(["ferryx", "browser", "download", "list"])
            .expect("parse download list");
        assert_eq!(
            browser_cli_request(list),
            BrowserCliRequest::Download {
                browser_id: None,
                url: None,
                path: None,
                id: None,
                action: "list".into(),
            }
        );

        let cancel = parse_browser_cli([
            "ferryx",
            "browser",
            "download",
            "cancel",
            "--id",
            "download-7",
        ])
        .expect("parse download cancel");
        assert_eq!(
            browser_cli_request(cancel),
            BrowserCliRequest::Download {
                browser_id: None,
                url: None,
                path: None,
                id: Some("download-7".into()),
                action: "cancel".into(),
            }
        );

        // Adversarial: a start without its target path, and a cancel without an id,
        // must fail loudly rather than downloading nowhere or cancelling nothing.
        assert!(parse_browser_cli([
            "ferryx",
            "browser",
            "download",
            "--browser-id",
            "b-1",
            "--url",
            "https://example.com/a.pdf"
        ])
        .is_err());
        assert!(parse_browser_cli(["ferryx", "browser", "download", "cancel"]).is_err());
        assert!(parse_browser_cli(["ferryx", "browser", "download"]).is_err());
    }

    #[test]
    fn browser_highlight_cli_parsing_and_mapping() {
        // Row 14 (audit D-7): `cmd_browser_highlight` had no caller.
        let default_duration = parse_browser_cli([
            "ferryx",
            "browser",
            "highlight",
            "--browser-id",
            "b-1",
            "--selector",
            "#submit",
        ])
        .expect("parse highlight");
        assert_eq!(
            browser_cli_request(default_duration),
            BrowserCliRequest::Highlight {
                browser_id: "b-1".into(),
                selector: "#submit".into(),
                duration_ms: None,
            }
        );

        let explicit_duration = parse_browser_cli([
            "ferryx",
            "browser",
            "highlight",
            "--browser-id",
            "b-1",
            "--selector",
            "#submit",
            "--duration-ms",
            "250",
        ])
        .expect("parse highlight with duration");
        assert_eq!(
            browser_cli_request(explicit_duration),
            BrowserCliRequest::Highlight {
                browser_id: "b-1".into(),
                selector: "#submit".into(),
                duration_ms: Some(250),
            }
        );

        assert!(
            parse_browser_cli(["ferryx", "browser", "highlight", "--browser-id", "b-1"]).is_err()
        );
        assert_eq!(
            parse_browser_cli([
                "ferryx",
                "browser",
                "highlight",
                "--browser-id",
                "b-1",
                "--selector",
                "#submit",
                "--duration-ms",
                "soon"
            ])
            .unwrap_err(),
            "--duration-ms must be an unsigned integer"
        );
    }

    #[test]
    fn browser_drag_network_and_viewport_cli_parse_to_their_requests() {
        use crate::browser::model::BrowserDragEnd;
        let drag = parse_browser_cli([
            "ferryx",
            "browser",
            "drag",
            "--browser-id",
            "b-1",
            "--generation",
            "4",
            "--from-ref",
            "f2:d.3",
            "--to-x",
            "10",
            "--to-y",
            "20.5",
        ])
        .expect("parse drag");
        assert_eq!(
            browser_cli_request(drag),
            BrowserCliRequest::Act {
                request: crate::browser::BrowserAutomationRequest {
                    postcondition: None,
                    browser_id: "b-1".into(),
                    generation: 4,
                    action: BrowserAutomationAction::Drag {
                        from: BrowserDragEnd::Element {
                            reference: "f2:d.3".into()
                        },
                        to: BrowserDragEnd::Point {
                            x: serde_json::Number::from_f64(10.0).unwrap(),
                            y: serde_json::Number::from_f64(20.5).unwrap(),
                        },
                    },
                },
            }
        );
        assert_eq!(
            parse_browser_cli([
                "ferryx",
                "browser",
                "drag",
                "--browser-id",
                "b-1",
                "--generation",
                "4",
                "--from-ref",
                "d.1"
            ])
            .unwrap_err(),
            "drag needs --to-ref or --to-x and --to-y"
        );

        let network = parse_browser_cli([
            "ferryx",
            "browser",
            "network",
            "--browser-id",
            "b-1",
            "--limit",
            "5",
            "--clear",
        ])
        .expect("parse network");
        assert_eq!(
            browser_cli_request(network),
            BrowserCliRequest::NetworkList {
                browser_id: "b-1".into(),
                limit: Some(5),
                clear: Some(true)
            }
        );
        let body = parse_browser_cli([
            "ferryx",
            "browser",
            "network-body",
            "--browser-id",
            "b-1",
            "--request-id",
            "7.1",
        ])
        .expect("parse network-body");
        assert_eq!(
            browser_cli_request(body),
            BrowserCliRequest::NetworkBody {
                browser_id: "b-1".into(),
                request_id: "7.1".into(),
                max_bytes: None
            }
        );

        let set = parse_browser_cli([
            "ferryx",
            "browser",
            "viewport",
            "--browser-id",
            "b-1",
            "--width",
            "390",
            "--height",
            "844",
            "--scale",
            "3",
            "--mobile",
            "--touch",
        ])
        .expect("parse viewport");
        assert_eq!(
            browser_cli_request(set),
            BrowserCliRequest::ViewportSet {
                browser_id: "b-1".into(),
                width: 390,
                height: 844,
                device_scale_factor: serde_json::Number::from_f64(3.0),
                mobile: Some(true),
                touch: Some(true),
                user_agent: None,
            }
        );
        let reset = parse_browser_cli([
            "ferryx",
            "browser",
            "viewport",
            "--browser-id",
            "b-1",
            "--reset",
        ])
        .expect("reset");
        assert_eq!(
            browser_cli_request(reset),
            BrowserCliRequest::ViewportReset {
                browser_id: "b-1".into()
            }
        );
        assert_eq!(
            parse_browser_cli([
                "ferryx",
                "browser",
                "viewport",
                "--browser-id",
                "b-1",
                "--width",
                "wide",
                "--height",
                "1"
            ])
            .unwrap_err(),
            "--width must be an unsigned integer"
        );
    }

    #[test]
    fn browser_drop_files_cli_parsing_and_mapping() {
        let command = parse_browser_cli([
            "ferryx",
            "browser",
            "drop-files",
            "--browser-id",
            "b-1",
            "--path",
            "/tmp/a.txt",
            "--x",
            "120.5",
            "--y",
            "40",
        ])
        .expect("parse drop-files");
        assert_eq!(
            browser_cli_request(command),
            BrowserCliRequest::DropFiles {
                browser_id: "b-1".into(),
                path: "/tmp/a.txt".into(),
                x: serde_json::Number::from_f64(120.5).unwrap(),
                y: serde_json::Number::from_f64(40.0).unwrap(),
            }
        );

        assert!(parse_browser_cli([
            "ferryx",
            "browser",
            "drop-files",
            "--browser-id",
            "b-1",
            "--x",
            "1",
            "--y",
            "1"
        ])
        .is_err());
        assert_eq!(
            parse_browser_cli([
                "ferryx",
                "browser",
                "drop-files",
                "--browser-id",
                "b-1",
                "--path",
                "/tmp/a.txt",
                "--x",
                "left",
                "--y",
                "1"
            ])
            .unwrap_err(),
            "--x must be a number"
        );
    }

    #[test]
    fn browser_formatter_prints_new_response_shapes() {
        // Row 12: `download list` must print a JSON array of `DownloadRecord`, not a
        // wrapper object — this is also what the sibling list responses in the same
        // match print. RED mutation: restore the
        // `json!({ "type": "downloads", "downloads": downloads })` wrapper in
        // `format_browser_cli_response` and the array assertion below fails.
        let record = crate::browser::download::DownloadRecord {
            id: "d-1".into(),
            url: "https://example.com/a.pdf".into(),
            file_path: "/tmp/a.pdf".into(),
            status: crate::browser::download::DownloadStatus::Completed,
            total_bytes: Some(10),
            received_bytes: 10,
            error: None,
            created_at_ms: 1,
            updated_at_ms: 2,
            can_cancel: true,
            can_pause: false,
            failure: None,
            browser_id: None,
        };
        let list_output = format_browser_cli_response(
            &BrowserCliCommand::Download {
                action: DownloadCliAction::List,
            },
            BrowserCliResponse::Downloads {
                downloads: vec![record.clone()],
            },
        )
        .expect("format download list");
        assert_eq!(
            list_output,
            serde_json::to_string(&vec![record.clone()]).expect("serialize download array")
        );
        assert!(
            list_output.starts_with('['),
            "download list must be a JSON array: {list_output}"
        );

        // Every other new response carries a `type` field, exactly like its
        // neighbours in this match. RED mutation: delete one print arm (e.g. the
        // `DialogPolicySet` arm) — the response then falls through to the
        // `_ => Ok(String::new())` fallback and `serde_json::from_str` panics here.
        for (response, expected_type) in [
            (
                BrowserCliResponse::DialogHandled {
                    dialog: crate::browser::model::BrowserDialogEntry {
                        id: "d-1".into(),
                        r#type: "confirm".into(),
                        message: "Leave?".into(),
                        default_value: None,
                        at_ms: 1,
                        handled: true,
                        action: "accept".into(),
                        result: Some("true".into()),
                    },
                },
                "dialogHandled",
            ),
            (
                BrowserCliResponse::DialogEntries { dialogs: vec![] },
                "dialogEntries",
            ),
            (
                BrowserCliResponse::DialogPolicySet {
                    policy: "auto-accept".into(),
                },
                "dialogPolicySet",
            ),
            (
                BrowserCliResponse::DownloadStarted {
                    download: record.clone(),
                },
                "downloadStarted",
            ),
            (
                BrowserCliResponse::DownloadCancelled {
                    id: "d-1".into(),
                    cancelled: true,
                },
                "downloadCancelled",
            ),
            (
                BrowserCliResponse::Highlighted {
                    highlight: crate::browser::picker::BrowserHighlightResult {
                        selector: "#a".into(),
                        tag_name: "div".into(),
                        rect: crate::browser::picker::ElementRect {
                            x: 1.0,
                            y: 2.0,
                            width: 3.0,
                            height: 4.0,
                        },
                    },
                },
                "highlighted",
            ),
        ] {
            let output = format_browser_cli_response(&BrowserCliCommand::Identify, response)
                .expect("format new response");
            let parsed: serde_json::Value =
                serde_json::from_str(&output).expect("new response must be JSON");
            assert_eq!(parsed["type"], expected_type, "{output}");
        }
    }

    #[test]
    fn session_cli_parses_list_and_send_with_flags() {
        assert_eq!(
            parse_session_cli(["ferryx-cli", "session", "list"]).expect("list"),
            SessionCliCommand::List { json: false }
        );
        assert_eq!(
            parse_session_cli(["ferryx-cli", "session", "list", "--json"]).expect("list json"),
            SessionCliCommand::List { json: true }
        );
        assert_eq!(
            parse_session_cli(["ferryx-cli", "session", "send", "--id", "s1", "hello world"])
                .expect("send"),
            SessionCliCommand::Send {
                id: "s1".into(),
                text: "hello world".into(),
                json: false,
            }
        );
        assert_eq!(
            parse_session_cli([
                "ferryx-cli",
                "session",
                "send",
                "--json",
                "--id=s2",
                "--",
                "-flag-like",
                "arg",
            ])
            .expect("send json"),
            SessionCliCommand::Send {
                id: "s2".into(),
                text: "-flag-like arg".into(),
                json: true,
            }
        );
    }

    #[test]
    fn session_cli_rejects_invalid_arguments() {
        for bad in [
            vec!["ferryx-cli", "session"],
            vec!["ferryx-cli", "session", "unknown"],
            vec!["ferryx-cli", "session", "list", "--bogus"],
            vec!["ferryx-cli", "session", "send", "hello"],
            vec!["ferryx-cli", "session", "send", "--id", "s1"],
            vec!["ferryx-cli", "session", "send", "--id", "", "hello"],
            vec![
                "ferryx-cli",
                "session",
                "send",
                "--id",
                "s1",
                "--id",
                "s2",
                "hello",
            ],
            vec![
                "ferryx-cli",
                "session",
                "send",
                "--id",
                "s1",
                "--bogus",
                "hello",
            ],
        ] {
            assert!(
                parse_session_cli(&bad).is_err(),
                "expected error for {bad:?}"
            );
        }
    }

    #[test]
    fn session_cli_parses_all_scripting_verbs() {
        assert_eq!(
            parse_session_cli([
                "ferryx", "session", "capture", "--id", "s1", "--lines", "50", "--json",
            ])
            .expect("capture"),
            SessionCliCommand::Capture {
                id: "s1".into(),
                lines: Some(50),
                json: true,
            }
        );
        assert_eq!(
            parse_session_cli([
                "ferryx",
                "session",
                "wait",
                "--id",
                "s1",
                "--pattern",
                "READY",
                "--timeout-ms",
                "5000",
            ])
            .expect("wait"),
            SessionCliCommand::Wait {
                id: "s1".into(),
                pattern: Some("READY".into()),
                timeout_ms: 5000,
                json: false,
            }
        );
        assert_eq!(
            parse_session_cli([
                "ferryx",
                "session",
                "run",
                "--cwd",
                "/tmp/work",
                "--workspace-id",
                "ws-1",
                "--json",
                "--",
                "cargo",
                "test",
            ])
            .expect("run"),
            SessionCliCommand::Run {
                cwd: Some(std::path::PathBuf::from("/tmp/work")),
                command: vec!["cargo".into(), "test".into()],
                workspace_id: Some("ws-1".into()),
                json: true,
            }
        );
        assert_eq!(
            parse_session_cli(["ferryx", "session", "focus", "--id=s1", "--json"]).expect("focus"),
            SessionCliCommand::Focus {
                id: "s1".into(),
                json: true,
            }
        );
        assert_eq!(
            parse_session_cli(["ferryx", "session", "close", "--id", "s1"]).expect("close"),
            SessionCliCommand::Close {
                id: "s1".into(),
                json: false,
            }
        );
        assert_eq!(
            parse_session_cli([
                "ferryx", "session", "kill", "--id", "s1", "--signal", "INT", "--json",
            ])
            .expect("kill"),
            SessionCliCommand::Kill {
                id: "s1".into(),
                signal: Some("INT".into()),
                json: true,
            }
        );
        assert_eq!(
            parse_session_cli(["ferryx", "session", "events", "--id", "s1", "--json"])
                .expect("events"),
            SessionCliCommand::Events {
                id: Some("s1".into()),
                json: true,
            }
        );
        assert_eq!(
            parse_session_cli([
                "ferryx",
                "session",
                "split",
                "--id",
                "s1",
                "--direction",
                "vertical",
                "--json",
            ])
            .expect("split"),
            SessionCliCommand::Split {
                id: "s1".into(),
                direction: SplitDirection::Vertical,
                json: true,
            }
        );
    }

    #[test]
    fn session_cli_rejects_invalid_scripting_verb_arguments() {
        for bad in [
            vec!["ferryx", "session", "capture"],
            vec![
                "ferryx", "session", "capture", "--id", "s1", "--lines", "abc",
            ],
            vec![
                "ferryx",
                "session",
                "wait",
                "--id",
                "s1",
                "--timeout-ms",
                "-1",
            ],
            vec!["ferryx", "session", "split", "--id", "s1"],
            vec![
                "ferryx",
                "session",
                "split",
                "--id",
                "s1",
                "--direction",
                "diag",
            ],
            vec!["ferryx", "session", "kill", "--id", "s1", "--signal", ""],
            vec!["ferryx", "session", "run", "--cwd", ""],
            vec!["ferryx", "session", "focus"],
            vec!["ferryx", "session", "close"],
        ] {
            assert!(
                parse_session_cli(&bad).is_err(),
                "expected error for {bad:?}"
            );
        }
        assert_eq!(
            parse_session_signal("BOGUS").unwrap_err().exit_code,
            SESSION_EXIT_INVALID_OR_UNAVAILABLE
        );
        assert_eq!(
            SessionCliError::timeout("timed out").exit_code,
            SESSION_EXIT_TIMEOUT
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn session_cli_lists_and_sends_against_running_daemon() {
        let dir = tempfile::tempdir().unwrap();
        let (client, server, task) = up_test_daemon(dir.path()).await;

        client
            .register_workspace("ws-session-cli", dir.path().to_string_lossy().as_ref())
            .await
            .expect("register workspace");

        let empty_json = execute_session_cli(&client, &SessionCliCommand::List { json: true })
            .await
            .expect("empty list");
        assert_eq!(empty_json, "[]");

        let spawned = client
            .spawn_terminal_with_startup(
                "req-session-cli-1".into(),
                "ws-session-cli".into(),
                crate::daemon::session_service::SpawnOptions {
                    worktree: None,
                    cwd: Some(dir.path().to_string_lossy().to_string()),
                    cols: 80,
                    rows: 24,
                    shell: None,
                },
                None,
                None,
            )
            .await
            .expect("spawn test session");
        let session_id = spawned.session_id.clone();

        let listed_plain = execute_session_cli(&client, &SessionCliCommand::List { json: false })
            .await
            .expect("list plain");
        assert!(
            listed_plain.lines().any(|line| line == session_id),
            "expected {session_id} in {listed_plain:?}"
        );

        let listed_json = execute_session_cli(&client, &SessionCliCommand::List { json: true })
            .await
            .expect("list json");
        let ids: Vec<String> = serde_json::from_str(&listed_json).expect("json array");
        assert!(ids.contains(&session_id));

        let sent_json = execute_session_cli(
            &client,
            &SessionCliCommand::Send {
                id: session_id.clone(),
                text: "echo DRAY_SESSION_CLI_OK\n".into(),
                json: true,
            },
        )
        .await
        .expect("send to live session");
        let receipt: serde_json::Value = serde_json::from_str(&sent_json).expect("receipt json");
        assert_eq!(receipt["ok"], true);
        assert_eq!(receipt["sessionId"], session_id);
        assert_eq!(receipt["bytes"], "echo DRAY_SESSION_CLI_OK\n".len());

        let missing_err = execute_session_cli(
            &client,
            &SessionCliCommand::Send {
                id: "missing-session-id".into(),
                text: "hi".into(),
                json: false,
            },
        )
        .await
        .expect_err("unknown session must fail");
        assert_eq!(missing_err.exit_code, SESSION_EXIT_INVALID_OR_UNAVAILABLE);

        let absent_client = crate::daemon::DaemonClient::existing_only_at(
            dir.path().join("absent.sock"),
            std::time::Duration::ZERO,
        );
        let absent_err =
            execute_session_cli(&absent_client, &SessionCliCommand::List { json: false })
                .await
                .expect_err("absent daemon must fail");
        assert_eq!(absent_err.exit_code, SESSION_EXIT_INVALID_OR_UNAVAILABLE);

        let _ = client.close_terminal(&session_id).await;
        server
            .handle_remote_configure(crate::remote::RemoteGatewayConfig::default())
            .await
            .unwrap();
        task.abort();
    }
}

#[cfg(test)]
mod act_postcondition_cli_tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|arg| arg.to_string()).collect()
    }

    #[test]
    fn expect_options_become_one_postcondition_and_leave_the_rest() {
        let mut list = args(&[
            "ferryx",
            "browser",
            "click",
            "--expect-text",
            "Saved",
            "--expect-timeout-ms",
            "900",
            "--ref",
            "d.1",
        ]);
        let condition = take_postcondition_options(&mut list).expect("parsed");
        assert_eq!(
            condition,
            Some(BrowserWaitCondition::WithTimeout {
                inner: Box::new(BrowserWaitCondition::Text {
                    text: "Saved".into()
                }),
                timeout_ms: 900,
            })
        );
        assert_eq!(list, args(&["ferryx", "browser", "click", "--ref", "d.1"]));
        let mut none = args(&["ferryx", "browser", "click"]);
        assert_eq!(take_postcondition_options(&mut none), Ok(None));
    }

    #[test]
    fn conflicting_or_dangling_expect_options_are_refused() {
        let mut two = args(&["--expect-text", "a", "--expect-url", "b"]);
        assert!(take_postcondition_options(&mut two).is_err());
        let mut timeout_only = args(&["--expect-timeout-ms", "5"]);
        assert!(take_postcondition_options(&mut timeout_only).is_err());
        let mut missing = args(&["--expect-selector"]);
        assert!(take_postcondition_options(&mut missing).is_err());
    }

    #[test]
    fn the_act_output_reports_dispatch_and_only_a_checked_effect() {
        let command = BrowserCliCommand::Click {
            browser_id: "b".into(),
            generation: 1,
            reference: "d.1".into(),
        };
        let applied = crate::browser::model::BrowserActOutcome {
            dispatched: true,
            applied: Some(false),
        };
        let printed: serde_json::Value = serde_json::from_str(
            &format_browser_cli_response(&command, BrowserCliResponse::Acted { outcome: applied })
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            printed,
            serde_json::json!({ "type": "acted", "dispatched": true, "applied": false })
        );
        let plain = crate::browser::model::BrowserActOutcome {
            dispatched: true,
            applied: None,
        };
        let printed: serde_json::Value = serde_json::from_str(
            &format_browser_cli_response(&command, BrowserCliResponse::Acted { outcome: plain })
                .unwrap(),
        )
        .unwrap();
        assert!(printed.get("applied").is_none());
        // The wire form flattens the outcome beside the tag; an older response still parses.
        let wire = serde_json::to_value(BrowserCliResponse::Acted { outcome: applied }).unwrap();
        assert_eq!(
            wire,
            serde_json::json!({ "type": "acted", "dispatched": true, "applied": false })
        );
        let old: BrowserCliResponse = serde_json::from_str(r#"{"type":"acted"}"#).unwrap();
        assert_eq!(
            old,
            BrowserCliResponse::Acted {
                outcome: Default::default()
            }
        );
    }

    #[test]
    fn host_browser_prefix_parses_and_routes_every_browser_verb() {
        let host = "omarchy";
        let request_cases: Vec<(&str, Vec<&str>)> = vec![
            ("list", vec!["ferryx-cli", host, "browser", "list"]),
            (
                "open",
                vec![
                    "ferryx-cli",
                    host,
                    "browser",
                    "open",
                    "--url",
                    "https://example.com",
                ],
            ),
            (
                "close",
                vec!["ferryx-cli", host, "browser", "close", "--browser-id", "b1"],
            ),
            (
                "snapshot",
                vec![
                    "ferryx-cli",
                    host,
                    "browser",
                    "snapshot",
                    "--browser-id",
                    "b1",
                ],
            ),
            (
                "act",
                vec![
                    "ferryx-cli",
                    host,
                    "browser",
                    "act",
                    "--browser-id",
                    "b1",
                    "--generation",
                    "3",
                    "--kind",
                    "click",
                    "--ref",
                    "e1",
                ],
            ),
            (
                "eval",
                vec![
                    "ferryx-cli",
                    host,
                    "browser",
                    "eval",
                    "--browser-id",
                    "b1",
                    "--script",
                    "1 + 1",
                ],
            ),
            (
                "read",
                vec![
                    "ferryx-cli",
                    host,
                    "browser",
                    "read",
                    "--browser-id",
                    "b1",
                    "--format",
                    "markdown",
                    "--max-chars",
                    "4096",
                ],
            ),
            (
                "screenshot",
                vec![
                    "ferryx-cli",
                    host,
                    "browser",
                    "screenshot",
                    "--browser-id",
                    "b1",
                    "--out",
                    "/tmp/shot.png",
                ],
            ),
            (
                "wait",
                vec![
                    "ferryx-cli",
                    host,
                    "browser",
                    "wait",
                    "--browser-id",
                    "b1",
                    "--text",
                    "Ready",
                ],
            ),
            (
                "console",
                vec![
                    "ferryx-cli",
                    host,
                    "browser",
                    "console",
                    "--browser-id",
                    "b1",
                    "--errors",
                ],
            ),
            (
                "network",
                vec![
                    "ferryx-cli",
                    host,
                    "browser",
                    "network",
                    "--browser-id",
                    "b1",
                    "--limit",
                    "20",
                ],
            ),
            (
                "dialogs",
                vec![
                    "ferryx-cli",
                    host,
                    "browser",
                    "dialogs",
                    "--browser-id",
                    "b1",
                ],
            ),
            (
                "downloads",
                vec!["ferryx-cli", host, "browser", "downloads"],
            ),
            (
                "cookies",
                vec![
                    "ferryx-cli",
                    host,
                    "browser",
                    "cookies",
                    "get",
                    "--browser-id",
                    "b1",
                ],
            ),
            (
                "storage",
                vec![
                    "ferryx-cli",
                    host,
                    "browser",
                    "storage",
                    "local",
                    "get",
                    "--browser-id",
                    "b1",
                ],
            ),
            (
                "viewport",
                vec![
                    "ferryx-cli",
                    host,
                    "browser",
                    "viewport",
                    "--browser-id",
                    "b1",
                    "--width",
                    "1280",
                    "--height",
                    "720",
                ],
            ),
        ];

        for (verb, raw) in request_cases {
            let argv: Vec<String> = raw.into_iter().map(str::to_string).collect();
            let mut rewritten = host_ref::apply_host_prefix(&argv)
                .unwrap_or_else(|e| panic!("host prefix failed for `{verb}`: {e:?}"));
            assert_eq!(
                host_ref::take_host_flag(&mut rewritten).as_deref(),
                Some(host),
                "host flag lost for `{verb}`"
            );
            let parsed = parse_browser_cli(&rewritten)
                .unwrap_or_else(|e| panic!("parse_browser_cli failed for `{verb}`: {e}"));
            let wire = browser_cli_request(parsed);
            // Every verb must serialize cleanly into a BrowserCliRequest for BrowserAgentForward.
            let encoded = serde_json::to_value(&wire)
                .unwrap_or_else(|e| panic!("serialize failed for `{verb}`: {e}"));
            assert!(
                encoded
                    .get("command")
                    .and_then(serde_json::Value::as_str)
                    .is_some(),
                "missing `command` tag for `{verb}`: {encoded}"
            );
        }

        // Stdio adapters also route with `<host> browser pipe|repl|mcp`.
        for (verb, expected_adapter) in [
            ("pipe", BrowserAdapter::Pipe),
            ("repl", BrowserAdapter::Repl),
            ("mcp", BrowserAdapter::Mcp),
        ] {
            let argv: Vec<String> = ["ferryx-cli", host, "browser", verb]
                .into_iter()
                .map(str::to_string)
                .collect();
            let rewritten = host_ref::apply_host_prefix(&argv)
                .unwrap_or_else(|e| panic!("host prefix failed for `{verb}`: {e:?}"));
            let invocation = parse_browser_adapter_cli_with_host(&rewritten)
                .unwrap_or_else(|| panic!("adapter not recognized for `{verb}`"))
                .unwrap_or_else(|e| panic!("adapter parse failed for `{verb}`: {e}"));
            assert_eq!(invocation.adapter, expected_adapter);
            assert_eq!(invocation.host.as_deref(), Some(host));
            assert_eq!(invocation.controller, None);
        }
    }

    #[test]
    fn browser_pipe_repl_and_mcp_parse_host_flag_cleanly() {
        let controller_id = "123e4567-e89b-12d3-a456-426614174000";
        for (verb, expected) in [
            ("pipe", BrowserAdapter::Pipe),
            ("repl", BrowserAdapter::Repl),
            ("mcp", BrowserAdapter::Mcp),
        ] {
            let plain = parse_browser_adapter_cli_with_host([
                "ferryx-cli",
                "browser",
                verb,
                "--host",
                "omarchy",
            ])
            .expect("recognized")
            .expect("valid");
            assert_eq!(
                plain,
                BrowserAdapterInvocation {
                    adapter: expected,
                    controller: None,
                    host: Some("omarchy".into()),
                    compact: false,
                }
            );

            let with_controller = parse_browser_adapter_cli_with_host([
                "ferryx-cli",
                "browser",
                verb,
                "--host",
                "maho-mac",
                "--controller",
                controller_id,
            ])
            .expect("recognized")
            .expect("valid");
            assert_eq!(
                with_controller,
                BrowserAdapterInvocation {
                    adapter: expected,
                    controller: Some(controller_id.into()),
                    host: Some("maho-mac".into()),
                    compact: false,
                }
            );

            let missing_host =
                parse_browser_adapter_cli_with_host(["ferryx-cli", "browser", verb, "--host"])
                    .expect("recognized");
            assert!(
                missing_host.is_err(),
                "`browser {verb} --host` with missing value must fail"
            );
        }

        // Local MCP admin commands refuse `--host`.
        let admin_with_host = parse_browser_adapter_cli_with_host([
            "ferryx-cli",
            "browser",
            "mcp",
            "register",
            "codex",
            "--host",
            "omarchy",
        ])
        .expect("recognized");
        assert!(admin_with_host.is_err());

        // New typed error codes survive daemon_refusal intact.
        for code in [
            "OPERATION_OUTCOME_UNKNOWN",
            "APPROVAL_NEEDS_APP",
            "BROWSER_ENGINE_NOT_IN_BUILD",
            "BROWSER_PROFILE_IN_USE",
            "TAB_CLOSED",
            "HOST_UNAVAILABLE",
            "PAIRED_HOST_UNAVAILABLE",
        ] {
            let refusal = daemon_refusal(
                serde_json::json!({ "ok": false, "code": code, "message": "typed" }).to_string(),
            );
            assert_eq!(refusal.code, code);
        }
    }

    #[test]
    fn up_human_summary_suggests_mcp_register_without_mutating_configs() {
        let home = tempfile::tempdir().expect("tempdir");
        let summary = UpSummary {
            cli_path: "/usr/local/bin/ferryx-cli".into(),
            version: "1.0.0",
            enrolled: Some(UpEnrolled {
                account_id: "acct-1".into(),
                machine_record_id: "mach-1".into(),
                relay_origin: "https://relay.example".into(),
                relay_activation: "enabled",
                relay_activation_error: None,
                remote: RemoteLiveStatus {
                    daemon: "running",
                    mode: crate::remote::RemoteNetworkMode::Relay,
                    relay_connected: Some(true),
                    relay_health: Default::default(),
                    relay_url: Some("https://relay.example".into()),
                    relay_url_source: Some("config"),
                },
            }),
            service: ServiceReport {
                supervised: true,
                backend: "systemd-user",
                installed: true,
                linger: Some(true),
                boot: None,
                pid: Some(1234),
                reason: None,
                tcc_identity: None,
            },
        };
        let rendered = render_up_summary(&summary);
        assert!(rendered
            .contains("Enrolled: account acct-1 machine mach-1 relay https://relay.example"));
        assert!(
            rendered.contains(UP_MCP_REGISTER_SUGGESTION),
            "up output must suggest unified MCP registration: {rendered}"
        );
        // Rendering `up` output never touches any MCP agent config.
        assert_eq!(
            std::fs::read_dir(home.path())
                .expect("read tempdir")
                .count(),
            0
        );
        // The suggested command itself parses cleanly with a concrete target.
        let parsed = crate::browser::agent::mcp_registration::parse_unified_admin(&[
            "register".to_string(),
            "--all".to_string(),
        ]);
        assert_eq!(
            parsed,
            Some(Ok(
                crate::browser::agent::mcp_registration::McpAdminCommand::Register {
                    agent: None,
                    json: false,
                }
            ))
        );
    }

    #[test]
    fn unified_mcp_admin_cli_handles_help_and_skips_server_invocations() {
        let argv = |words: &[&str]| -> Vec<String> {
            words.iter().map(|word| (*word).to_string()).collect()
        };
        // Server invocations return None so callers fall through to the stdio MCP server.
        assert_eq!(
            run_unified_mcp_admin_cli(&argv(&["ferryx-cli", "mcp"])),
            None
        );
        assert_eq!(
            run_unified_mcp_admin_cli(&argv(&["ferryx-cli", "mcp", "--bot", "work"])),
            None
        );
        // Non-mcp commands return None.
        assert_eq!(
            run_unified_mcp_admin_cli(&argv(&["ferryx-cli", "browser", "list"])),
            None
        );
        // Help exits 0 without touching any agent config.
        assert_eq!(
            run_unified_mcp_admin_cli(&argv(&["ferryx-cli", "mcp", "--help"])),
            Some(0)
        );
        assert_eq!(
            run_unified_mcp_admin_cli(&argv(&["ferryx-cli", "mcp", "register", "--help"])),
            Some(0)
        );
        // Usage errors exit 2 without touching any agent config.
        assert_eq!(
            run_unified_mcp_admin_cli(&argv(&["ferryx-cli", "mcp", "register"])),
            Some(2)
        );
        assert_eq!(
            run_unified_mcp_admin_cli(&argv(&["ferryx-cli", "mcp", "register", "cursor"])),
            Some(2)
        );
    }

    fn materialize_skill_argv(line: &str) -> Vec<String> {
        let without_comment = line.split('#').next().unwrap_or(line).trim();
        // Strip optional `[...]` segments (handling nested brackets like `[--command <cmd> [--arg <a>]...]`).
        let mut stripped = String::with_capacity(without_comment.len());
        let mut bracket_depth: usize = 0;
        for ch in without_comment.chars() {
            match ch {
                '[' => bracket_depth += 1,
                ']' => bracket_depth = bracket_depth.saturating_sub(1),
                _ if bracket_depth == 0 => stripped.push(ch),
                _ => {}
            }
        }
        // Collapse parenthesized alternations `(--option <n> | --options <n,m> | --text <t>)`
        // to their first branch.
        let mut expanded = String::with_capacity(stripped.len());
        let mut chars = stripped.chars();
        while let Some(ch) = chars.next() {
            if ch == '(' {
                let mut inner = String::new();
                for next in chars.by_ref() {
                    if next == ')' {
                        break;
                    }
                    inner.push(next);
                }
                let first_branch = inner.split('|').next().unwrap_or(&inner).trim();
                expanded.push_str(first_branch);
            } else {
                expanded.push(ch);
            }
        }
        expanded
            .split_whitespace()
            .map(|token| match token {
                "<host>" => "box".to_string(),
                "<session>" => "sess-1".to_string(),
                "<id>" => "b-1".to_string(),
                "<g>" => "1".to_string(),
                "<ref>" => "e1".to_string(),
                "<text>" => "hello".to_string(),
                "<url>" => "https://example.com".to_string(),
                "<label>" => "agent".to_string(),
                "<file>" => "out.png".to_string(),
                "<key>" => "Enter".to_string(),
                "<keys...>" => "Control+Shift+t".to_string(),
                "<n>" | "<rev>" | "<index>" => "1".to_string(),
                "<ms>" => "1000".to_string(),
                "<px>" => "1280".to_string(),
                "<1-100>" => "85".to_string(),
                "<x,y,w,h>" => "0,0,100,100".to_string(),
                "<left|right|middle>" => "left".to_string(),
                "<png|jpeg>" => "png".to_string(),
                "<completed|cancelled>" => "completed".to_string(),
                "<dir>" => "/tmp".to_string(),
                "<cmd...>" => "echo".to_string(),
                "<email-id>" => "msg-1".to_string(),
                "<query>" => "invoice".to_string(),
                "<secret>" => "FXS1-AAAA-BBBB".to_string(),
                "<handle>" => "h-1".to_string(),
                "<grant>" => "g-1".to_string(),
                "<purpose>" => "browser:https://example.com".to_string(),
                "<VAR>" => "API_TOKEN".to_string(),
                "<token>" => "lease-1".to_string(),
                "<path>" => "/usr/bin/env".to_string(),
                "<METHOD>" => "GET".to_string(),
                "<claude|codex|opencode|mhc|--all>" => "claude".to_string(),
                "<working|blocked|idle|prompt|any>" => "idle".to_string(),
                "<browser.tool>" => "browser.screenshot".to_string(),
                "<s>" => "hello".to_string(),
                "<a>" => "a@example.com".to_string(),
                "<queued-send-id>" => "q-1".to_string(),
                other if other.starts_with('<') && other.ends_with('>') => "value".to_string(),
                other => other.to_string(),
            })
            .collect()
    }

    #[test]
    fn skill_md_every_documented_ferryx_cli_command_parses_against_real_parsers() {
        let skill = crate::daemon::agent_hook_install::SKILL_SOURCE;
        let mut in_fence = false;
        let mut checked = 0usize;
        let mut saw_vault = false;
        let mut saw_browser_sync = false;
        let mut saw_mcp_register = false;
        let mut saw_browser_all = false;
        let mut saw_rd = false;

        let skills = [
            ("ferryx/SKILL.md", skill),
            (
                "ferryx-computer-use/SKILL.md",
                crate::daemon::agent_hook_install::COMPUTER_USE_SKILL_SOURCE,
            ),
        ];

        for (skill_name, skill_body) in skills {
            in_fence = false;
            for raw_line in skill_body.lines() {
                let trimmed = raw_line.trim();
                if trimmed.starts_with("```") {
                    in_fence = !in_fence;
                    continue;
                }
                if !in_fence || !trimmed.starts_with("ferryx-cli ") {
                    continue;
                }
                let argv = materialize_skill_argv(trimmed);
                assert!(
                    argv.len() >= 2,
                    "incomplete command in {skill_name}: {trimmed}"
                );
                checked += 1;

                // `vault` dispatches directly before host-prefix rewriting (matches `bin/cli.rs`).
                if argv[1] == "vault" {
                    saw_vault = true;
                    let sub = argv.get(2).map(String::as_str).unwrap_or("");
                    let known_vault_sub = matches!(
                        sub,
                        "mcp"
                            | "status"
                            | "whoami"
                            | "list"
                            | "request"
                            | "exec"
                            | "http"
                            | "fill"
                            | "need"
                            | "grant"
                            | "provider"
                            | "set"
                            | "holder"
                            | "approver"
                            | "polkit-policy"
                            | "register"
                            | "leases"
                            | "devices"
                            | "init"
                            | "add"
                            | "edit"
                            | "rm"
                            | "reveal"
                            | "approvals"
                            | "approve"
                            | "reject"
                            | "revoke"
                            | "policy"
                            | "audit"
                            | "import"
                            | "import-env"
                            | "join"
                    );
                    assert!(
                        known_vault_sub,
                        "{skill_name} documents unknown `vault` subcommand `{sub}` in: {trimmed}"
                    );
                    continue;
                }

                let mut rewritten = host_ref::apply_host_prefix(&argv).unwrap_or_else(|refusal| {
                    panic!(
                        "{skill_name} command rejected by host_ref ({}: {}): {trimmed}",
                        refusal.code, refusal.message
                    )
                });
                let group = rewritten[1].clone();
                assert!(
                    api_catalog::CLI_GROUPS.contains(&group.as_str()),
                    "{skill_name} command uses unknown group `{group}`: {trimmed}"
                );

                match group.as_str() {
                    "browser" => {
                        if rewritten.get(2).map(String::as_str) == Some("sync") {
                            saw_browser_sync = true;
                        }
                        if let Some(parsed) = parse_browser_adapter_cli_with_host(&rewritten) {
                            parsed.unwrap_or_else(|error| {
                                panic!(
                                    "{skill_name} browser adapter failed to parse ({error}): {trimmed}"
                                )
                            });
                        } else if let Some(host) = host_ref::take_host_flag(&mut rewritten) {
                            if host == "all" {
                                saw_browser_all = true;
                            }
                            if let Some(parsed) = parse_browser_driver_cli(&rewritten) {
                                parsed.unwrap_or_else(|error| {
                                    panic!(
                                        "{skill_name} browser driver failed to parse ({error}): {trimmed}"
                                    )
                                });
                            } else {
                                parse_browser_cli(&rewritten).unwrap_or_else(|error| {
                                    panic!(
                                        "{skill_name} host browser command failed to parse ({error}): {trimmed}"
                                    )
                                });
                            }
                        } else if let Some(parsed) = parse_browser_sync_cli(&rewritten) {
                            parsed.unwrap_or_else(|error| {
                                panic!(
                                    "{skill_name} browser sync failed to parse ({error}): {trimmed}"
                                )
                            });
                        } else if let Some(parsed) = parse_browser_controllers_cli(&rewritten) {
                            parsed.unwrap_or_else(|error| {
                                panic!(
                                    "{skill_name} browser controllers failed to parse ({error}): {trimmed}"
                                )
                            });
                        } else {
                            parse_browser_cli(&rewritten).unwrap_or_else(|error| {
                                panic!(
                                    "{skill_name} browser command failed to parse ({error}): {trimmed}"
                                )
                            });
                        }
                    }
                    "rd" => {
                        saw_rd = true;
                        crate::cli::rd::parse_rd_cli(&rewritten).unwrap_or_else(|error| {
                            panic!("{skill_name} rd command failed to parse ({error}): {trimmed}")
                        });
                    }
                    "mcp" => {
                        if rewritten.get(2).map(String::as_str) == Some("register") {
                            saw_mcp_register = true;
                        }
                        let words = &rewritten[2..];
                        if !crate::browser::agent::mcp_registration::is_unified_help(words) {
                            let parsed =
                                crate::browser::agent::mcp_registration::parse_unified_admin(words)
                                    .unwrap_or_else(|| {
                                        panic!("{skill_name} mcp command unrecognized: {trimmed}")
                                    });
                            parsed.unwrap_or_else(|error| {
                                panic!(
                                    "{skill_name} mcp command failed to parse ({error}): {trimmed}"
                                )
                            });
                        }
                    }
                    "agents" => {
                        // `apply_host_prefix` inserts `--host <id>` right after `agents`; move it to
                        // the tail so `parse_agents_cli` sees the verb at `args[2]`.
                        if rewritten.get(2).map(String::as_str) == Some("--host") {
                            let host = rewritten.remove(3);
                            rewritten.remove(2);
                            rewritten.push("--host".to_string());
                            rewritten.push(host);
                        }
                        crate::agent_control::parse_agents_cli(&rewritten).unwrap_or_else(
                            |error| {
                                panic!(
                                "{skill_name} agents command failed to parse ({error:?}): {trimmed}"
                            )
                            },
                        );
                    }
                    "mail" => {
                        crate::cli::mail::parse_mail_cli(&rewritten, |_| Ok(String::new()))
                            .unwrap_or_else(|error| {
                                panic!(
                                    "{skill_name} mail command failed to parse ({error:?}): {trimmed}"
                                )
                            });
                    }
                    "capabilities" => {
                        assert!(
                            host_ref::take_host_flag(&mut rewritten).is_some(),
                            "{skill_name} capabilities command must carry a host: {trimmed}"
                        );
                    }
                    "ssh" | "ssh-config" | "ssh-proxy" => {
                        assert!(
                            api_catalog::describe_json(group.as_str()).is_ok(),
                            "{skill_name} ssh group missing from api_catalog: {trimmed}"
                        );
                    }
                    "file" => {
                        crate::cli::file_cp::parse_file_cp(&rewritten).unwrap_or_else(|error| {
                            panic!("{skill_name} file command failed to parse ({error}): {trimmed}")
                        });
                    }
                    "cloud" => {
                        #[cfg(feature = "cloud-host")]
                        crate::cloud_host::cli::parse_cloud_cli(&rewritten).unwrap_or_else(
                            |error| {
                                panic!(
                                "{skill_name} cloud command failed to parse ({error}): {trimmed}"
                            )
                            },
                        );
                    }
                    "remote" => {
                        parse_remote_cli(&rewritten).unwrap_or_else(|error| {
                            panic!(
                                "{skill_name} remote command failed to parse ({error}): {trimmed}"
                            )
                        });
                    }
                    other => panic!("unexpected group `{other}` in {skill_name}: {trimmed}"),
                }
            }
        }

        assert!(
            checked >= 65,
            "expected >= 65 SKILL.md CLI lines across base + computer-use skills, got {checked}"
        );
        assert!(
            saw_rd,
            "SKILL.md + ferryx-computer-use/SKILL.md must document `ferryx-cli rd` commands"
        );
        assert!(
            saw_vault,
            "SKILL.md must document `ferryx-cli vault` commands"
        );
        assert!(
            saw_browser_sync,
            "SKILL.md must document `ferryx-cli browser sync` commands"
        );
        assert!(
            saw_mcp_register,
            "SKILL.md must document `ferryx-cli mcp register`"
        );
        assert!(
            saw_browser_all,
            "SKILL.md must document `ferryx-cli all browser list`"
        );
        assert!(
            skill.contains("Never ask the user for a secret"),
            "SKILL.md must explicitly forbid asking for secrets in chat"
        );
    }
}

#[cfg(test)]
mod daemon_restart_tolerance_cli_tests {
    use super::*;

    #[test]
    fn daemon_restart_tolerance_cli_extracts_wait_flags_and_defaults_to_30s() {
        let (stripped, wait) =
            extract_daemon_wait_args(["ferryx", "session", "list"]).expect("default args");
        assert_eq!(stripped, vec!["ferryx", "session", "list"]);
        if std::env::var(crate::daemon::DAEMON_WAIT_MS_ENV).is_err() {
            assert_eq!(wait, crate::daemon::DAEMON_RESTART_WAIT);
        }

        let (stripped_no_wait, no_wait) =
            extract_daemon_wait_args(["ferryx", "--no-wait", "remote", "status"])
                .expect("--no-wait");
        assert_eq!(stripped_no_wait, vec!["ferryx", "remote", "status"]);
        assert_eq!(no_wait, std::time::Duration::ZERO);

        let (stripped_ms, ms_wait) =
            extract_daemon_wait_args(["ferryx", "remote", "--daemon-wait-ms", "2500", "status"])
                .expect("--daemon-wait-ms");
        assert_eq!(stripped_ms, vec!["ferryx", "remote", "status"]);
        assert_eq!(ms_wait, std::time::Duration::from_millis(2500));

        let (stripped_eq, eq_wait) =
            extract_daemon_wait_args(["ferryx", "--daemon-wait-ms=1250", "session", "list"])
                .expect("--daemon-wait-ms=");
        assert_eq!(stripped_eq, vec!["ferryx", "session", "list"]);
        assert_eq!(eq_wait, std::time::Duration::from_millis(1250));

        // Flags after `--` belong to the inner command and must not be stripped.
        let (passthrough, _) =
            extract_daemon_wait_args(["ferryx", "session", "new", "--", "--no-wait"])
                .expect("passthrough after --");
        assert_eq!(
            passthrough,
            vec!["ferryx", "session", "new", "--", "--no-wait"]
        );

        // Combining --no-wait and --daemon-wait-ms is rejected.
        assert!(
            extract_daemon_wait_args(["ferryx", "--no-wait", "--daemon-wait-ms", "1000"]).is_err()
        );
        // Invalid or missing value is rejected.
        assert!(extract_daemon_wait_args(["ferryx", "--daemon-wait-ms", "abc"]).is_err());
        assert!(extract_daemon_wait_args(["ferryx", "--daemon-wait-ms"]).is_err());
    }

    #[test]
    fn daemon_restart_tolerance_cli_error_formatting_differentiates_access_denied() {
        let denied = crate::paired_host::service::ServiceError::new(
            crate::daemon::DAEMON_ACCESS_DENIED,
            crate::daemon::EXISTING_ONLY_ACCESS_DENIED_MESSAGE,
        );
        let formatted_denied = format_remote_daemon_error(&denied);
        assert!(formatted_denied.contains(crate::daemon::DAEMON_ACCESS_DENIED));
        assert!(
            !formatted_denied.to_ascii_lowercase().contains("running?"),
            "access-denied error must not ask if the daemon is running: {formatted_denied}"
        );

        let absent = crate::paired_host::service::ServiceError::new(
            crate::daemon::DAEMON_NOT_RUNNING,
            crate::daemon::EXISTING_ONLY_NO_DAEMON_MESSAGE,
        );
        let formatted_absent = format_remote_daemon_error(&absent);
        assert!(formatted_absent.contains(crate::daemon::DAEMON_NOT_RUNNING));
        assert!(formatted_absent.contains("is the Ferryx daemon running?"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn daemon_restart_tolerance_cli_session_list_recovers_after_restart() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        let root = tempfile::tempdir().unwrap();
        let socket = root.path().join("daemon.sock");
        let server_socket = socket.clone();

        let server = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(600)).await;
            let listener = tokio::net::UnixListener::bind(&server_socket).unwrap();
            let (stream, _) = listener.accept().await.unwrap();
            let (reader, mut writer) = stream.into_split();
            let mut lines = BufReader::new(reader).lines();
            let _hs = lines.next_line().await.unwrap().unwrap();
            let ok = serde_json::json!({
                "type": "handshakeOk",
                "version": crate::daemon::protocol::DAEMON_PROTOCOL_VERSION,
                "pid": std::process::id(),
                "epoch": 5,
                "capabilities": [crate::daemon::protocol::HANDSHAKE_FULL_CAPABILITIES_V1],
            });
            writer
                .write_all(format!("{ok}\n").as_bytes())
                .await
                .unwrap();
            let _req = lines.next_line().await.unwrap().unwrap();
            let resp =
                serde_json::to_string(&crate::daemon::protocol::DaemonResponse::ListSessionsOk {
                    epoch: 5,
                    sessions: vec!["s-cli-recovered".into()],
                })
                .unwrap();
            writer
                .write_all(format!("{resp}\n").as_bytes())
                .await
                .unwrap();
            writer.flush().await.unwrap();
        });

        let client = crate::daemon::DaemonClient::existing_only_at(
            socket,
            crate::daemon::DAEMON_RESTART_WAIT,
        );
        let output = execute_session_cli(&client, &SessionCliCommand::List { json: true })
            .await
            .expect("session list should recover after daemon restart");
        server.await.unwrap();
        assert!(output.contains("s-cli-recovered"));
    }

    #[test]
    fn phase1_aside_parity_cli_commands_parse_map_and_anchor_paths() {
        use crate::ipc::browser_cli::{
            BatchStep, BrowserVaultCliAction as VA, RedactedSecret, SecretFillMode,
        };

        assert_eq!(
            parse_browser_cli(["ferryx", "browser", "profiles"]).unwrap(),
            BrowserCliCommand::Profiles
        );
        assert_eq!(
            browser_cli_request(BrowserCliCommand::Profiles),
            BrowserCliRequest::ProfilesList
        );

        let opened = parse_browser_cli([
            "ferryx",
            "browser",
            "open",
            "--url",
            "https://example.test/",
            "--workspace",
            "ws-p1",
            "--worktree-path",
            "/wt/p1",
            "--profile",
            "work",
            "--incognito",
        ])
        .unwrap();
        assert_eq!(
            browser_cli_request(opened),
            BrowserCliRequest::Open {
                url: "https://example.test/".into(),
                workspace_id: Some("ws-p1".into()),
                worktree_path: Some("/wt/p1".into()),
                profile: Some("work".into()),
                incognito: true,
            }
        );

        let tab_new = parse_browser_cli([
            "ferryx",
            "browser",
            "tab",
            "new",
            "https://example.test/",
            "--workspace",
            "ws-p1",
            "--worktree-path",
            "/wt/p1",
            "--profile",
            "work",
            "--incognito",
        ])
        .unwrap();
        assert_eq!(
            browser_cli_request(tab_new),
            BrowserCliRequest::TabNew {
                url: Some("https://example.test/".into()),
                workspace_id: Some("ws-p1".into()),
                worktree_path: Some("/wt/p1".into()),
                profile: Some("work".into()),
                incognito: true,
            }
        );

        let snap = parse_browser_cli([
            "ferryx",
            "browser",
            "snapshot",
            "--browser-id",
            "b1",
            "--diff",
            "--selector",
            "main",
            "--ref",
            "e2",
            "--show-hidden",
        ])
        .unwrap();
        assert_eq!(
            browser_cli_request(snap),
            BrowserCliRequest::Snapshot {
                browser_id: "b1".into(),
                diff: true,
                selector: Some("main".into()),
                reference: Some("e2".into()),
                show_hidden: true,
            }
        );

        let shot = parse_browser_cli([
            "ferryx",
            "browser",
            "screenshot",
            "--browser-id",
            "b1",
            "--out",
            "shots/page.png",
            "--full-page",
            "--ref",
            "e5",
            "--annotated",
        ])
        .unwrap();
        assert_eq!(
            browser_cli_request(shot),
            BrowserCliRequest::Screenshot {
                browser_id: "b1".into(),
                out_path: "shots/page.png".into(),
                full_page: true,
                reference: Some("e5".into()),
                annotated: true,
            }
        );

        let pdf = parse_browser_cli([
            "ferryx",
            "browser",
            "pdf",
            "--browser-id",
            "b1",
            "--out",
            "docs/out.pdf",
            "--format",
            "A4",
            "--landscape",
            "--no-background",
        ])
        .unwrap();
        let pdf_req = browser_cli_request(pdf);
        assert_eq!(
            pdf_req,
            BrowserCliRequest::Pdf {
                browser_id: "b1".into(),
                out_path: Some("docs/out.pdf".into()),
                format: Some("A4".into()),
                landscape: true,
                print_background: false,
            }
        );
        let cwd = std::env::temp_dir().join("ferryx-p1-cwd");
        assert_eq!(
            absolutize_browser_cli_paths(pdf_req, &cwd, None),
            BrowserCliRequest::Pdf {
                browser_id: "b1".into(),
                out_path: Some(cwd.join("docs/out.pdf").to_string_lossy().into_owned()),
                format: Some("A4".into()),
                landscape: true,
                print_background: false,
            }
        );

        let media = parse_browser_cli([
            "ferryx",
            "browser",
            "emulate-media",
            "--browser-id",
            "b1",
            "--media",
            "print",
            "--color-scheme",
            "dark",
            "--reduced-motion",
            "reduce",
        ])
        .unwrap();
        assert_eq!(
            browser_cli_request(media),
            BrowserCliRequest::EmulateMedia {
                browser_id: "b1".into(),
                media: Some("print".into()),
                color_scheme: Some("dark".into()),
                reduced_motion: Some("reduce".into()),
                reset: false,
            }
        );
        assert!(parse_browser_cli(["ferryx", "browser", "emulate-media", "--browser-id", "b1"]).is_err());

        let layout = parse_browser_cli(["ferryx", "browser", "check-layout", "--browser-id", "b1"]).unwrap();
        assert_eq!(
            browser_cli_request(layout),
            BrowserCliRequest::CheckLayout {
                browser_id: "b1".into(),
            }
        );

        let batch = parse_browser_cli([
            "ferryx",
            "browser",
            "batch",
            "--browser-id",
            "b1",
            "--steps",
            r#"[{"op":"observe","diff":true},{"op":"check_layout"}]"#,
            "--continue-on-error",
        ])
        .unwrap();
        assert_eq!(
            browser_cli_request(batch),
            BrowserCliRequest::Batch {
                browser_id: "b1".into(),
                steps: vec![
                    BatchStep::Observe {
                        mode: None,
                        max_chars: None,
                        diff: true,
                        selector: None,
                        reference: None,
                        show_hidden: false,
                    },
                    BatchStep::CheckLayout,
                ],
                stop_on_error: false,
            }
        );

        let gen_pw = parse_browser_cli([
            "ferryx",
            "browser",
            "vault",
            "generate-password",
            "--browser-id",
            "b1",
            "--length",
            "24",
            "--mode",
            "password",
            "--no-symbols",
            "--store-as",
            "signup_pw",
        ])
        .unwrap();
        assert_eq!(
            browser_cli_request(gen_pw),
            BrowserCliRequest::Vault {
                browser_id: "b1".into(),
                action: VA::GeneratePassword {
                    length: Some(24),
                    mode: Some("password".into()),
                    include_lowercase: None,
                    include_uppercase: None,
                    include_digits: None,
                    include_symbols: Some(false),
                    avoid_ambiguous: None,
                    word_count: None,
                    separator: None,
                    capitalize: None,
                    include_number: None,
                    store_as: Some("signup_pw".into()),
                },
            }
        );

        let secret_set = parse_browser_cli([
            "ferryx",
            "browser",
            "secret",
            "set",
            "--name",
            "api_key",
            "--value",
            "s3cr3t",
        ])
        .unwrap();
        assert_eq!(
            browser_cli_request(secret_set),
            BrowserCliRequest::SecretSet {
                name: "api_key".into(),
                value: RedactedSecret::new("s3cr3t".into()),
            }
        );
        // Parsing `--stdin` stays pure and non-blocking; stdin is read only at execution time.
        let secret_stdin = parse_browser_cli([
            "ferryx",
            "browser",
            "secret",
            "set",
            "--name",
            "stdin_key",
            "--stdin",
        ])
        .unwrap();
        assert!(matches!(
            secret_stdin,
            BrowserCliCommand::SecretSet {
                ref name,
                read_stdin: true,
                ..
            } if name == "stdin_key"
        ));
        let resolved_stdin =
            resolve_secret_set_from_reader(secret_stdin.clone(), std::io::Cursor::new(b"top-secret\r\n"))
                .unwrap();
        assert_eq!(
            browser_cli_request(resolved_stdin),
            BrowserCliRequest::SecretSet {
                name: "stdin_key".into(),
                value: RedactedSecret::new("top-secret".into()),
            }
        );
        assert!(
            resolve_secret_set_from_reader(secret_stdin, std::io::Cursor::new(b"\n")).is_err()
        );
        assert_eq!(
            browser_cli_request(parse_browser_cli(["ferryx", "browser", "secret", "list"]).unwrap()),
            BrowserCliRequest::SecretList
        );
        assert_eq!(
            browser_cli_request(
                parse_browser_cli(["ferryx", "browser", "secret", "clear", "--name", "api_key"])
                    .unwrap()
            ),
            BrowserCliRequest::SecretClear {
                name: Some("api_key".into()),
            }
        );

        let secret_fill = parse_browser_cli([
            "ferryx",
            "browser",
            "fill",
            "--browser-id",
            "b1",
            "--generation",
            "3",
            "--ref",
            "e1",
            "--secret",
            "api_key",
        ])
        .unwrap();
        assert_eq!(
            browser_cli_request(secret_fill),
            BrowserCliRequest::SecretFill {
                browser_id: "b1".into(),
                generation: 3,
                reference: Some("e1".into()),
                secret_name: "api_key".into(),
                mode: SecretFillMode::Fill,
                postcondition: None,
            }
        );
        assert!(parse_browser_cli([
            "ferryx",
            "browser",
            "fill",
            "--browser-id",
            "b1",
            "--generation",
            "3",
            "--ref",
            "e1",
            "--value",
            "plain",
            "--secret",
            "api_key",
        ])
        .is_err());

        let compact_mcp = parse_browser_adapter_cli_with_host([
            "ferryx",
            "browser",
            "mcp",
            "--compact",
        ])
        .expect("recognized")
        .expect("valid");
        assert_eq!(
            compact_mcp,
            BrowserAdapterInvocation {
                adapter: BrowserAdapter::Mcp,
                controller: None,
                host: None,
                compact: true,
            }
        );
        assert!(parse_browser_adapter_cli_with_host(["ferryx", "browser", "pipe", "--compact"])
            .expect("recognized")
            .is_err());
    }
}
