#!/usr/bin/env bun
// Mutation check for specs/RemoteDeviceGrant.tla: each mutant weakens the model so one
// per-device-grant invariant can be broken, and `run-tlc --spec` must reject it with the named
// property. A mutant that survives, or is caught by a different name, fails the check.
//
//   bun specs/tests/remote-device-grant-mutants.mjs

import { checkMutants } from "./spec-mutants.mjs";

// name -> [the property that must report it, text to replace, replacement]
const MUTANTS = {
  // Attach no longer requires the selection to lie in the grant: a device with no grant
  // can attach, which NoUngrantedAttach forbids.
  M1_attach_without_grant: [
    "NoUngrantedAttach",
    `    /\\ SelInGrant(d, sel)
    /\\ attached' = [attached EXCEPT ![d] = TRUE]`,
    `    /\\ attached' = [attached EXCEPT ![d] = TRUE]`,
  ],
  // Input no longer re-checks the grant: input on an attach whose grant was revoked is
  // admitted, which NoInputAfterRevoke forbids.
  M2_input_after_revoke: [
    "NoInputAfterRevoke",
    `Input(d) ==
    /\\ attached[d]
    /\\ SelInGrant(d, [ws |-> selWs[d], session |-> selSess[d]])
    /\\ UNCHANGED vars`,
    `Input(d) ==
    /\\ attached[d]
    /\\ UNCHANGED vars`,
  ],
  // The selection may move outside the device's grant: one device's selection escapes
  // its own grant, which DeviceIsolation forbids.
  M3_selection_escapes_grant: [
    "DeviceIsolation",
    `Select(d, sel) ==
    /\\ attached[d]
    /\\ SelInGrant(d, sel)`,
    `Select(d, sel) ==
    /\\ attached[d]`,
  ],
};

checkMutants("RemoteDeviceGrant", MUTANTS);
