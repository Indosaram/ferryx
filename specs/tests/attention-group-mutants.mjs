#!/usr/bin/env bun
// Mutation check for specs/AttentionGroup.tla (runner: spec-mutants.mjs).
//
//   bun specs/tests/attention-group-mutants.mjs

import { checkMutants } from "./spec-mutants.mjs";

// name -> [the property that must report it, text to replace, replacement, options]
checkMutants("AttentionGroup", {
  remote_read_branch_removed: [
    "RemoteReadClearsLocalQuestion",
    "       \\/ (l.ep = 0 /\\ l.state = \"waiting\" /\\ covers)",
    "       \\/ FALSE",
    { alone: true },
  ],
  covers_ignored: [
    "OldReadKeepsNewQuestion",
    "       \\/ (l.ep = 0 /\\ l.state = \"waiting\" /\\ covers)",
    "       \\/ (l.ep = 0 /\\ l.state = \"waiting\")",
    { alone: true },
  ],
  read_time_crosses_clocks: [
    "OldReadKeepsNewQuestion",
    "Covers == env.host = \"local\" /\\ ",
    "Covers == ",
    { alone: true },
  ],
  old_read_marks_current: [
    "OldReadNeverMarksCurrent",
    "    /\\ truth' = IF snap.ep = truth.ep THEN ReadTruth(truth) ELSE truth\n",
    "    /\\ truth' = ReadTruth(truth)\n",
    { alone: true },
  ],
  older_stamp_accepted: [
    "NoStaleFrameAccepted",
    "Accepts(f) == f.stamp >= snap.stamp",
    "Accepts(f) == f.stamp >= 0",
    { alone: true },
  ],
  equal_stamp_rejected: [
    "StaleFollowsHost",
    "Accepts(f) == f.stamp >= snap.stamp",
    "Accepts(f) == f.stamp > snap.stamp",
    { alone: true },
  ],
  unseen_completion_never_unread: [
    "UnseenCompletionShowsUnread",
    "    IN  IF s.present /\\ s.group \\in {\"needsYou\", \"unread\"} THEN s.group\n",
    "    IN  IF s.present /\\ s.group \\in {\"needsYou\", \"unread\"}\n        THEN IF s.group = \"unread\" THEN \"seen\" ELSE s.group\n",
    { alone: true },
  ],
  supervisor_pings: [
    "SupervisorSnapshotNeverPings",
    "        ELSE IF s.present /\\ s.ownership = \"supervisor\" /\\ ~LiveLocal(l) THEN \"seen\"\n",
    "",
    { alone: true },
  ],
  lease_never_demotes: [
    "ExpiredLeaseNotWorking",
    "IF s.lease = \"expired\" /\\ s.group \\in {\"working\", \"needsYou\"}",
    "IF FALSE",
    { alone: true, also: [['leaseLive == s.lease # "expired"', "leaseLive == TRUE"]] },
  ],
  needs_you_leaves_with_lease: [
    "NeedsYouLeavesOnlyByResolution",
    "    ELSE IF ax.demand # \"none\"\n    THEN IF ax.read = \"unread\" THEN",
    "    ELSE IF ax.demand # \"none\"\n    THEN IF ax.read = \"unread\" /\\ ax.lease # \"expired\" THEN",
    { alone: true, also: [["read |-> t.read, ownership |-> t.ownership]", "read |-> t.read, ownership |-> t.ownership, lease |-> t.lease]"]] },
  ],
  deliver_unfair: [
    "NeedsYouEventuallyLeaves",
    " /\\ WF_vars(Deliver)",
    "",
    { alone: true },
  ],
  unread_before_working: [
    "RunningTurnIsWorking",
    "    ELSE IF ax.activity = \"working\" THEN \"working\"\n    ELSE IF ax.completion = \"reported\" /\\ ax.read = \"unread\" THEN \"unread\"\n",
    "    ELSE IF ax.completion = \"reported\" /\\ ax.read = \"unread\" THEN \"unread\"\n    ELSE IF ax.activity = \"working\" THEN \"working\"\n",
    { alone: true },
  ],
  triage_ignored: [
    "TriageHidesOnlyUnread",
    "ELSE IF GroupOf(ax) = \"unread\" /\\ (settled \\/ snoozed) THEN \"seen\"",
    "ELSE IF FALSE THEN \"seen\"",
    { alone: true },
  ],
  // Reachable only with three episodes: a demand on top of a completion nobody has seen.
  demand_hidden_by_unseen_completion: [
    "UnreadDemandNeedsYou",
    "    ELSE IF ax.demand # \"none\"\n",
    "    ELSE IF ax.demand # \"none\" /\\ ax.completion # \"reported\"\n",
    { alone: true, module: "AttentionGroupDemand" },
  ],
  expired_completion_drawn_seen: [
    "ExpiredLeaseKeepsUnseenCompletion",
    'THEN IF s.compl = "unseen" THEN "unread" ELSE "seen"',
    'THEN "seen"',
    { alone: true },
  ],
  no_evidence_ignores_read: [
    "NoEvidenceFollowsRead",
    ' \\/ (~hasLocal /\\ s.read))',
    ")",
    { alone: true },
  ],
  remote_read_covers_working_pane: [
    "LocalWorkBeatsOldSeen",
    '(l.ep = 0 /\\ l.state = "waiting" /\\ covers)',
    "(l.ep = 0 /\\ covers)",
    { alone: true },
  ],
  // Equivalent, not a gap: with a live pane this line is reached only when the row's group is
  // seen and a read covers the pane (a supervised row is working or seen, derive turns an expired
  // working into seen, and an uncovered seen row under a live pane returned one line earlier).
  // The next branch draws exactly that case seen too. TLC compares both judgments in every
  // reachable state.
  ...Object.fromEntries(["AttentionGroup", "AttentionGroupDemand"].map((module) => [
    `supervisor_seen_over_live_pane_${module}`,
    [
      null,
      's.ownership = "supervisor" /\\ ~LiveLocal(l) THEN "seen"',
      's.ownership = "supervisor" THEN "seen"',
      { equivalent: "ShownOf", module },
    ],
  ])),
});
