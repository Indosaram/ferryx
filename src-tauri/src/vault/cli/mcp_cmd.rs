//! `ferryx-cli vault mcp <list|install|uninstall>` subcommand handlers.
//!
//! Directly delegates to `crate::vault::mcp_register` with injectable home directory and CLI
//! runner so tests never touch the developer's real `$HOME` or external agent binaries.

use std::io::{self, Write};
use std::path::Path;

use crate::vault::mcp_register::{
    self, AgentRegistrationStatus, CliRunner, InstallMethod, InstallResult, McpAgent,
    McpRegisterError, RegistrationState, UninstallResult,
};

pub const EXIT_OK: i32 = 0;
pub const EXIT_USAGE: i32 = 2;
pub const EXIT_DENIED: i32 = 3;
pub const EXIT_FAILED: i32 = 4;

/// Injectable execution context for `vault mcp` management subcommands.
pub struct McpCmdContext<'a> {
    pub home_override: Option<&'a Path>,
    pub cli_runner: &'a dyn CliRunner,
    pub stdout: &'a mut dyn Write,
    pub stderr: &'a mut dyn Write,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum McpAction {
    List { json: bool },
    Install { agent: String, json: bool },
    UninstallAgent { agent: String, json: bool },
    UninstallAll { json: bool },
}

/// Runs `list`, `install <agent>`, `uninstall <agent>`, or `uninstall --all`.
pub fn run_mcp_subcommand(args: &[String], ctx: &mut McpCmdContext<'_>) -> i32 {
    let action = match parse_action(args) {
        Ok(action) => action,
        Err(message) => {
            if let Err(error) = writeln!(ctx.stderr, "ferryx-cli vault mcp: {message}") {
                tracing::debug!(%error, "failed writing vault mcp usage to stderr");
            }
            return EXIT_USAGE;
        }
    };
    match action {
        McpAction::List { json } => handle_list(ctx, json),
        McpAction::Install { agent, json } => handle_install(&agent, ctx, json),
        McpAction::UninstallAgent { agent, json } => handle_uninstall_agent(&agent, ctx, json),
        McpAction::UninstallAll { json } => handle_uninstall_all(ctx, json),
    }
}

fn parse_action(args: &[String]) -> Result<McpAction, String> {
    let mut json = false;
    let mut all_flag = false;
    let mut positional: Vec<&str> = Vec::with_capacity(args.len());

    for arg in args {
        match arg.as_str() {
            "--json" => json = true,
            "--all" => all_flag = true,
            flag if flag.starts_with('-') => return Err(format!("unknown flag `{flag}`")),
            word => positional.push(word),
        }
    }

    match positional.as_slice() {
        ["list"] if !all_flag => Ok(McpAction::List { json }),
        ["install", agent] if !all_flag => Ok(McpAction::Install {
            agent: (*agent).to_owned(),
            json,
        }),
        ["uninstall"] if all_flag => Ok(McpAction::UninstallAll { json }),
        ["uninstall", agent] if !all_flag => Ok(McpAction::UninstallAgent {
            agent: (*agent).to_owned(),
            json,
        }),
        ["install"] => Err("usage: ferryx-cli vault mcp install <agent> [--json]".to_owned()),
        ["uninstall"] => {
            Err("usage: ferryx-cli vault mcp uninstall <agent|--all> [--json]".to_owned())
        }
        _ => Err(
            "usage: ferryx-cli vault mcp [list|install <agent>|uninstall <agent|--all>] [--json]"
                .to_owned(),
        ),
    }
}

fn handle_list(ctx: &mut McpCmdContext<'_>, json: bool) -> i32 {
    match mcp_register::list_registrations(ctx.home_override) {
        Ok(rows) => finish_write(write_list(ctx.stdout, &rows, json)),
        Err(error) => write_register_error(ctx.stderr, &error),
    }
}

fn handle_install(agent: &str, ctx: &mut McpCmdContext<'_>, json: bool) -> i32 {
    let parsed = match McpAgent::parse(agent) {
        Ok(agent) => agent,
        Err(error) => return write_register_error(ctx.stderr, &error),
    };
    match mcp_register::install(parsed, ctx.home_override, ctx.cli_runner) {
        Ok(outcome) => match record_opt_out(ctx.home_override, parsed, false) {
            Ok(()) => finish_write(write_install(ctx.stdout, &outcome, json)),
            Err(error) => write_register_error(ctx.stderr, &error),
        },
        Err(error) => write_register_error(ctx.stderr, &error),
    }
}

fn handle_uninstall_agent(agent: &str, ctx: &mut McpCmdContext<'_>, json: bool) -> i32 {
    let parsed = match McpAgent::parse(agent) {
        Ok(agent) => agent,
        Err(error) => return write_register_error(ctx.stderr, &error),
    };
    match mcp_register::uninstall(parsed, ctx.home_override) {
        Ok(outcome) => match record_opt_out(ctx.home_override, parsed, true) {
            Ok(()) => finish_write(write_uninstall(ctx.stdout, &outcome, json)),
            Err(error) => write_register_error(ctx.stderr, &error),
        },
        Err(error) => write_register_error(ctx.stderr, &error),
    }
}

fn handle_uninstall_all(ctx: &mut McpCmdContext<'_>, json: bool) -> i32 {
    let outcome = mcp_register::uninstall_all(ctx.home_override);
    let opt_out = McpAgent::ALL
        .iter()
        .try_for_each(|&agent| record_opt_out(ctx.home_override, agent, true));
    let written = write_uninstall_all(ctx.stdout, &outcome.outcomes, json);
    match outcome.error.or_else(|| opt_out.err()) {
        None => finish_write(written),
        Some(error) => {
            if let Err(io_err) = written {
                tracing::debug!(%io_err, "failed writing vault mcp uninstall --all output");
            }
            write_register_error(ctx.stderr, &error)
        }
    }
}

fn finish_write(result: io::Result<()>) -> i32 {
    match result {
        Ok(()) => EXIT_OK,
        Err(_) => EXIT_FAILED,
    }
}

fn write_list(out: &mut dyn Write, rows: &[AgentRegistrationStatus], json: bool) -> io::Result<()> {
    if json {
        return write_json_line(out, rows);
    }
    for row in rows {
        if !row.supported {
            writeln!(out, "{}\tunsupported", row.agent)?;
            continue;
        }
        let state = state_label(row.state);
        if let Some(code) = &row.error_code {
            writeln!(
                out,
                "{}\t{state}\t{}\t({code})",
                row.agent,
                row.config_path.display()
            )?;
        } else {
            writeln!(out, "{}\t{state}\t{}", row.agent, row.config_path.display())?;
        }
    }
    Ok(())
}

fn write_install(out: &mut dyn Write, outcome: &InstallResult, json: bool) -> io::Result<()> {
    if json {
        return write_json_line(out, outcome);
    }
    writeln!(
        out,
        "{}: installed ({}) at {}",
        outcome.agent,
        install_method_label(outcome.method),
        outcome.config_path.display()
    )
}

fn write_uninstall(out: &mut dyn Write, outcome: &UninstallResult, json: bool) -> io::Result<()> {
    if json {
        return write_json_line(out, outcome);
    }
    writeln!(
        out,
        "{}: {} ({})",
        outcome.agent,
        uninstall_label(outcome),
        outcome.config_path.display()
    )
}

fn write_uninstall_all(
    out: &mut dyn Write,
    outcomes: &[UninstallResult],
    json: bool,
) -> io::Result<()> {
    if json {
        return write_json_line(out, outcomes);
    }
    for outcome in outcomes {
        writeln!(
            out,
            "{}: {} ({})",
            outcome.agent,
            uninstall_label(outcome),
            outcome.config_path.display()
        )?;
    }
    Ok(())
}

fn write_json_line<T: serde::Serialize + ?Sized>(out: &mut dyn Write, value: &T) -> io::Result<()> {
    let text = serde_json::to_string(value).map_err(io::Error::other)?;
    writeln!(out, "{text}")
}

fn write_register_error(err: &mut dyn Write, error: &McpRegisterError) -> i32 {
    if let Err(io_err) = writeln!(err, "{}: {error}", error.code()) {
        tracing::debug!(%io_err, "failed writing vault mcp error to stderr");
    }
    match error {
        McpRegisterError::AgentUnsupported { .. } => EXIT_USAGE,
        McpRegisterError::NameTaken { .. } => EXIT_DENIED,
        McpRegisterError::ConfigUnparsable { .. }
        | McpRegisterError::HomeUnavailable
        | McpRegisterError::CliFailed { .. }
        | McpRegisterError::Io { .. } => EXIT_FAILED,
    }
}

/// A CLI `uninstall` opts the agent out of the settings action that registers every detected agent,
/// and an `install` opts it back in, exactly like the settings toggle, so that action never re-adds
/// an entry the user removed.
fn record_opt_out(
    home_override: Option<&Path>,
    agent: McpAgent,
    opted_out: bool,
) -> Result<(), McpRegisterError> {
    mcp_register::set_opted_out(&mcp_register::opt_out_path(home_override), agent, opted_out)
}

const fn state_label(state: RegistrationState) -> &'static str {
    match state {
        RegistrationState::Enabled => "enabled",
        RegistrationState::Disabled => "disabled",
        RegistrationState::UserModified => "user-modified",
    }
}

const fn install_method_label(method: InstallMethod) -> &'static str {
    match method {
        InstallMethod::Cli => "cli",
        InstallMethod::ConfigFile => "config-file",
        InstallMethod::AlreadyInstalled => "already-installed",
    }
}

const fn uninstall_label(outcome: &UninstallResult) -> &'static str {
    if outcome.removed {
        "removed"
    } else if outcome.preserved_user_entry {
        "preserved (user-modified)"
    } else {
        "not installed"
    }
}
