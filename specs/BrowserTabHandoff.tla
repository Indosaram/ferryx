---- MODULE BrowserTabHandoff ----
(*
 * Ferryx Browser Adoption Ack + Sign-In Handoff + WebView Readiness model.
 * Mirrors:
 *   - src-tauri/src/browser/adoption.rs
 *   - crates/ferryx-browser/src/browser/sign_in_handoff.rs
 *   - crates/ferryx-browser/src/browser/webview_ready.rs
 *)
EXTENDS Naturals

VARIABLES
    waiterPresent,
    cliOutcome,
    guiDelivered,
    handoffTracked,
    seenIdp,
    completedCount

vars == <<waiterPresent, cliOutcome, guiDelivered, handoffTracked, seenIdp, completedCount>>

Init ==
    /\ waiterPresent = TRUE
    /\ cliOutcome = "Pending"
    /\ guiDelivered = FALSE
    /\ handoffTracked = TRUE
    /\ seenIdp = FALSE
    /\ completedCount = 0

GuiResolve ==
    /\ waiterPresent
    /\ waiterPresent' = FALSE
    /\ guiDelivered' = TRUE
    /\ cliOutcome' = IF cliOutcome = "Pending" THEN "Adopted" ELSE cliOutcome
    /\ UNCHANGED <<handoffTracked, seenIdp, completedCount>>

CliTimeout ==
    /\ cliOutcome = "Pending"
    /\ waiterPresent' = FALSE
    /\ cliOutcome' = "NoGuiAck"
    /\ UNCHANGED <<guiDelivered, handoffTracked, seenIdp, completedCount>>

NavToIdp ==
    /\ handoffTracked
    /\ seenIdp' = TRUE
    /\ UNCHANGED <<waiterPresent, cliOutcome, guiDelivered, handoffTracked, completedCount>>

NavToTarget ==
    /\ handoffTracked
    /\ IF seenIdp THEN
           /\ handoffTracked' = FALSE
           /\ completedCount' = completedCount + 1
       ELSE
           UNCHANGED <<handoffTracked, completedCount>>
    /\ UNCHANGED <<waiterPresent, cliOutcome, guiDelivered, seenIdp>>

CloseHandoffTab ==
    /\ handoffTracked
    /\ handoffTracked' = FALSE
    /\ UNCHANGED <<waiterPresent, cliOutcome, guiDelivered, seenIdp, completedCount>>

Stutter == UNCHANGED vars

Next ==
    \/ GuiResolve
    \/ CliTimeout
    \/ NavToIdp
    \/ NavToTarget
    \/ CloseHandoffTab
    \/ Stutter

Spec == Init /\ [][Next]_vars

\* ---- Safety Invariants ----
NoLateAdoptionDelivery == (cliOutcome = "NoGuiAck") => (~guiDelivered)
HandoffAtMostOnce == completedCount <= 1
HandoffRequiresSeenIdp == (completedCount > 0) => seenIdp
====
