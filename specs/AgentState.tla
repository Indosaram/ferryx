---- MODULE AgentState ----
(*
 * Ferryx formal model for AgentState producer-origin precedence.
 *
 * Mirrors crates/ferryx-core/src/protocol_kernels.rs:
 *   - AgentStateOrigin: Agent, ProcessReleased, ProcessObserved, ManualReset
 *   - AgentStateMachine / apply_agent_state_transition
 *   - resolve_agent_state_origin_transition
 *   - resolve_legacy_baseline_transition
 *
 * Guarantees:
 *   1. ProcessObserved (observe_foreground_agent) never overwrites authoritative
 *      Agent or ManualReset state (and is ignored when no state exists).
 *   2. A ProcessReleased session cannot falsely flip back to running without
 *      an observation (ProcessObserved) or authoritative Agent report.
 *   3. `running` always matches the authoritative producer origin.
 *)
EXTENDS Naturals

Origins == {"None", "Agent", "ProcessReleased", "ProcessObserved", "ManualReset"}

VARIABLES
    origin,    \* \in Origins
    running    \* BOOLEAN

vars == <<origin, running>>

TypeOK ==
    /\ origin \in Origins
    /\ running \in BOOLEAN

Init ==
    /\ origin = "None"
    /\ running = FALSE

\* Authoritative self-report from the agent extension
ReportAgent ==
    /\ origin' = "Agent"
    /\ running' = TRUE

\* User manually resets the session's activity
ManualReset ==
    /\ origin' = "ManualReset"
    /\ running' = FALSE

\* Daemon observes the agent process exit the PTY
ProcessReleased ==
    /\ origin' = "ProcessReleased"
    /\ running' = FALSE

\* Daemon observes an agent process running in the PTY again.
\* Accepted ONLY when previous origin is ProcessReleased; otherwise ignored.
ProcessObserved ==
    IF origin = "ProcessReleased" THEN
        /\ origin' = "ProcessObserved"
        /\ running' = TRUE
    ELSE
        /\ UNCHANGED vars

\* Legacy baseline frame accepted only when no state exists yet.
LegacyBaseline(incoming) ==
    /\ incoming \in {"Agent", "ProcessReleased", "ManualReset"}
    /\ IF origin = "None" THEN
           /\ origin' = incoming
           /\ running' = (incoming = "Agent")
       ELSE
           /\ UNCHANGED vars

Stutter == UNCHANGED vars

Next ==
    \/ ReportAgent
    \/ ManualReset
    \/ ProcessReleased
    \/ ProcessObserved
    \/ \E inc \in {"Agent", "ProcessReleased", "ManualReset"} : LegacyBaseline(inc)
    \/ Stutter

Spec == Init /\ [][Next]_vars

\* ---- Safety invariants ----

NoFalseRunningAfterRelease ==
    (origin = "ProcessReleased") => ~running

RunningMatchesOrigin ==
    running <=> (origin \in {"Agent", "ProcessObserved"})

\* ---- Action properties ----

NoClobberAuthoritative ==
    [][(origin \in {"None", "Agent", "ManualReset"} /\ origin' = "ProcessObserved") => FALSE]_vars

NoFalseRunningOnRelease ==
    [][(origin' = "ProcessReleased") => ~running']_vars

====
