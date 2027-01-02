use serde::{Deserialize, Serialize};

/// Wire code of a refused supervisor request: its fence is below the account's stored maximum.
/// Nothing was executed or typed.
pub const STALE_SUPERVISOR_FENCE: &str = ferryx_hub_proto::agent_control::STALE_SUPERVISOR_FENCE;

/// Wire code of a supervisor input the sending machine did not send: it is not the lease
/// holder at this instant. Never a stale fence; nothing stands down.
pub const SUPERVISOR_NOT_HOLDER: &str = ferryx_hub_proto::agent_control::SUPERVISOR_NOT_HOLDER;

/// Wire code of a fenced request whose higher fence could not be stored; nothing ran.
pub const SUPERVISOR_FENCE_UNAVAILABLE: &str =
    ferryx_hub_proto::agent_control::SUPERVISOR_FENCE_UNAVAILABLE;

/// Advertised by a daemon that serves `POST supervisor/fence` and ratchets fenced requests.
pub const SUPERVISOR_FENCE_CAPABILITY: &str = "supervisorFenceV1";

/// Advertised by a peer that knows supervisor bots: it reads `supervisorId` on fences and
/// fenced agent-control requests. A peer without it only ever receives `default` fences (D21).
pub const SUPERVISOR_BOTS_CAPABILITY: &str = "supervisorBotsV1";

/// Advertised by a machine that can open a hub database converted to the work core. A hub is
/// released or sent only to such a machine.
pub const SUPERVISOR_WORK_CORE_CAPABILITY: &str = "supervisorWorkCoreV1";

/// Wire code of a fenced request for a bot other than `default` addressed to a peer that does
/// not advertise [`SUPERVISOR_BOTS_CAPABILITY`]; nothing was sent. Also of a hub move refused
/// because the other machine lacks [`SUPERVISOR_WORK_CORE_CAPABILITY`].
pub const SUPERVISOR_PEER_TOO_OLD: &str = "SUPERVISOR_PEER_TOO_OLD";

pub fn default_supervisor_id() -> String {
    ferryx_hub_proto::supervisor_home::DEFAULT_SUPERVISOR_ID.to_owned()
}

/// Shared serde deserializer for required wire `supervisorId` fields: refuses `null`,
/// non-strings, malformed bot ids, and over-long (> 32 char) ids.
pub fn deserialize_supervisor_id<'de, D>(deserializer: D) -> Result<String, D::Error>
where
    D: serde::Deserializer<'de>,
{
    use ferryx_hub_proto::supervisor_home::SupervisorId;
    let raw = String::deserialize(deserializer)?;
    let parsed = SupervisorId::parse(&raw).map_err(serde::de::Error::custom)?;
    Ok(parsed.as_str().to_owned())
}

/// Shared serde deserializer for optional wire `supervisorId` fields (`#[serde(default)]`
/// handles absence as `None`, meaning `default`; any present value — including `null` — must be
/// a valid bot id string).
pub fn deserialize_optional_supervisor_id<'de, D>(
    deserializer: D,
) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    deserialize_supervisor_id(deserializer).map(Some)
}

/// An optional `supervisorId` whose explicit `null` is refused (`#[serde(default)]` keeps absence
/// as `None`). The id itself is validated where the bot is admitted.
pub fn deserialize_present_supervisor_id<'de, D>(
    deserializer: D,
) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    String::deserialize(deserializer).map(Some)
}

/// One supervisor lease fence, the relay account user id it was issued for and the bot whose
/// lease it is (`default` when the wire names none).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SupervisorFence {
    pub account: String,
    pub fence: u64,
    #[serde(
        default = "default_supervisor_id",
        deserialize_with = "deserialize_supervisor_id"
    )]
    pub supervisor_id: String,
}

impl SupervisorFence {
    /// A fence of the `default` bot.
    pub fn new(account: impl Into<String>, fence: u64) -> Self {
        Self {
            account: account.into(),
            fence,
            supervisor_id: default_supervisor_id(),
        }
    }

    /// This fence for bot `supervisor_id`.
    pub fn for_bot(self, supervisor_id: impl Into<String>) -> Self {
        Self {
            supervisor_id: supervisor_id.into(),
            ..self
        }
    }

    /// Whether this is the `default` bot's fence, the only one an older peer may receive.
    pub fn is_default_bot(&self) -> bool {
        self.supervisor_id == ferryx_hub_proto::supervisor_home::DEFAULT_SUPERVISOR_ID
    }

    /// The `supervisorId` a peer body carries: `None` for `default`, which every peer reads
    /// from an absent field, so an older peer never sees the new field for it.
    pub fn peer_supervisor_id(&self) -> Option<&str> {
        (!self.is_default_bot()).then_some(self.supervisor_id.as_str())
    }

    /// The fence a request carries, from its two optional wire fields; the `default` bot's.
    /// Neither is a request without a fence (never fenced); a fence without its account is
    /// malformed.
    pub fn from_wire(
        fence: Option<u64>,
        account: Option<String>,
    ) -> Result<Option<Self>, FenceRefusal> {
        Self::from_wire_for(fence, account, None)
    }

    /// [`Self::from_wire`] with the request's optional `supervisorId` (absent = `default`).
    /// A `supervisorId` that is not a bot id is malformed; one without a fence is ignored
    /// (the request is not fenced).
    pub fn from_wire_for(
        fence: Option<u64>,
        account: Option<String>,
        supervisor_id: Option<String>,
    ) -> Result<Option<Self>, FenceRefusal> {
        let supervisor_id = match supervisor_id {
            None => None,
            Some(raw) => Some(
                ferryx_hub_proto::supervisor_home::SupervisorId::parse(&raw)
                    .map_err(|_| FenceRefusal::Invalid("supervisorId is not a supervisor bot id"))?
                    .as_str()
                    .to_owned(),
            ),
        };
        match (fence, account) {
            (None, None) => Ok(None),
            (Some(fence), Some(account)) if !account.trim().is_empty() => Ok(Some(Self {
                account: account.trim().to_owned(),
                fence,
                supervisor_id: supervisor_id.unwrap_or_else(default_supervisor_id),
            })),
            _ => Err(FenceRefusal::Invalid(
                "a supervisor fence needs both supervisorFence and supervisorAccount",
            )),
        }
    }
}

/// Why a fenced request was not executed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FenceRefusal {
    /// The request's fence is below the account's stored maximum.
    Stale { fence: u64, max: u64 },
    /// This machine is not the supervisor lease holder right now; nothing was sent.
    NotHolder,
    /// The fence fields are malformed.
    Invalid(&'static str),
    /// A higher fence could not be stored, so the request was not executed.
    NotPersisted(String),
    /// The stored maximum could not be read, so no fenced request is admitted until a fence
    /// push rewrites it.
    Unreadable(String),
}

impl FenceRefusal {
    pub fn code(&self) -> &'static str {
        match self {
            FenceRefusal::Stale { .. } => STALE_SUPERVISOR_FENCE,
            FenceRefusal::NotHolder => SUPERVISOR_NOT_HOLDER,
            FenceRefusal::Invalid(_) => "INVALID_REQUEST",
            FenceRefusal::NotPersisted(_) | FenceRefusal::Unreadable(_) => {
                SUPERVISOR_FENCE_UNAVAILABLE
            }
        }
    }

    pub fn message(&self) -> String {
        match self {
            FenceRefusal::Stale { fence, max } => format!(
                "supervisor fence {fence} is older than {max}; another machine holds the supervisor lease"
            ),
            FenceRefusal::NotHolder => {
                "this machine does not hold the supervisor lease now; nothing was sent".to_owned()
            }
            FenceRefusal::Invalid(why) => (*why).to_owned(),
            FenceRefusal::NotPersisted(why) => {
                format!("the supervisor fence could not be stored; nothing was executed: {why}")
            }
            FenceRefusal::Unreadable(why) => format!(
                "the stored supervisor fence is unreadable; nothing is executed until the lease holder pushes its fence again: {why}"
            ),
        }
    }
}

/// The optional daemon-wire fields of a fence: `supervisorFence`, `supervisorAccount` and
/// `supervisorId`. A daemon request goes to this machine's own daemon (same build), so the bot
/// id always rides with a fence.
pub fn wire(fence: Option<SupervisorFence>) -> (Option<u64>, Option<String>, Option<String>) {
    match fence {
        Some(fence) => (
            Some(fence.fence),
            Some(fence.account),
            Some(fence.supervisor_id),
        ),
        None => (None, None, None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fence(account: &str, fence: u64) -> SupervisorFence {
        SupervisorFence::new(account, fence)
    }

    #[test]
    fn wire_fields_need_each_other() {
        assert_eq!(SupervisorFence::from_wire(None, None), Ok(None));
        assert_eq!(
            SupervisorFence::from_wire(Some(4), Some("user-1".into())),
            Ok(Some(fence("user-1", 4)))
        );
        assert!(SupervisorFence::from_wire(Some(4), None).is_err());
        assert!(SupervisorFence::from_wire(None, Some("user-1".into())).is_err());
        assert!(SupervisorFence::from_wire(Some(4), Some(" ".into())).is_err());
    }

    /// malformed_input: a `supervisorId` that is not a bot id is refused before anything is
    /// ratcheted; an absent one is `default`; one without a fence leaves the request unfenced.
    #[test]
    fn a_wire_supervisor_id_must_be_a_bot_id() {
        assert_eq!(
            SupervisorFence::from_wire_for(Some(4), Some("acct".into()), None),
            Ok(Some(fence("acct", 4)))
        );
        assert_eq!(
            SupervisorFence::from_wire_for(Some(4), Some("acct".into()), Some("work".into())),
            Ok(Some(fence("acct", 4).for_bot("work")))
        );
        for bad in ["", "Work", "../x", "9lives", "a b"] {
            assert!(
                matches!(
                    SupervisorFence::from_wire_for(Some(4), Some("acct".into()), Some(bad.into())),
                    Err(FenceRefusal::Invalid(_))
                ),
                "{bad:?} is not a bot id"
            );
        }
        assert_eq!(
            SupervisorFence::from_wire_for(None, None, Some("work".into())),
            Ok(None)
        );
        // An old serialized fence (no supervisorId) is the default bot's.
        let old: SupervisorFence = serde_json::from_str(r#"{"account":"acct","fence":2}"#).unwrap();
        assert_eq!(old, fence("acct", 2));
        assert!(old.is_default_bot());
        assert_eq!(old.peer_supervisor_id(), None);
        assert_eq!(
            fence("acct", 2).for_bot("work").peer_supervisor_id(),
            Some("work")
        );
    }

    #[test]
    fn supervisor_fence_wire_rejects_null_non_string_malformed_and_overlong_ids() {
        let overlong = "a".repeat(33);
        for bad in [
            serde_json::json!(null),
            serde_json::json!(123),
            serde_json::json!(true),
            serde_json::json!([]),
            serde_json::json!({}),
            serde_json::json!(""),
            serde_json::json!("Work"),
            serde_json::json!("../x"),
            serde_json::json!("1abc"),
            serde_json::json!(overlong),
        ] {
            let payload = serde_json::json!({
                "account": "acct",
                "fence": 4,
                "supervisorId": bad,
            });
            assert!(
                serde_json::from_value::<SupervisorFence>(payload).is_err(),
                "SupervisorFence must refuse supervisorId {bad}"
            );
        }
        let ok: SupervisorFence = serde_json::from_value(serde_json::json!({
            "account": "acct",
            "fence": 4,
            "supervisorId": "work",
        }))
        .unwrap();
        assert_eq!(ok.supervisor_id, "work");
    }
}
