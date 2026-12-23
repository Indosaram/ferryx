---- MODULE BrowserCdpBridge ----
(*
 * Ferryx WebView2 Trusted-Bridge CDP setup state machine.
 * Mirrors crates/ferryx-browser/src/browser/bridge/cdp_order.rs (CdpBridgeLifecycle).
 *)
EXTENDS Naturals

VARIABLES
    stage,            \* "Setup" | "Probing" | "RegisteringBroker" | "Isolated" | "Downgraded"
    brokerScriptId,   \* "None" | "id1"
    probeRetried,     \* BOOLEAN
    probeEverPassed,  \* Ghost variable: did ProbePassed ever occur?
    brokerLiveInDom,  \* Ghost variable: is broker script currently registered in CDP?
    lateRegPending    \* Ghost variable: was RegisterBroker sent and not yet completed?

vars == <<stage, brokerScriptId, probeRetried, probeEverPassed, brokerLiveInDom, lateRegPending>>

TypeOK ==
    /\ stage \in {"Setup", "Probing", "RegisteringBroker", "Isolated", "Downgraded"}
    /\ brokerScriptId \in {"None", "id1"}
    /\ probeRetried \in BOOLEAN
    /\ probeEverPassed \in BOOLEAN
    /\ brokerLiveInDom \in BOOLEAN
    /\ lateRegPending \in BOOLEAN

Init ==
    /\ stage = "Setup"
    /\ brokerScriptId = "None"
    /\ probeRetried = FALSE
    /\ probeEverPassed = FALSE
    /\ brokerLiveInDom = FALSE
    /\ lateRegPending = FALSE

SetupSucceeded ==
    /\ stage = "Setup"
    /\ stage' = "Probing"
    /\ probeRetried' = FALSE
    /\ UNCHANGED <<brokerScriptId, probeEverPassed, brokerLiveInDom, lateRegPending>>

ProbePassed ==
    /\ stage = "Probing"
    /\ stage' = "RegisteringBroker"
    /\ probeEverPassed' = TRUE
    /\ lateRegPending' = TRUE
    /\ UNCHANGED <<brokerScriptId, probeRetried, brokerLiveInDom>>

ProbeErrored ==
    /\ stage \in {"Probing", "Isolated"}
    /\ IF ~probeRetried THEN
           /\ probeRetried' = TRUE
           /\ UNCHANGED <<stage, brokerScriptId, probeEverPassed, brokerLiveInDom, lateRegPending>>
       ELSE
           /\ stage' = "Downgraded"
           /\ brokerScriptId' = "None"
           /\ brokerLiveInDom' = FALSE
           /\ UNCHANGED <<probeRetried, probeEverPassed, lateRegPending>>

BrokerRegistered ==
    /\ lateRegPending
    /\ lateRegPending' = FALSE
    /\ IF stage = "RegisteringBroker" THEN
           /\ stage' = "Isolated"
           /\ brokerScriptId' = "id1"
           /\ brokerLiveInDom' = TRUE
           /\ UNCHANGED <<probeRetried, probeEverPassed>>
       ELSE IF stage = "Downgraded" THEN
           /\ brokerLiveInDom' = FALSE
           /\ UNCHANGED <<stage, brokerScriptId, probeRetried, probeEverPassed>>
       ELSE
           UNCHANGED <<stage, brokerScriptId, probeRetried, probeEverPassed, brokerLiveInDom>>

MainWorldCreated ==
    /\ stage = "Isolated"
    /\ probeRetried' = FALSE
    /\ UNCHANGED <<stage, brokerScriptId, probeEverPassed, brokerLiveInDom, lateRegPending>>

Failed ==
    /\ stage # "Downgraded"
    /\ stage' = "Downgraded"
    /\ brokerScriptId' = "None"
    /\ brokerLiveInDom' = FALSE
    /\ UNCHANGED <<probeRetried, probeEverPassed, lateRegPending>>

Stutter == UNCHANGED vars

Next ==
    \/ SetupSucceeded
    \/ ProbePassed
    \/ ProbeErrored
    \/ BrokerRegistered
    \/ MainWorldCreated
    \/ Failed
    \/ Stutter

Spec == Init /\ [][Next]_vars

\* ---- Safety Invariants ----
IsolatedRequiresProbePassed ==
    (stage = "Isolated") => probeEverPassed

NoLiveBrokerWhenDowngraded ==
    (stage = "Downgraded" /\ ~lateRegPending) => ~brokerLiveInDom

DowngradedIsSticky ==
    [][(stage = "Downgraded") => (stage' = "Downgraded")]_vars
====
