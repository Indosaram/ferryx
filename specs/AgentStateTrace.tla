---- MODULE AgentStateTrace ----
(*
 * Trace validation for AgentState against NDJSON traces recorded through the production rules:
 *   - crates/ferryx-core/tests/trace_export_protocols.rs (trace_export_agent_state): the kernel
 *     the daemon calls, resolve_agent_state + AgentStateEffect::apply, plus
 *     sanitize_activity_state.
 *   - src-tauri/src/daemon/agent_state.rs (trace_export_agent_state_hub): the daemon's
 *     AgentStateHub publication methods.
 *   - src-tauri/src/daemon/server.rs (trace_export_agent_state_ingress): agent reports through
 *     resolve_agent_state_report and the ingress, mixed with the daemon's releases.
 *
 * Every recorded step must be admissible, leave exactly the activity AgentState!Resolve
 * computes, and (unless the recorder wrote "*") report the same effect. The model's invariants
 * and action properties are checked over the recorded states as well.
 *)
EXTENDS Naturals, Sequences, Json, IOUtils, TLC

Trace == ndJsonDeserialize(IOEnv.TRACE_PATH)

VARIABLES
    pc,
    st,
    last,
    violation

\* `st` and `last` carry AgentState's names, so the instance reads this module's variables.
AS == INSTANCE AgentState

vars == <<pc, st, last, violation>>

Frame(e) ==
    [present |-> TRUE, origin |-> e.f_origin, word |-> e.f_word, outcome |-> e.f_outcome, kind |-> e.f_kind]

InputOf(e) ==
    AS!Input(e.event, Frame(e), e.snapshot, e.unchanged, e.report, e.rkind,
             e.sighted, e.other, e.replaced, e.live)

After(e) ==
    [present |-> e.present, origin |-> e.origin, word |-> e.word, outcome |-> e.outcome, kind |-> e.kind]

Sanitized(e) ==
    /\ e.presented \in AS!Presented \cup {"none"}
    /\ (e.raw \in AS!CanonicalRaw) => (e.presented = AS!Sanitize(e.raw))

Init ==
    /\ pc = 1
    /\ st = AS!Absent
    /\ last = AS!NoLast
    /\ violation = FALSE

ApplyEvent(e) ==
    /\ e.step = pc
    /\ pc' = pc + 1
    /\ IF e.event = "sanitize"
       THEN /\ UNCHANGED <<st, last>>
            /\ violation' = (violation \/ ~Sanitized(e))
       ELSE LET inp == InputOf(e)
                r == AS!Resolve(st, inp)
                mismatch == \/ ~AS!Admissible(st, inp)
                            \/ After(e) # r.next
                            \/ (e.effect # "*" /\ e.effect # r.effect)
            IN /\ st' = After(e)
               /\ last' = [input |-> inp, effect |-> r.effect]
               /\ violation' = (violation \/ mismatch)

Next ==
    IF pc <= Len(Trace) THEN
        ApplyEvent(Trace[pc])
    ELSE
        UNCHANGED vars

Spec == Init /\ [][Next]_vars

NoViolation == ~violation
StateWellFormed == AS!StateWellFormed
AbsentIsBlank == AS!AbsentIsBlank

ProtocolNeverOverridesAgent == AS!ProtocolNeverOverridesAgent
NoClobberAuthoritative == AS!NoClobberAuthoritative
NoRunningWithoutReport == AS!NoRunningWithoutReport
DiscoveryNamesOnly == AS!DiscoveryNamesOnly
OutcomeOnlyWhenReported == AS!OutcomeOnlyWhenReported

====
