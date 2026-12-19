//! `ferryx <host> <command> ...` — the paired host as the first token.
//!
//! This module owns two contracts: which groups can reach another machine and how each
//! spells the host once the prefix is removed, and [`resolve_host`], the one rule every
//! command uses to turn that token into a paired host.
use crate::cli::api_catalog::CLI_GROUPS;
use crate::paired_host::inventory::HostView;

pub const EXIT_NOT_FOUND: i32 = 3;
pub const EXIT_REFUSED: i32 = 4;

/// The code for a host token that more than one paired host answers to.
pub const AMBIGUOUS_HOST: &str = "AMBIGUOUS_HOST";

/// The exit code for a refused command aimed at a host: 3 when the daemon or the host is not
/// there, 4 for everything that was refused.
pub fn refusal_exit_code(code: &str) -> i32 {
    match code {
        "NOT_FOUND" => EXIT_NOT_FOUND,
        _ => EXIT_REFUSED,
    }
}

/// A host token that names no single paired host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostMiss {
    /// `NOT_FOUND`, or [`AMBIGUOUS_HOST`] when several hosts answer to the token.
    pub code: &'static str,
    pub message: String,
    /// Every host the token matched; empty for `NOT_FOUND`.
    pub candidates: Vec<HostView>,
}

impl HostMiss {
    /// 3 for a name nothing answers to, 4 for an ambiguous name, which is refused.
    pub fn exit_code(&self) -> i32 {
        if self.candidates.is_empty() {
            EXIT_NOT_FOUND
        } else {
            EXIT_REFUSED
        }
    }

    /// `{"candidates":[{"hostId","displayLabel","machineId"}]}` for an ambiguous token, so a
    /// caller can pick one by its host id without parsing the message.
    pub fn details(&self) -> Option<serde_json::Value> {
        if self.candidates.is_empty() {
            return None;
        }
        let candidates: Vec<serde_json::Value> = self
            .candidates
            .iter()
            .map(|host| {
                serde_json::json!({
                    "hostId": host.host_id,
                    "displayLabel": host.display_label,
                    "machineId": host.machine_id,
                })
            })
            .collect();
        Some(serde_json::json!({ "candidates": candidates }))
    }
}

/// The one rule for turning a host token into a paired host, shared by `exec`, `tunnel`,
/// `file cp` and the daemon's `agents`, `browser` and `capabilities` forwarding.
///
/// A host id names its host outright. Any other token is matched against display labels and
/// machine ids and must match exactly one host: two hosts with the same label are refused
/// with [`AMBIGUOUS_HOST`] and their ids, never resolved to whichever is listed first.
pub fn resolve_host(hosts: &[HostView], name: &str) -> Result<HostView, HostMiss> {
    if let Some(host) = hosts.iter().find(|host| host.host_id == name) {
        return Ok(host.clone());
    }
    let named: Vec<&HostView> = hosts
        .iter()
        .filter(|host| host.display_label == name || host.machine_id == name)
        .collect();
    match named.as_slice() {
        [] => Err(HostMiss {
            code: "NOT_FOUND",
            message: format!("no paired host is named {name}"),
            candidates: Vec::new(),
        }),
        [host] => Ok((*host).clone()),
        _ => {
            let listed: Vec<String> = named
                .iter()
                .map(|host| {
                    format!(
                        "{} ({}, machine {})",
                        host.host_id, host.display_label, host.machine_id
                    )
                })
                .collect();
            Err(HostMiss {
                code: AMBIGUOUS_HOST,
                message: format!(
                    "{} paired hosts answer to {name}: {}; name one by its host id",
                    named.len(),
                    listed.join(", ")
                ),
                candidates: named.iter().copied().cloned().collect(),
            })
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostRefusal {
    pub code: &'static str,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostSpelling {
    /// `--host <id>`, inserted right after the group name.
    Flag,
    Unsupported,
}

pub fn spelling(group: &str) -> HostSpelling {
    match group {
        "agents" | "supervisor" | "browser" | "capabilities" | "exec" | "tunnel" | "ssh"
        | "ssh-proxy" => HostSpelling::Flag,
        _ => HostSpelling::Unsupported,
    }
}

/// Removes `--host <id>` from an argument list, returning the id it named.
///
/// A browser command is the one place where the flag has to be taken back out: its parser
/// rejects unknown options, so the id is read here and the request is routed by the caller.
pub fn take_host_flag(args: &mut Vec<String>) -> Option<String> {
    let index = args.iter().position(|arg| arg == "--host")?;
    let value = args.get(index + 1)?.clone();
    args.drain(index..=index + 1);
    Some(value)
}

/// Groups whose host is named inline, inside an argument, rather than by a prefix. A prefix
/// cannot be applied to them: `file cp <src> <dst>` takes `<host>:<path>` on whichever side
/// is remote, so the prefix would have to guess the side. They are refused, and the refusal
/// teaches the inline form instead of silently dropping the host and running here.
fn inline_host_hint(group: &str) -> Option<&'static str> {
    match group {
        "file" => {
            Some("`file` names its host inside the path: `ferryx-cli file cp <host>:<path> <path>`")
        }
        _ => None,
    }
}

pub fn host_capable_groups() -> Vec<&'static str> {
    CLI_GROUPS
        .iter()
        .copied()
        .filter(|group| spelling(group) != HostSpelling::Unsupported)
        .collect()
}

/// A prefix is recognised only when the first token is not a known group and the second is.
/// That rule is what keeps every existing command working: before it, the first token was
/// always a group or a launch mode.
pub fn split_host_prefix(args: &[String]) -> Option<(String, Vec<String>)> {
    let host = args.get(1)?;
    let group = args.get(2)?;
    if host.is_empty() || host.starts_with('-') {
        return None;
    }
    if CLI_GROUPS.contains(&host.as_str()) || !CLI_GROUPS.contains(&group.as_str()) {
        return None;
    }
    let mut argv = Vec::with_capacity(args.len() - 1);
    argv.push(args[0].clone());
    argv.extend(args[2..].iter().cloned());
    Some((host.clone(), argv))
}

/// Returns the argv unchanged when there is no host prefix, so callers can run it
/// unconditionally. A group that cannot reach a host is refused rather than being allowed
/// to act on this machine under a host name.
pub fn apply_host_prefix(args: &[String]) -> Result<Vec<String>, HostRefusal> {
    let Some((host, argv)) = split_host_prefix(args) else {
        return Ok(args.to_vec());
    };
    let group = argv[1].as_str();
    match spelling(group) {
        HostSpelling::Flag => {
            let mut out = Vec::with_capacity(argv.len() + 2);
            out.push(argv[0].clone());
            out.push(argv[1].clone());
            out.push("--host".to_string());
            out.push(host.clone());
            out.extend(argv[2..].iter().cloned());
            Ok(out)
        }
        HostSpelling::Unsupported => {
            let hint = inline_host_hint(group)
                .map(|hint| format!(" {hint}."))
                .unwrap_or_default();
            Err(HostRefusal {
                code: "TARGET_UNSUPPORTED",
                message: format!(
                    "`{group}` cannot run against host `{host}` yet; host-capable groups are: {}.{hint} \
                     Run `{group}` here without a host to act on this machine",
                    host_capable_groups().join(", ")
                ),
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| item.to_string()).collect()
    }

    fn host(host_id: &str, display_label: &str, machine_id: &str) -> HostView {
        HostView {
            host_id: host_id.into(),
            relay_origin: "https://relay.test".into(),
            machine_id: machine_id.into(),
            display_label: display_label.into(),
            grant_scope: crate::paired_host::inventory::GrantScope::Machine,
            generation: crate::scoped_contracts::Epoch(1),
            auth_status: crate::paired_host::inventory::AuthStatus::Paired,
            online: true,
            ssh_host_id: None,
            device_id: None,
            unavailable_reason: None,
            published_origins: Vec::new(),
        }
    }

    #[test]
    fn a_host_resolves_by_id_label_or_machine_id() {
        let hosts = vec![
            host("h-1", "omarchy", "m-1"),
            host("h-2", "maho-mac", "m-2"),
        ];
        for name in ["h-2", "maho-mac", "m-2"] {
            assert_eq!(resolve_host(&hosts, name).expect(name).host_id, "h-2");
        }
        let miss = resolve_host(&hosts, "nobody").expect_err("no host answers");
        assert_eq!(miss.code, "NOT_FOUND");
        assert_eq!(miss.exit_code(), EXIT_NOT_FOUND);
        assert_eq!(miss.details(), None);
    }

    #[test]
    fn an_ambiguous_name_is_refused_with_its_candidates() {
        let hosts = vec![
            host("h-1", "build", "m-1"),
            host("h-2", "other", "m-2"),
            host("h-3", "build", "m-3"),
        ];
        let miss = resolve_host(&hosts, "build").expect_err("two hosts are labelled build");
        assert_eq!(miss.code, AMBIGUOUS_HOST);
        assert_eq!(miss.exit_code(), EXIT_REFUSED);
        let ids: Vec<&str> = miss
            .candidates
            .iter()
            .map(|host| host.host_id.as_str())
            .collect();
        assert_eq!(ids, ["h-1", "h-3"]);
        assert_eq!(
            miss.details().unwrap()["candidates"][1],
            serde_json::json!({ "hostId": "h-3", "displayLabel": "build", "machineId": "m-3" })
        );
        // Each candidate's id still names it outright.
        assert_eq!(resolve_host(&hosts, "h-3").unwrap().host_id, "h-3");
    }

    #[test]
    fn a_host_id_wins_over_another_hosts_label() {
        let hosts = vec![host("h-1", "h-2", "m-1"), host("h-2", "air", "m-2")];
        assert_eq!(resolve_host(&hosts, "h-2").unwrap().host_id, "h-2");
    }

    #[test]
    fn a_missing_host_exits_3_and_a_refusal_4() {
        assert_eq!(refusal_exit_code("NOT_FOUND"), EXIT_NOT_FOUND);
        assert_eq!(refusal_exit_code(AMBIGUOUS_HOST), EXIT_REFUSED);
        assert_eq!(refusal_exit_code("TARGET_UNSUPPORTED"), EXIT_REFUSED);
    }

    #[test]
    fn a_known_group_stays_a_group() {
        let args = argv(&["ferryx-cli", "browser", "snapshot", "--browser-id", "b1"]);
        assert_eq!(split_host_prefix(&args), None);
        assert_eq!(apply_host_prefix(&args).unwrap(), args);
    }

    #[test]
    fn a_host_before_a_group_is_the_host() {
        let (host, rest) =
            split_host_prefix(&argv(&["ferryx-cli", "air", "agents", "list", "--json"]))
                .expect("host prefix");
        assert_eq!(host, "air");
        assert_eq!(rest, argv(&["ferryx-cli", "agents", "list", "--json"]));
    }

    #[test]
    fn a_group_name_is_never_read_as_a_host() {
        assert_eq!(
            split_host_prefix(&argv(&["ferryx-cli", "browser", "browser"])),
            None
        );
    }

    #[test]
    fn a_host_without_a_group_is_not_a_prefix() {
        assert_eq!(split_host_prefix(&argv(&["ferryx-cli", "air"])), None);
        assert_eq!(
            split_host_prefix(&argv(&["ferryx-cli", "air", "not-a-group"])),
            None
        );
    }

    #[test]
    fn a_flag_first_is_not_a_host() {
        assert_eq!(
            split_host_prefix(&argv(&["ferryx-cli", "--version", "agents"])),
            None
        );
    }

    #[test]
    fn the_host_flag_is_inserted_before_the_trailing_text() {
        let out = apply_host_prefix(&argv(&[
            "ferryx-cli",
            "air",
            "agents",
            "send",
            "s-1",
            "hello",
            "world",
        ]))
        .unwrap();
        assert_eq!(
            out,
            argv(&[
                "ferryx-cli",
                "agents",
                "--host",
                "air",
                "send",
                "s-1",
                "hello",
                "world",
            ])
        );
    }

    #[test]
    fn browser_takes_the_host_flag_and_gives_it_back() {
        let out = apply_host_prefix(&argv(&[
            "ferryx-cli",
            "air",
            "browser",
            "snapshot",
            "--browser-id",
            "b1",
        ]))
        .expect("browser reaches a host");
        assert_eq!(
            out,
            argv(&[
                "ferryx-cli",
                "browser",
                "--host",
                "air",
                "snapshot",
                "--browser-id",
                "b1",
            ])
        );
        let mut rest = out;
        assert_eq!(take_host_flag(&mut rest).as_deref(), Some("air"));
        assert_eq!(
            rest,
            argv(&["ferryx-cli", "browser", "snapshot", "--browser-id", "b1"]),
            "the parser sees no --host option"
        );
    }

    #[test]
    fn a_group_that_cannot_reach_a_host_is_refused() {
        let refusal = apply_host_prefix(&argv(&["ferryx-cli", "air", "mcp", "--something"]))
            .expect_err("mcp has no host path");
        assert_eq!(refusal.code, "TARGET_UNSUPPORTED");
        assert!(refusal.message.contains("mcp"));
        assert!(refusal.message.contains("agents"));
    }

    #[test]
    fn file_is_refused_with_its_inline_spelling() {
        let refusal = apply_host_prefix(&argv(&["ferryx-cli", "air", "file", "cp", "a", "b"]))
            .expect_err("a prefix cannot say which side of a copy is remote");
        assert_eq!(refusal.code, "TARGET_UNSUPPORTED");
        assert!(
            refusal.message.contains("air"),
            "the refusal names the host it refused"
        );
        assert!(
            refusal.message.contains("<host>:<path>"),
            "the refusal teaches the inline form: {}",
            refusal.message
        );
    }

    #[test]
    fn no_group_silently_drops_a_host() {
        // A prefix that is accepted must put the host somewhere. Anything that cannot is
        // refused, because dropping it would run the command on this machine instead.
        for group in CLI_GROUPS {
            let args = argv(&["ferryx-cli", "air", group, "sub"]);
            match apply_host_prefix(&args) {
                Ok(out) => {
                    // `browser` hands the flag to a parser that rejects unknown options, so the
                    // caller takes it back out; every other accepted group keeps it in argv.
                    let mut out = out;
                    let taken = take_host_flag(&mut out);
                    assert!(
                        taken.as_deref() == Some("air") || out.iter().any(|token| token == "air"),
                        "{group} accepted the prefix but lost the host: {out:?}"
                    );
                }
                Err(refusal) => assert_eq!(refusal.code, "TARGET_UNSUPPORTED"),
            }
        }
    }
}
