#!/usr/bin/env bun
// Mutation check for specs/BadgeConsistency.tla (runner: spec-mutants.mjs).
//
//   bun specs/tests/badge-consistency-mutants.mjs

import { checkMutants } from "./spec-mutants.mjs";

// name -> [the property that must report it, text to replace, replacement, options]
checkMutants("BadgeConsistency", {
  stale_needs_you_counted: [
    "ProjectionMatchesDefinition",
    "(group[s] = \"needsYou\" /\\ ~stale[s])",
    "group[s] = \"needsYou\"",
  ],
  applies_not_queued: [
    "OneApplyAtATime",
    "BeginApply ==\n    /\\ inFlight = {}\n",
    "BeginApply ==\n",
  ],
  arrival_order_wins: [
    "BadgeSettles",
    "IF alive[m.w] /\\ Newer(m)",
    "IF alive[m.w]",
  ],
  seq_compared_across_pages: [
    "BadgeSettles",
    "Newer(m) == \\/ m.page > latest[m.w].page\n            \\/ m.page = latest[m.w].page /\\ m.seq > latest[m.w].seq",
    "Newer(m) == m.seq > latest[m.w].seq",
  ],
  no_primary_fallback: [
    "FallbackOrder",
    "ELSE IF Has(l, Primary) THEN Primary\n    ELSE",
    "ELSE",
  ],
  closed_window_write_accepted: [
    "ClosedNeverCounted",
    "IF alive[m.w] /\\ Newer(m)",
    "IF Newer(m)",
  ],
  no_heir_on_close: [
    "CloseFallsBackToLastFocused",
    "h == IF led THEN Last(past) ELSE heir",
    "h == NoWindow",
  ],
  blurred_last_focused_leads_on_close: [
    "CloseKeepsOtherLeader",
    "led == Leader(focused, heir) = w",
    "led == Leader(focused, heir) = w \\/ Last(history) = w",
  ],
  focus_keeps_heir: [
    "HeirOnlyAfterLeaderClosed",
    "Retarget(latest, w, NoWindow, Append",
    "Retarget(latest, w, heir, Append",
  ],
  no_history_fallback: [
    "LastFocusedShowsLast",
    "    ELSE IF counted # <<>> THEN Last(counted)\n",
    "",
  ],
  close_keeps_count: [
    "ClosedNeverCounted",
    "[latest EXCEPT ![w].count = NoCount]",
    "latest",
  ],
  failed_apply_counts_as_applied: [
    "NoFalseApplied",
    "FailApply ==\n    /\\ \\E a \\in inFlight : inFlight' = inFlight \\ {a}\n    /\\ UNCHANGED <<pageVars, net, selectVars, due, synced",
    "FailApply ==\n    /\\ \\E a \\in inFlight : inFlight' = inFlight \\ {a}\n    /\\ UNCHANGED <<pageVars, net, selectVars, due>>\n    /\\ synced' = TRUE\n    /\\ UNCHANGED <<pageVars",
  ],
  retry_on_change_only: [
    "EventRetriesFailure",
    "due' = (due \\/ ~current)",
    "due' = (due \\/ changed)",
  ],
  last_arrival_wins: [
    "BadgeSettles",
    "[latest EXCEPT ![m.w] = [page |-> m.page, seq |-> m.seq, count |-> m.count]]",
    "[w \\in Windows |-> IF Has(latest, w) \\/ w = m.w THEN [page |-> m.page, seq |-> m.seq, count |-> m.count] ELSE latest[w]]",
  ],
  badge_out_of_range: [
    "TypeOK",
    "badge' = a.count\n",
    "badge' = a.count + 5\n",
  ],
  closed_decision_counted: [
    "ProjectionMatchesDefinition",
    "decision[s] /\\ ~closed[s] /\\ ~stale",
    "decision[s] /\\ ~stale",
  ],
  blur_keeps_leader: [
    "FallbackOrder",
    "    /\\ Retarget(latest, NoWindow, heir, history)\n    /\\ UNCHANGED <<pageVars, net, successor>>",
    "    /\\ focused' = NoWindow\n    /\\ UNCHANGED <<pageVars, net, successor, latest, history, heir, wanted, applyVars>>",
  ],
  closed_session_counted_at_zero: [
    "ZeroWhenAllSeenOrClosed",
    "FleetRow(s) == ~closed[s] /\\ ",
    "FleetRow(s) == ",
    // ProjectionMatchesDefinition fails first under the full cfg.
    { alone: true },
  ],
  closed_session_residual: [
    "ClosedNoResidual",
    "FleetRow(s) == ~closed[s] /\\ ",
    "FleetRow(s) == ",
    // ProjectionMatchesDefinition fails first under the full cfg.
    { alone: true },
  ],
});
