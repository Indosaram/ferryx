//! clap argument model. A `--secret` flag deliberately does not exist.

use std::path::PathBuf;

use clap::{Args, Parser, Subcommand};

#[derive(Debug, Parser)]
#[command(name = "keyferryx", version, about = "Broker-backed vault CLI")]
pub struct Cli {
    /// Print machine-readable JSON.
    #[arg(long, global = true)]
    pub json: bool,
    /// Broker home directory.
    #[arg(long, env = "KEYFERRYX_HOME", global = true)]
    pub home: Option<PathBuf>,
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Check broker status and device id.
    Init,
    /// Show the canonical JSON schema for hand-written scripts.
    Schema,
    /// Add one encrypted item; the secret never travels in argv.
    Add(AddArgs),
    /// List item summaries; never prints secret values.
    List(GlobalListArgs),
    /// Update one item's metadata or secret.
    Edit(EditArgs),
    /// Delete one item.
    Rm(IdArgs),
    /// Reveal one secret after broker-side presence approval.
    Reveal(IdArgs),
    /// List or watch pending approvals.
    Approvals(ApprovalsArgs),
    /// Approve a pending request after broker-side presence.
    Approve(ApproveArgs),
    /// Reject a pending request.
    Reject(IdArgs),
    /// Inspect or apply policy (subcommand: show|apply|check).
    Policy {
        #[command(subcommand)]
        command: PolicyCommand,
    },
    /// Emergency revocation.
    Revoke(RevokeArgs),
    /// Audit chain operations (subcommand: tail|verify|stats).
    Audit {
        #[command(subcommand)]
        command: AuditCommand,
    },
    /// List enrolled devices.
    Devices,
    /// Import external vault data (subcommand: kdbx|bitwarden).
    Import {
        #[command(subcommand)]
        command: ImportCommand,
    },
    /// Agent identity from the agent socket.
    Whoami,
    /// Request a lease through the agent socket.
    Request(RequestArgs),
    /// Run one program with the item's value in one environment variable.
    Exec(ExecArgs),
    /// Send one HTTP request; the item decides the header and allowed hosts.
    Http(HttpArgs),
    /// Fill a browser tab's login form with the item.
    Fill(FillArgs),
    /// Ask the owner to register a secret and print its item id.
    Need(NeedArgs),
    /// Manage approvals that cover a bounded number of uses (subcommand: list|create|revoke).
    Grant {
        #[command(subcommand)]
        command: GrantCommand,
    },
    /// Connect 1Password or Bitwarden (subcommand: list|connect|disconnect|unlock|lock).
    Provider {
        #[command(subcommand)]
        command: ProviderCommand,
    },
    /// Set where an item's value comes from and where it may be sent.
    Set(SetArgs),
    /// Inspect leases visible to this agent principal.
    Leases(LeasesArgs),
    /// Run the long-lived broker.
    Daemon(DaemonArgs),
    /// Register a new agent and print its capability.
    Register(RegisterArgs),
    /// Model Context Protocol stdio server.
    Mcp,
    /// Internal one-decision OS presence helper.
    PresenceHelper(HelperArgs),
}

#[derive(Debug, Args)]
pub struct GlobalListArgs {
    /// Read summaries from the agent surface instead of the owner surface.
    #[arg(long)]
    pub agent: bool,
}

#[derive(Debug, Args)]
pub struct AddArgs {
    pub kind: String,
    #[arg(long)]
    pub title: String,
    #[arg(long)]
    pub username: Option<String>,
    #[arg(long)]
    pub origin: Option<String>,
    #[arg(long)]
    pub tag: Vec<String>,
    /// Read the secret from stdin instead of a no-echo terminal prompt.
    #[arg(long)]
    pub stdin: bool,
}

#[derive(Debug, Args)]
pub struct EditArgs {
    pub id: String,
    pub title: Option<String>,
    pub username: Option<String>,
    pub origin: Option<String>,
    pub tag: Vec<String>,
    pub stdin: bool,
}

#[derive(Debug, Args)]
pub struct IdArgs {
    pub id: String,
}

#[derive(Debug, Args)]
pub struct ApprovalsArgs {
    /// Poll until interrupted or until `--once` returns one batch.
    #[arg(long)]
    pub watch: bool,
    /// Exit after one poll; valid only with `--watch`.
    #[arg(long, requires = "watch")]
    pub once: bool,
}

#[derive(Debug, Args)]
pub struct ApproveArgs {
    pub id: String,
    /// Override the requested lease TTL in seconds.
    #[arg(long)]
    pub ttl: Option<i64>,
    /// Warn and allow an interpreter target.
    #[arg(long)]
    pub interpreter_ok: bool,
}

#[derive(Debug, Subcommand)]
pub enum PolicyCommand {
    Show,
    Apply(PolicyApplyArgs),
    Check(PolicyCheckArgs),
}

#[derive(Debug, Args)]
pub struct PolicyApplyArgs {
    pub file: PathBuf,
}

#[derive(Debug, Args)]
pub struct PolicyCheckArgs {
    pub principal: String,
    pub item: String,
    pub purpose: String,
}

#[derive(Debug, Args)]
pub struct RevokeArgs {
    #[arg(long, conflicts_with_all = ["principal", "item", "all"])]
    pub lease: Option<String>,
    #[arg(long, conflicts_with_all = ["lease", "item", "all"])]
    pub principal: Option<String>,
    #[arg(long, conflicts_with_all = ["lease", "principal", "all"])]
    pub item: Option<String>,
    #[arg(long, conflicts_with_all = ["lease", "principal", "item"])]
    pub all: bool,
}

#[derive(Debug, Subcommand)]
pub enum AuditCommand {
    Tail(AuditTailArgs),
    Verify,
    Stats(AuditStatsArgs),
}

#[derive(Debug, Args)]
pub struct AuditTailArgs {
    #[arg(long, default_value_t = 50)]
    pub n: usize,
}

#[derive(Debug, Args)]
pub struct AuditStatsArgs {
    #[arg(long, default_value = "24h")]
    pub since: String,
}

#[derive(Debug, Subcommand)]
pub enum ImportCommand {
    Kdbx(KdbxArgs),
    Bitwarden(BitwardenArgs),
}

#[derive(Debug, Args)]
pub struct KdbxArgs {
    pub file: PathBuf,
    #[arg(long)]
    pub keyfile: Option<PathBuf>,
    #[arg(long)]
    pub stdin: bool,
}

#[derive(Debug, Args)]
pub struct BitwardenArgs {
    pub file: PathBuf,
    #[arg(long)]
    pub stdin: bool,
}

#[derive(Debug, Args)]
pub struct RequestArgs {
    #[arg(long)]
    pub item: String,
    #[arg(long)]
    pub purpose: String,
    #[arg(long)]
    pub reason: String,
}

#[derive(Debug, Args)]
pub struct ExecArgs {
    #[arg(long)]
    pub item: String,
    #[arg(long)]
    pub env: String,
    #[arg(long)]
    pub lease: Option<String>,
    #[arg(long)]
    pub program: String,
    #[arg(long)]
    pub cwd: Option<PathBuf>,
    /// Shown to the owner when approval is needed.
    #[arg(long)]
    pub reason: Option<String>,
    #[arg(last = true)]
    pub argv: Vec<String>,
}

#[derive(Debug, Args)]
pub struct HttpArgs {
    #[arg(long)]
    pub item: String,
    #[arg(long)]
    pub method: String,
    #[arg(long)]
    pub url: String,
    #[arg(long)]
    pub lease: Option<String>,
    #[arg(long = "header")]
    pub headers: Vec<String>,
    #[arg(long)]
    pub body: Option<String>,
    /// Shown to the owner when approval is needed.
    #[arg(long)]
    pub reason: Option<String>,
}

#[derive(Debug, Args)]
pub struct FillArgs {
    #[arg(long)]
    pub item: String,
    #[arg(long)]
    pub tab: String,
    #[arg(long)]
    pub reason: Option<String>,
}

#[derive(Debug, Args)]
pub struct NeedArgs {
    pub title: String,
    #[arg(long, default_value = "api_key")]
    pub kind: String,
    #[arg(long)]
    pub reason: String,
    /// Suggested host; repeatable.
    #[arg(long = "host")]
    pub hosts: Vec<String>,
    #[arg(long)]
    pub header: Option<String>,
    #[arg(long, allow_hyphen_values = true)]
    pub prefix: Option<String>,
    #[arg(long)]
    pub origin: Option<String>,
}

#[derive(Debug, Subcommand)]
pub enum GrantCommand {
    List,
    Create(GrantCreateArgs),
    Revoke(IdArgs),
}

#[derive(Debug, Args)]
pub struct GrantCreateArgs {
    #[arg(long)]
    pub item: String,
    /// Exact principal, or a prefix ending in `:*` or `/*`.
    #[arg(long)]
    pub principal: String,
    /// Lifetime in seconds.
    #[arg(long)]
    pub ttl: i64,
    #[arg(long)]
    pub uses: u32,
}

#[derive(Debug, Subcommand)]
pub enum ProviderCommand {
    List,
    Connect(ProviderConnectArgs),
    Disconnect(ProviderArgs),
    /// Unlock Bitwarden for this broker process; the password is never stored.
    Unlock(ProviderUnlockArgs),
    Lock,
}

#[derive(Debug, Args)]
pub struct ProviderArgs {
    /// `onepassword` or `bitwarden`.
    pub provider: String,
}

#[derive(Debug, Args)]
pub struct ProviderConnectArgs {
    /// `onepassword` or `bitwarden`.
    pub provider: String,
    /// Absolute path of `op` or `bw`; found on PATH when absent.
    #[arg(long)]
    pub path: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub struct ProviderUnlockArgs {
    #[arg(long)]
    pub stdin: bool,
}

#[derive(Debug, Args)]
pub struct SetArgs {
    pub id: String,
    /// Host the value may be sent to; repeatable.
    #[arg(long = "host")]
    pub hosts: Vec<String>,
    #[arg(long)]
    pub header: Option<String>,
    #[arg(long, allow_hyphen_values = true)]
    pub prefix: Option<String>,
    /// `onepassword` or `bitwarden`.
    #[arg(long, requires = "reference")]
    pub provider: Option<String>,
    /// `op://vault/item/field`, or a Bitwarden item id.
    #[arg(long = "ref", requires = "provider")]
    pub reference: Option<String>,
    /// Bitwarden field: password, username, notes or field:<name>.
    #[arg(long, requires = "provider")]
    pub field: Option<String>,
}

#[derive(Debug, Args)]
pub struct LeasesArgs {
    pub lease_id: Option<String>,
}

#[derive(Debug, Args)]
pub struct DaemonArgs {
    #[arg(long)]
    pub home: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub struct RegisterArgs {
    pub name: String,
}

#[derive(Debug, Args)]
pub struct HelperArgs {
    #[arg(long)]
    pub reason: String,
    #[arg(long)]
    pub timeout: String,
}
