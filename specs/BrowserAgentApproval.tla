---- MODULE BrowserAgentApproval ----
(*
 * Ferryx Browser Agent Approval & One-Shot Capability formal model.
 * Mirrors src-tauri/src/browser/agent/authority.rs (post-#74/#77):
 *   - request_origin_grant / request_capability require ControllerStanding::Active
 *   - resolve enforces ControllerStanding::Active and denies without granting if revoked
 *   - revoke clears grants/one_shot and denies open approvals
 *)
EXTENDS Naturals

VARIABLES
    ctrlStanding,    \* "Active" | "Revoked"
    approvalState,   \* "None" | "Open" | "Approved" | "Denied"
    hasGrant,        \* BOOLEAN
    oneShotCount,    \* 0..1 (currently available unconsumed one-shot token)
    oneShotIssued,   \* 0..2 (total one-shot tokens granted across approvals)
    oneShotUsed      \* 0..2 (total one-shot tokens consumed)

vars == <<ctrlStanding, approvalState, hasGrant, oneShotCount, oneShotIssued, oneShotUsed>>

Init ==
    /\ ctrlStanding = "Active"
    /\ approvalState = "None"
    /\ hasGrant = FALSE
    /\ oneShotCount = 0
    /\ oneShotIssued = 0
    /\ oneShotUsed = 0

\* request_origin_grant / request_capability requires Active standing
RequestOriginGrant ==
    /\ ctrlStanding = "Active"
    /\ approvalState = "None"
    /\ oneShotIssued < 2
    /\ approvalState' = "Open"
    /\ UNCHANGED <<ctrlStanding, hasGrant, oneShotCount, oneShotIssued, oneShotUsed>>

\* resolve enforces Active standing (defense-in-depth: settles as Denied if revoked)
ResolveApprove ==
    /\ approvalState = "Open"
    /\ IF ctrlStanding = "Active" THEN
           /\ approvalState' = "Approved"
           /\ hasGrant' = TRUE
           /\ IF oneShotCount = 0 THEN
                  /\ oneShotCount' = 1
                  /\ oneShotIssued' = oneShotIssued + 1
              ELSE
                  UNCHANGED <<oneShotCount, oneShotIssued>>
       ELSE
           /\ approvalState' = "Denied"
           /\ UNCHANGED <<hasGrant, oneShotCount, oneShotIssued>>
    /\ UNCHANGED <<ctrlStanding, oneShotUsed>>

Revoke ==
    /\ ctrlStanding = "Active"
    /\ ctrlStanding' = "Revoked"
    /\ hasGrant' = FALSE
    /\ oneShotCount' = 0
    /\ approvalState' = IF approvalState = "Open" THEN "Denied" ELSE approvalState
    /\ UNCHANGED <<oneShotIssued, oneShotUsed>>

ForgetApproval ==
    /\ approvalState \in {"Approved", "Denied"}
    /\ approvalState' = "None"
    /\ UNCHANGED <<ctrlStanding, hasGrant, oneShotCount, oneShotIssued, oneShotUsed>>

ConsumeOneShot ==
    /\ ctrlStanding = "Active"
    /\ oneShotCount = 1
    /\ oneShotCount' = 0
    /\ oneShotUsed' = oneShotUsed + 1
    /\ UNCHANGED <<ctrlStanding, approvalState, hasGrant, oneShotIssued>>

Stutter == UNCHANGED vars

Next ==
    \/ RequestOriginGrant
    \/ ResolveApprove
    \/ Revoke
    \/ ForgetApproval
    \/ ConsumeOneShot
    \/ Stutter

Spec == Init /\ [][Next]_vars

\* ---- Safety Invariants ----
OneShotAtMostOnce == (oneShotUsed <= oneShotIssued) /\ (oneShotCount <= 1)
NoGrantForRevokedController == (ctrlStanding = "Revoked") => (~hasGrant /\ oneShotCount = 0)
====
