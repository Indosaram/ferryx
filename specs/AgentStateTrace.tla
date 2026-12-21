---- MODULE AgentStateTrace ----
(*
 * Trace validation for AgentState against NDJSON traces recorded through the production rules:
 *   - crates/ferryx-core/tests/trace_export_protocols.rs (trace_export_agent_state): the kernel
 *     the daemon calls, resolve_agent_state + AgentStateEffect::apply, plus
 *     sanitize_activity_state.
 *   - src-tauri/src/daemon/agent_state.rs (trace_export_agent_state_hub) and
 *     src-tauri/src/daemon/server.rs (trace_export_agent_state_ingress): the decisions the
 *     daemon's AgentStateHub itself made (its inputs, the effect it chose and the state it kept)
 *     while its publication methods and the agent-report ingress ran.
 *
 * Every step is checked against the model's step predicates as NAMED invariants, listed in
 * AgentStateTrace.cfg before the conformance check, so a trace that breaks a rule is reported
 * under that rule's name. TraceMatchesKernel then requires each step to be admissible and to
 * leave exactly the activity and effect AgentState!Resolve computes.
 *)
EXTENDS Naturals, Sequences, Json, IOUtils, TLC

Trace == ndJsonDeserialize(IOEnv.TRACE_PATH)

VARIABLES
    pc,
    prev,       \* the activity before the latest step
    st,         \* the activity after it
    last,       \* its input and recorded effect
    presented,  \* the word the latest sanitize step presented ("none" otherwise)
    conforms    \* the latest step matches AgentState!Resolve

\* `st` and `last` carry AgentState's names, so the instance reads this module's variables.
AS == INSTANCE AgentState

vars == <<pc, prev, st, last, presented, conforms>>

Frame(e) ==
    [present |-> TRUE, origin |-> e.f_origin, word |-> e.f_word, outcome |-> e.f_outcome, kind |-> e.f_kind]

InputOf(e) ==
    AS!Input(e.event, Frame(e), e.snapshot, e.unchanged, e.report, e.rkind,
             e.sighted, e.other, e.replaced, e.live)

After(e) ==
    [present |-> e.present, origin |-> e.origin, word |-> e.word, outcome |-> e.outcome, kind |-> e.kind]

Init ==
    /\ pc = 1
    /\ prev = AS!Absent
    /\ st = AS!Absent
    /\ last = AS!NoLast
    /\ presented = "none"
    /\ conforms = TRUE

ApplyEvent(e) ==
    /\ e.step = pc
    /\ pc' = pc + 1
    /\ prev' = st
    /\ IF e.event = "sanitize"
       THEN /\ st' = st
            /\ last' = [input |-> AS!Plain("sanitize"), effect |-> "ignore"]
            /\ presented' = e.presented
            /\ conforms' = ((e.raw \in AS!CanonicalRaw) => (e.presented = AS!Sanitize(e.raw)))
       ELSE LET inp == InputOf(e)
                r == AS!Resolve(st, inp)
            IN /\ st' = After(e)
               /\ last' = [input |-> inp, effect |-> e.effect]
               /\ presented' = "none"
               /\ conforms' = (AS!Admissible(st, inp) /\ After(e) = r.next /\ e.effect = r.effect)

Next ==
    IF pc <= Len(Trace) THEN
        ApplyEvent(Trace[pc])
    ELSE
        UNCHANGED vars

Spec == Init /\ [][Next]_vars

\* ---- Named invariants (state rules) ----
StateWellFormed == AS!StateWellFormed
AbsentIsBlank == AS!AbsentIsBlank
PresentedWhitelist == presented \in AS!Presented \cup {"none"}

\* ---- Named invariants (the model's step predicates over the latest recorded step) ----
ProtocolNeverOverridesAgent == AS!ProtocolNeverOverridesAgentStep(prev, last, st)
NoClobberAuthoritative == AS!NoClobberAuthoritativeStep(prev, last, st)
NoRunningWithoutReport == AS!NoRunningWithoutReportStep(prev, last, st)
DiscoveryNamesOnly == AS!DiscoveryNamesOnlyStep(prev, last, st)
OutcomeOnlyWhenReported == AS!OutcomeOnlyWhenReportedStep(prev, last, st)
LegacyReplayKeepsState == AS!LegacyReplayKeepsStateStep(prev, last, st)
ProtocolClearReleasesOwn == AS!ProtocolClearReleasesOwnStep(prev, last, st)
ManualResetReleases == AS!ManualResetReleasesStep(prev, last, st)
SightingCarriesNoActivity == AS!SightingCarriesNoActivityStep(prev, last, st)
MidTurnReleaseIsError == AS!MidTurnReleaseIsErrorStep(prev, last, st)
DiscoveryKeepsLiveIdentity == AS!DiscoveryKeepsLiveIdentityStep(prev, last, st)
OtherSightingKeepsLiveReport == AS!OtherSightingKeepsLiveReportStep(prev, last, st)
ReportAlwaysApplies == AS!ReportAlwaysAppliesStep(prev, last, st)

\* ---- Conformance: the step is exactly what the kernel computes ----
TraceMatchesKernel == conforms

====
