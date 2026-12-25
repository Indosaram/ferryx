#!/usr/bin/env bun
// Mutation check for the browser models (runner: spec-mutants.mjs).
//
//   bun specs/tests/browser-mutants.mjs

import { checkMutants } from "./spec-mutants.mjs";

// name -> [the property that must report it, text to replace, replacement, options]
checkMutants("BrowserAgentAuthority", {
  expired_lease_not_dropped: [
    "ExpiredLeaseNeverBlocksClaim",
    "IF leaseOwner[tb] # None /\\ now >= leaseExpires[tb] THEN None ELSE leaseOwner[tb]",
    "leaseOwner[tb]",
  ],
});

checkMutants("BrowserImportStaging", {
  partial_file_ingested: [
    "NoPartialEverIngested",
    "Reads(suffix) == suffix = \".jsonl\"",
    "Reads(suffix) == TRUE",
  ],
});

checkMutants("BrowserTabManager", {
  replaced_page_address_accepted: [
    "SupersededNeverOverwritesUrl",
    "DropsAddress(url) == url = supersededUrl",
    "DropsAddress(url) == FALSE",
  ],
});

checkMutants("BrowserCefIpcOsr", {
  other_generation_frame_accepted: [
    "FramesOnlyFromCurrentBuffer",
    "IF surfaceGen # 0 /\\ g = surfaceGen THEN",
    "IF surfaceGen # 0 THEN",
  ],
  new_buffer_restarts_sequence: [
    "OsrSequenceMonotonic",
    "UNCHANGED <<inOpening, queuedNav, inTabs, frameSeq, presentedGen>>",
    "frameSeq' = 0\n    /\\ UNCHANGED <<inOpening, queuedNav, inTabs, presentedGen>>",
  ],
});

checkMutants("BrowserAgentPipe", {
  replaced_presence_left_open: [
    "AtMostOnePresence",
    "(presences \\ {presenceCtrl}) \\cup {c}",
    "presences \\cup {c}",
  ],
});

checkMutants("BrowserDriverLease", {
  rejected_claim_keeps_admission: [
    "SettledLeasesMatch",
    "roll back admission even if wasRenewal\n               /\\ IF admStillActive THEN",
    "roll back admission even if wasRenewal\n               /\\ IF FALSE THEN",
  ],
  stale_renewal_keeps_admission: [
    "ClaimSettlesBothBrokers",
    "IF e < svcEpochCounter THEN\n               /\\ IF admStillActive THEN",
    "IF e < svcEpochCounter THEN\n               /\\ IF FALSE THEN",
  ],
  granted_after_admission_expired: [
    "ClaimSettlesBothBrokers",
    "ELSE IF admStillActive THEN",
    "ELSE IF TRUE THEN",
  ],
});
