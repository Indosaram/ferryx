//! Session-ref translation between a standby and the lease holder it forwards to. The holder
//! names its own panes `local:<id>`, this standby by `selfHostIdOnHolder` and every other
//! machine by its own paired-host id; this standby names the holder by its paired-host id and
//! itself `local`. Holder answers are rewritten into this machine's names, and every host this
//! machine sends the holder is rewritten into the holder's.
use std::collections::BTreeMap;

use ferryx_hub::supervisor::panel_contract::SessionRef;
use serde_json::Value;

use crate::paired_host::inventory::HostView;

const LOCAL: &str = ferryx_hub::agent_control::LOCAL_HOST_ID;

/// How the holder and this machine name the paired machines, from one holder snapshot read.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct HolderNames {
    /// This machine's paired-host id for the holder.
    pub holder_host: String,
    /// The holder's paired-host id for this machine (`selfHostIdOnHolder`).
    pub self_on_holder: Option<String>,
    /// The holder's paired hosts, host id to machine id (`hostMachines`).
    pub holder_hosts: BTreeMap<String, String>,
    /// Whether the holder could read its inventory: `false` when it answered null for both.
    pub holder_inventory: bool,
    /// This machine's paired hosts, host id to machine id.
    pub own_hosts: BTreeMap<String, String>,
}

impl HolderNames {
    /// The names a holder snapshot read carries, with this machine's own inventory.
    pub(crate) fn of(holder_host: &str, own: &[HostView], snapshot: &Value) -> Self {
        let holder_hosts: BTreeMap<String, String> = snapshot
            .get("hostMachines")
            .and_then(Value::as_object)
            .map(|machines| {
                machines
                    .iter()
                    .filter_map(|(host, machine)| {
                        Some((host.clone(), machine.as_str()?.to_owned()))
                    })
                    .collect()
            })
            .unwrap_or_default();
        Self {
            holder_host: holder_host.to_owned(),
            self_on_holder: snapshot
                .get("selfHostIdOnHolder")
                .and_then(Value::as_str)
                .map(str::to_owned),
            holder_hosts,
            holder_inventory: snapshot.get("hostMachines").is_some_and(Value::is_object),
            own_hosts: own
                .iter()
                .map(|host| (host.host_id.clone(), host.machine_id.clone()))
                .collect(),
        }
    }

    /// A holder host id in this machine's names: the holder's `local` is the holder, this
    /// machine is `local`, a machine both have paired is this machine's id for it, and any
    /// other host stays the holder's id verbatim (a URL every ref parser already splits).
    pub(crate) fn to_local_host(&self, host: &str) -> String {
        if host == LOCAL {
            return self.holder_host.clone();
        }
        if self.self_on_holder.as_deref() == Some(host) {
            return LOCAL.to_owned();
        }
        self.holder_hosts
            .get(host)
            .and_then(|machine| self.own_host_of(machine))
            .unwrap_or_else(|| host.to_owned())
    }

    /// One of this machine's host ids in the holder's names, or the refusal code when the
    /// holder has no name for this machine: `INVENTORY_INCOMPLETE` when it could not read its
    /// inventory, else `REMOTE_HOST_UNMAPPED`. A host neither side maps is sent verbatim; the
    /// holder refuses what it does not know.
    pub(crate) fn to_holder_host(&self, host: &str) -> Result<String, &'static str> {
        if host == LOCAL {
            return match (&self.self_on_holder, self.holder_inventory) {
                (Some(own), _) => Ok(own.clone()),
                (None, false) => Err(INVENTORY_INCOMPLETE),
                (None, true) => {
                    Err(crate::remote::server::supervisor_api::peer::REMOTE_HOST_UNMAPPED_CODE)
                }
            };
        }
        if host == self.holder_host {
            return Ok(LOCAL.to_owned());
        }
        Ok(self
            .own_hosts
            .get(host)
            .and_then(|machine| {
                self.holder_hosts
                    .iter()
                    .find(|(_, known)| *known == machine)
                    .map(|(id, _)| id.clone())
            })
            .unwrap_or_else(|| host.to_owned()))
    }

    fn own_host_of(&self, machine: &str) -> Option<String> {
        self.own_hosts
            .iter()
            .find(|(_, known)| *known == machine)
            .map(|(id, _)| id.clone())
    }

    /// A holder session ref in this machine's names; a string that is no ref stays as it is.
    pub(crate) fn to_local_ref(&self, raw: &str) -> String {
        match SessionRef::parse(raw) {
            Ok(parsed) => SessionRef::new(
                &self.to_local_host(parsed.host_id()),
                parsed.backend_session_id(),
            )
            .to_string(),
            Err(_) => raw.to_owned(),
        }
    }

    /// One of this machine's session refs in the holder's names.
    pub(crate) fn to_holder_ref(&self, raw: &str) -> Result<String, &'static str> {
        match SessionRef::parse(raw) {
            Ok(parsed) => Ok(SessionRef::new(
                &self.to_holder_host(parsed.host_id())?,
                parsed.backend_session_id(),
            )
            .to_string()),
            Err(_) => Ok(raw.to_owned()),
        }
    }

    /// Rewrites a holder answer into this machine's names: every `sessionRef`, `hostId` and
    /// `mentions` entry, at any depth.
    pub(crate) fn localize(&self, value: &mut Value) {
        match value {
            Value::Object(fields) => {
                for (key, field) in fields.iter_mut() {
                    match (key.as_str(), &mut *field) {
                        ("sessionRef", Value::String(raw)) => *raw = self.to_local_ref(raw),
                        ("hostId", Value::String(host)) => *host = self.to_local_host(host),
                        ("mentions", Value::Array(refs)) => {
                            for entry in refs.iter_mut() {
                                if let Value::String(raw) = entry {
                                    *raw = self.to_local_ref(raw);
                                }
                            }
                        }
                        (_, nested) => self.localize(nested),
                    }
                }
            }
            Value::Array(items) => items.iter_mut().for_each(|item| self.localize(item)),
            _ => {}
        }
    }
}

/// The holder could not read its paired-host inventory, so a machine it should know is unnamed.
pub(crate) const INVENTORY_INCOMPLETE: &str = "INVENTORY_INCOMPLETE";

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paired_host::inventory::AuthStatus;
    use serde_json::json;

    const PRO: &str = "https://relay.test/host/mach-pro";
    const AIR_ON_PRO: &str = "https://relay.test/host/mach-air";
    const WIN_ON_PRO: &str = "https://relay.test:443/host/mach-win";
    const WIN_ON_AIR: &str = "https://other.test/host/mach-win";
    const LINUX_ON_PRO: &str = "https://relay.test/host/mach-linux";

    fn own(host_id: &str, machine: &str) -> HostView {
        let mut host = super::super::holder_link::tests::host(machine, AuthStatus::Paired);
        host.host_id = host_id.to_owned();
        host
    }

    /// Air (standby) paired to Pro (holder) and Windows; Pro also paired to Linux, which Air
    /// has never paired.
    fn names() -> HolderNames {
        HolderNames::of(
            PRO,
            &[own(PRO, "mach-pro"), own(WIN_ON_AIR, "mach-win")],
            &json!({
                "selfHostIdOnHolder": AIR_ON_PRO,
                "hostMachines": { AIR_ON_PRO: "mach-air", WIN_ON_PRO: "mach-win", LINUX_ON_PRO: "mach-linux" },
            }),
        )
    }

    #[test]
    fn holder_refs_are_rewritten_into_this_machines_names() {
        let names = names();
        assert_eq!(
            names.to_local_ref("local:pane-1"),
            format!("{PRO}:pane-1"),
            "the holder's own pane"
        );
        assert_eq!(
            names.to_local_ref(&format!("{AIR_ON_PRO}:s:2")),
            "local:s:2",
            "this machine's pane"
        );
        assert_eq!(
            names.to_local_ref(&format!("{WIN_ON_PRO}:w1")),
            format!("{WIN_ON_AIR}:w1"),
            "a machine both paired"
        );
        assert_eq!(names.to_local_ref("not a ref"), "not a ref");
    }

    /// A machine only the holder paired keeps the holder's URL id verbatim: it parses as one
    /// ref, splits back into the same host and backend id, and goes back to the holder as is.
    #[test]
    fn an_unmapped_third_host_ref_round_trips_verbatim() {
        let names = names();
        let raw = format!("{LINUX_ON_PRO}:sess:7");
        let local = names.to_local_ref(&raw);
        assert_eq!(local, raw);
        let parsed = SessionRef::parse(&local).expect("the verbatim ref parses");
        assert_eq!(parsed.host_id(), LINUX_ON_PRO);
        assert_eq!(parsed.backend_session_id(), "sess:7");
        assert_eq!(names.to_holder_ref(&local), Ok(raw));
    }

    #[test]
    fn this_machines_hosts_are_rewritten_into_the_holders_names() {
        let names = names();
        assert_eq!(names.to_holder_host("local"), Ok(AIR_ON_PRO.to_owned()));
        assert_eq!(names.to_holder_host(PRO), Ok("local".to_owned()));
        assert_eq!(names.to_holder_host(WIN_ON_AIR), Ok(WIN_ON_PRO.to_owned()));
        assert_eq!(
            names.to_holder_ref(&format!("{PRO}:p1")),
            Ok("local:p1".to_owned())
        );
    }

    /// A holder that has not paired this machine cannot run its panes; one that could not read
    /// its inventory says so instead of claiming the machine is unknown.
    #[test]
    fn a_local_pane_without_a_holder_name_is_refused_with_the_reason() {
        let unpaired = HolderNames::of(
            PRO,
            &[],
            &json!({ "selfHostIdOnHolder": null, "hostMachines": {} }),
        );
        assert_eq!(
            unpaired.to_holder_host("local"),
            Err("REMOTE_HOST_UNMAPPED")
        );
        let unread = HolderNames::of(
            PRO,
            &[],
            &json!({ "selfHostIdOnHolder": null, "hostMachines": null }),
        );
        assert_eq!(unread.to_holder_host("local"), Err(INVENTORY_INCOMPLETE));
    }

    #[test]
    fn a_holder_answer_is_localized_at_every_depth() {
        let mut answer = json!({
            "sessions": [{ "sessionRef": "local:a", "hostId": "local", "title": "local:a" }],
            "decisions": { "items": [{ "sessionRef": format!("{AIR_ON_PRO}:b"), "mentions": ["local:c"] }] },
        });
        names().localize(&mut answer);
        assert_eq!(answer["sessions"][0]["sessionRef"], format!("{PRO}:a"));
        assert_eq!(answer["sessions"][0]["hostId"], PRO);
        assert_eq!(
            answer["sessions"][0]["title"], "local:a",
            "only ref fields are rewritten"
        );
        assert_eq!(answer["decisions"]["items"][0]["sessionRef"], "local:b");
        assert_eq!(
            answer["decisions"]["items"][0]["mentions"][0],
            format!("{PRO}:c")
        );
    }
}
