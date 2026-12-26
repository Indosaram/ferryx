use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlanKey {
    #[default]
    Free,
    ProMonthly,
    ProAnnual,
    TeamMonthly,
    TeamAnnual,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntitlementStatus {
    Ok,
    OverLimit,
    PastDue,
    Stopped,
}
