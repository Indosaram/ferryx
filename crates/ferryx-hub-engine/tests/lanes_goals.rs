#![allow(dead_code, unused_imports)]

mod common;

#[path = "lanes_goals/actions_contract_tests.rs"]
mod actions_contract_tests;
#[path = "lanes_goals/dispatch_goal_tests.rs"]
mod dispatch_goal_tests;
#[path = "lanes_goals/dispatch_regressions.rs"]
mod dispatch_regressions;
#[path = "lanes_goals/goals_assess_tests.rs"]
mod goals_assess_tests;
#[path = "lanes_goals/goals_contract_tests.rs"]
mod goals_contract_tests;
#[path = "lanes_goals/goals_converge_tests.rs"]
mod goals_converge_tests;
#[path = "lanes_goals/goals_turns_tests.rs"]
mod goals_turns_tests;
#[path = "lanes_goals/goals_types_tests.rs"]
mod goals_types_tests;
#[path = "lanes_goals/lanes_ask_tests.rs"]
mod lanes_ask_tests;
#[path = "lanes_goals/lanes_checks_tests.rs"]
mod lanes_checks_tests;
#[path = "lanes_goals/lanes_oversight_tests.rs"]
mod lanes_oversight_tests;
#[path = "lanes_goals/lanes_pause_tests.rs"]
mod lanes_pause_tests;
#[path = "lanes_goals/lanes_posts_tests.rs"]
mod lanes_posts_tests;
#[path = "lanes_goals/lanes_pull_request_tests.rs"]
mod lanes_pull_request_tests;
#[path = "lanes_goals/lanes_reconcile_tests.rs"]
mod lanes_reconcile_tests;
#[path = "lanes_goals/lanes_runner_tests.rs"]
mod lanes_runner_tests;
#[path = "lanes_goals/lanes_settle_worktree_tests.rs"]
mod lanes_settle_worktree_tests;
#[path = "lanes_goals/lanes_signals_tests.rs"]
mod lanes_signals_tests;
#[path = "lanes_goals/lanes_state_tests.rs"]
mod lanes_state_tests;
#[path = "lanes_goals/lanes_supervised_tests.rs"]
mod lanes_supervised_tests;
#[path = "lanes_goals/lanes_threads_tests.rs"]
mod lanes_threads_tests;
#[path = "lanes_goals/lanes_view_tests.rs"]
mod lanes_view_tests;
#[path = "lanes_goals/lanes_worktree_tests.rs"]
mod lanes_worktree_tests;
#[path = "lanes_goals/lead_tests.rs"]
mod lead_tests;
#[path = "lanes_goals/owner_replies_goal_tests.rs"]
mod owner_replies_goal_tests;
#[path = "lanes_goals/sessions_external_tests.rs"]
mod sessions_external_tests;
#[path = "lanes_goals/settle_driver_tests.rs"]
mod settle_driver_tests;
#[path = "lanes_goals/settle_tests.rs"]
mod settle_tests;
#[path = "lanes_goals/worktree_tests.rs"]
mod worktree_tests;
