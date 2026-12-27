#[path = "../support/mod.rs"]
#[allow(dead_code)]
mod support;

#[cfg(unix)]
mod ssh_survival_tests;

mod predecessor_retire_tests;
mod retained_recovery_tests;
mod control_wire_tests;
mod handover_transaction_tests;

#[cfg(unix)]
mod handover_accounting_tests;

#[cfg(unix)]
mod keeper_adopt_tests;

#[cfg(unix)]
mod handover_socket_tests;
