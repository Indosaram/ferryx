---- MODULE BrowserVaultGrants ----
(*
 * Ferryx Browser Vault CredentialGrants & Fill Generation Fence formal model.
 * Mirrors crates/ferryx-browser/src/browser/vault/grants.rs and agent_fill.rs.
 *)
EXTENDS Naturals

CONSTANTS
    Origins,  \* e.g. {"o1", "o2"}
    MaxGen    \* e.g. 2

None == "None"

VARIABLES
    tokenActive,
    tokenOrigin,
    tokenExpired,
    tokenUsedCount,
    generation,
    fillStage,
    fillCapturedGen,
    fillOrigin,
    revokedSinceCap,
    revokeMidway

vars == <<tokenActive, tokenOrigin, tokenExpired, tokenUsedCount, generation,
          fillStage, fillCapturedGen, fillOrigin, revokedSinceCap, revokeMidway>>

Init ==
    /\ tokenActive = FALSE
    /\ tokenOrigin = None
    /\ tokenExpired = FALSE
    /\ tokenUsedCount = 0
    /\ generation = 0
    /\ fillStage = "Idle"
    /\ fillCapturedGen = 0
    /\ fillOrigin = None
    /\ revokedSinceCap = FALSE
    /\ revokeMidway = FALSE

Issue(o) ==
    /\ o \in Origins
    /\ ~tokenActive
    /\ tokenUsedCount = 0
    /\ tokenActive' = TRUE
    /\ tokenOrigin' = o
    /\ tokenExpired' = FALSE
    /\ UNCHANGED <<tokenUsedCount, generation, fillStage, fillCapturedGen, fillOrigin, revokedSinceCap, revokeMidway>>

ExpireToken ==
    /\ tokenActive
    /\ ~tokenExpired
    /\ tokenExpired' = TRUE
    /\ UNCHANGED <<tokenActive, tokenOrigin, tokenUsedCount, generation, fillStage, fillCapturedGen, fillOrigin, revokedSinceCap, revokeMidway>>

FillCaptureGen(o) ==
    /\ o \in Origins
    /\ fillStage = "Idle"
    /\ fillStage' = "CapturedGen"
    /\ fillCapturedGen' = generation
    /\ fillOrigin' = o
    /\ revokedSinceCap' = FALSE
    /\ UNCHANGED <<tokenActive, tokenOrigin, tokenExpired, tokenUsedCount, generation, revokeMidway>>

FillConsumeToken ==
    /\ fillStage = "CapturedGen"
    /\ tokenActive
    /\ tokenActive' = FALSE
    /\ IF tokenOrigin = fillOrigin /\ ~tokenExpired THEN
           /\ tokenUsedCount' = tokenUsedCount + 1
           /\ fillStage' = "ConsumedToken"
       ELSE
           /\ fillStage' = "Idle"
           /\ UNCHANGED tokenUsedCount
    /\ UNCHANGED <<tokenOrigin, tokenExpired, generation, fillCapturedGen, fillOrigin, revokedSinceCap, revokeMidway>>

FillCommit ==
    /\ fillStage = "ConsumedToken"
    /\ IF generation = fillCapturedGen THEN
           fillStage' = "Committed"
       ELSE
           fillStage' = "Idle"
    /\ UNCHANGED <<tokenActive, tokenOrigin, tokenExpired, tokenUsedCount, generation, fillCapturedGen, fillOrigin, revokedSinceCap, revokeMidway>>

RevokeStep1Clear ==
    /\ ~revokeMidway
    /\ generation < MaxGen
    /\ tokenActive' = FALSE
    /\ revokeMidway' = TRUE
    /\ UNCHANGED <<tokenOrigin, tokenExpired, tokenUsedCount, generation, fillStage, fillCapturedGen, fillOrigin, revokedSinceCap>>

RevokeStep2Bump ==
    /\ revokeMidway
    /\ generation' = generation + 1
    /\ revokeMidway' = FALSE
    /\ revokedSinceCap' = IF fillStage \in {"CapturedGen", "ConsumedToken"} THEN TRUE ELSE revokedSinceCap
    /\ UNCHANGED <<tokenActive, tokenOrigin, tokenExpired, tokenUsedCount, fillStage, fillCapturedGen, fillOrigin>>

Stutter == UNCHANGED vars

Next ==
    \/ \E o \in Origins : Issue(o)
    \/ ExpireToken
    \/ \E o \in Origins : FillCaptureGen(o)
    \/ FillConsumeToken
    \/ FillCommit
    \/ RevokeStep1Clear
    \/ RevokeStep2Bump
    \/ Stutter

Spec == Init /\ [][Next]_vars

\* ---- Safety Invariants ----
SingleUseToken == tokenUsedCount <= 1
ExactOriginOnly == (fillStage = "Committed") => (fillOrigin = tokenOrigin)
NoCommitAfterCompletedRevoke == (fillStage = "Committed") => (~revokedSinceCap)
====
