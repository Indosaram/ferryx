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
