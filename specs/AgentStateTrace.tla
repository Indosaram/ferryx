---- MODULE AgentStateTrace ----
(*
 * Trace-validation harness for AgentState against NDJSON execution traces
 * emitted by crates/ferryx-core/tests/trace_export_protocols.rs.
 *)
EXTENDS Naturals, Integers, Sequences, Json, IOUtils, TLC

Trace == ndJsonDeserialize(IOEnv.TRACE_PATH)

VARIABLES
    pc,
    origin,
    running,
    clobberViolation,
    falseRunningViolation

vars == <<pc, origin, running, clobberViolation, falseRunningViolation>>

Init ==
    /\ pc = 1
    /\ origin = "None"
    /\ running = FALSE
    /\ clobberViolation = FALSE
    /\ falseRunningViolation = FALSE

ApplyEvent(e) ==
    /\ e.step = pc
    /\ pc' = pc + 1
    /\ CASE e.event = "agent_report" ->
            /\ e.decision = "accept"
            /\ e.origin = "Agent"
            /\ e.running = TRUE
            /\ origin' = "Agent"
            /\ running' = TRUE
            /\ UNCHANGED <<clobberViolation, falseRunningViolation>>
       [] e.event = "manual_reset" ->
            /\ e.decision = "accept"
            /\ e.origin = "ManualReset"
            /\ e.running = FALSE
            /\ origin' = "ManualReset"
            /\ running' = FALSE
            /\ UNCHANGED <<clobberViolation, falseRunningViolation>>
       [] e.event = "process_released" ->
            /\ e.decision = "accept"
            /\ e.origin = "ProcessReleased"
            /\ origin' = "ProcessReleased"
            /\ running' = e.running
            /\ falseRunningViolation' = (falseRunningViolation \/ e.running)
            /\ UNCHANGED <<clobberViolation>>
       [] e.event = "process_observed" ->
            LET shouldAccept == (origin = "ProcessReleased")
                expectedDecision == IF shouldAccept THEN "accept" ELSE "ignore"
                expectedOrigin == IF shouldAccept THEN "ProcessObserved" ELSE origin
                expectedRunning == IF shouldAccept THEN TRUE ELSE running
                mismatch == (e.decision # expectedDecision
                             \/ e.origin # expectedOrigin
                             \/ e.running # expectedRunning)
            IN
            /\ origin' = e.origin
            /\ running' = e.running
            /\ clobberViolation' = (clobberViolation \/ mismatch)
            /\ UNCHANGED <<falseRunningViolation>>
       [] e.event = "legacy_baseline" ->
            LET shouldAccept == (origin = "None")
                expectedDecision == IF shouldAccept THEN "accept" ELSE "ignore"
                expectedOrigin == IF shouldAccept THEN e.origin ELSE origin
                expectedRunning == IF shouldAccept
                                   THEN (e.origin \in {"Agent", "ProcessObserved"})
                                   ELSE running
                mismatch == (e.decision # expectedDecision
                             \/ e.origin # expectedOrigin
                             \/ e.running # expectedRunning)
            IN
            /\ origin' = e.origin
            /\ running' = e.running
            /\ clobberViolation' = (clobberViolation \/ mismatch)
            /\ UNCHANGED <<falseRunningViolation>>

Next ==
    IF pc <= Len(Trace) THEN
        ApplyEvent(Trace[pc])
    ELSE
        UNCHANGED vars

Spec == Init /\ [][Next]_vars

NoClobberAuthoritative == ~clobberViolation
NoFalseRunningAfterRelease == (origin = "ProcessReleased") => ~running
NoFalseRunningViolation == ~falseRunningViolation

====
