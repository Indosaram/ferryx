//! Supervisor storage tests. `schema` covers migration 0020 and the store's dedupe, revision,
//! transaction rollback and concurrency guarantees.
//! `admission` covers work admission and the initial dispatcher.
//! `receipts` covers causal worker receipts: accepted, started and settled per transport.
//! `wakes` covers dependency waits, the state-event cursor and batched goal wakes (0021).
//! `finish` covers merging, checking, reviewing and reporting a split goal.
//! `setup` covers installation set-up ([`super::provision_owner`]).
//! `bound_session` covers an owner-chosen existing pane bound at admission and the read-only
//! dispatch status reader.
//! `completion` covers verified completion from settled runs and owner precedence (todo 10).
//! `request` covers the shared request service behind every adapter (todo 13).
//! `recovery` crashes the hub at every effect boundary and restarts it (todo 12).
//! `memory` covers native owner memory: teach, forget, correct, provenance and learning (todo 15).
//! `cutover` covers the startup conversion from the legacy intake and legacy adoption (B2).
//! `transcript` covers the app conversation transcript (todo 7).
//! `auto_retry` covers the automatic retry of configuration launch failures (plan todo 4).
//! `lifecycle` covers migration 0067: `lanes.status` as the one lifecycle authority, the
//! atomic lane settlement of a terminal goal, and the repair of disagreeing rows.
//! `work_list` covers the panel's list of supervisor goals (plan todo 16).
//! `behaviour` runs the supervisor behaviour scenarios s01-s20 (plan todo 20).
//! `paired_lane` covers supervisor lanes on a paired host: launch, refusals and an unreachable host.
//! `assistant` runs the project assistant scenarios S1-S10 end to end (project assistant todo 11).
mod admission;
mod assistant;
mod auto_retry;
mod behaviour;
mod bound_session;
mod capacity;
mod completion;
mod cutover;
mod delivery;
mod fence;
mod finish;
mod lifecycle;
mod memory;
mod memory_import;
mod notices;
mod paired_lane;
mod pane_dispatch;
mod receipts;
mod recovery;
mod request;
mod schema;
mod setup;
mod store_sends;
mod transcript;
mod wakes;
mod watchdog;
mod work;
mod work_list;
