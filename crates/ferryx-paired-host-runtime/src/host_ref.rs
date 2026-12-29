//! Pure paired-host token resolution and host-flag helpers shared by CLI and daemon callers.

use crate::inventory::HostView;

pub const EXIT_NOT_FOUND: i32 = 3;
pub const EXIT_REFUSED: i32 = 4;

pub use ferryx_foundation::constants::AMBIGUOUS_HOST;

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
        "agents" | "agent-accounts" | "supervisor" | "browser" | "rd" | "capabilities"
        | "exec" | "tunnel" | "ssh" | "ssh-proxy" => HostSpelling::Flag,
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

#[cfg(test)]
mod tests {
    use super::*;

    fn host(host_id: &str, display_label: &str, machine_id: &str) -> HostView {
        HostView {
            host_id: host_id.into(),
            relay_origin: "https://relay.test".into(),
            machine_id: machine_id.into(),
            display_label: display_label.into(),
            grant_scope: crate::inventory::GrantScope::Machine,
            generation: ferryx_foundation::scoped_contracts::Epoch(1),
            auth_status: crate::inventory::AuthStatus::Paired,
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
}
