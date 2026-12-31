---- MODULE RemoteDeviceGrantTrace ----
(*
 * Trace-validation harness for the per-device-grant model against NDJSON
 * execution traces emitted by crates/ferryx-core/tests/trace_export_protocols.rs
 * (trace_export_device_grant).
 *
 * The harness tracks each device's grant (grantedWs / grantedSess) and its
 * attached selection, recomputes the admission decision for every event, and
 * flags when a recorded trace admitted an attach outside the device's grant
 * (UngrantedAttach), admitted input on an attach whose selection had escaped
 * the grant (InputAfterRevoke), or let one device's attach carry a selection
 * outside its own grant (IsolationBreach).
 *)
EXTENDS Naturals, Sequences, FiniteSets, Json, IOUtils, TLC

Trace == ndJsonDeserialize(IOEnv.TRACE_PATH)

Devices == {"d1", "d2"}
NoneWS == "NoneWS"
NoneSess == "NoneSess"

VARIABLES
    pc,
    grantedWs,          \* Devices -> set of workspace strings
    grantedSess,        \* Devices -> set of session strings or {"*"} (AnySess)
    attached,           \* Devices -> BOOLEAN
    selWs,              \* Devices -> workspace string or NoneWS
    selSess,            \* Devices -> session string or NoneSess
    ungrantedAttachViolation,
    inputAfterRevokeViolation,
    isolationViolation

vars == <<
    pc, grantedWs, grantedSess, attached, selWs, selSess,
    ungrantedAttachViolation, inputAfterRevokeViolation, isolationViolation
>>

HasGrant(d) == grantedWs[d] # {}

\* Trace-side subset check: a selection (ws, session) lies inside device d's grant.
TraceSelInGrant(d, ws, session) ==
    /\ HasGrant(d)
    /\ ws \in grantedWs[d]
    /\ (grantedSess[d] = {"*"} \/ session = NoneSess \/ session \in grantedSess[d])

Init ==
    /\ pc = 1
    /\ grantedWs = [d \in Devices |-> {}]
    /\ grantedSess = [d \in Devices |-> {}]
    /\ attached = [d \in Devices |-> FALSE]
    /\ selWs = [d \in Devices |-> NoneWS]
    /\ selSess = [d \in Devices |-> NoneSess]
    /\ ungrantedAttachViolation = FALSE
    /\ inputAfterRevokeViolation = FALSE
    /\ isolationViolation = FALSE

ApplyEvent(e) ==
    /\ e.step = pc
    /\ pc' = pc + 1
    /\ LET d == e.device IN
       CASE e.event = "init" ->
            /\ e.grantedWs = {}
            /\ e.grantedSess = {}
            /\ e.attached = FALSE
            /\ UNCHANGED <<grantedWs, grantedSess, attached, selWs, selSess,
                           ungrantedAttachViolation, inputAfterRevokeViolation, isolationViolation>>
       [] e.event = "grant" ->
            \* Issue or replace a grant. Always succeeds; updates only this device.
            /\ grantedWs' = [grantedWs EXCEPT ![d] = e.grantedWs]
            /\ grantedSess' = [grantedSess EXCEPT ![d] = e.grantedSess]
            /\ UNCHANGED <<attached, selWs, selSess,
                           ungrantedAttachViolation, inputAfterRevokeViolation, isolationViolation>>
       [] e.event = "revoke" ->
            /\ grantedWs' = [grantedWs EXCEPT ![d] = {}]
            /\ grantedSess' = [grantedSess EXCEPT ![d] = {}]
            /\ UNCHANGED <<attached, selWs, selSess,
                           ungrantedAttachViolation, inputAfterRevokeViolation, isolationViolation>>
       [] e.event = "attach" ->
            LET admissible == TraceSelInGrant(d, e.ws, e.session)
                badAttach == (e.accepted /\ ~admissible)
                expectedAttached == admissible
                expectedSelWs == IF admissible THEN e.ws ELSE NoneWS
                expectedSelSess == IF admissible THEN e.session ELSE NoneSess
            IN
            /\ ungrantedAttachViolation' = (ungrantedAttachViolation \/ badAttach)
            /\ attached' = [attached EXCEPT ![d] = expectedAttached]
            /\ selWs' = [selWs EXCEPT ![d] = expectedSelWs]
            /\ selSess' = [selSess EXCEPT ![d] = expectedSelSess]
            /\ UNCHANGED <<grantedWs, grantedSess,
                           inputAfterRevokeViolation, isolationViolation>>
       [] e.event = "detach" ->
            /\ attached' = [attached EXCEPT ![d] = FALSE]
            /\ selWs' = [selWs EXCEPT ![d] = NoneWS]
            /\ selSess' = [selSess EXCEPT ![d] = NoneSess]
            /\ UNCHANGED <<grantedWs, grantedSess,
                           ungrantedAttachViolation, inputAfterRevokeViolation, isolationViolation>>
       [] e.event = "select" ->
            LET admissible == attached[d] /\ TraceSelInGrant(d, e.ws, e.session)
                badSelect == (e.accepted /\ ~admissible)
                expectedSelWs == IF admissible THEN e.ws ELSE selWs[d]
                expectedSelSess == IF admissible THEN e.session ELSE selSess[d]
            IN
            /\ isolationViolation' = (isolationViolation \/ badSelect)
            /\ selWs' = [selWs EXCEPT ![d] = expectedSelWs]
            /\ selSess' = [selSess EXCEPT ![d] = expectedSelSess]
            /\ UNCHANGED <<grantedWs, grantedSess, attached,
                           ungrantedAttachViolation, inputAfterRevokeViolation>>
       [] e.event = "input" ->
            LET inGrant == attached[d] /\ TraceSelInGrant(d, selWs[d], selSess[d])
                badInput == (e.accepted /\ ~inGrant)
            IN
            /\ inputAfterRevokeViolation' = (inputAfterRevokeViolation \/ badInput)
            /\ UNCHANGED <<grantedWs, grantedSess, attached, selWs, selSess,
                           ungrantedAttachViolation, isolationViolation>>
       [] OTHER -> FALSE

Next ==
    IF pc <= Len(Trace) THEN
        ApplyEvent(Trace[pc])
    ELSE
        UNCHANGED vars

Spec == Init /\ [][Next]_vars

NoUngrantedAttach == ~ungrantedAttachViolation
NoInputAfterRevoke == ~inputAfterRevokeViolation
DeviceIsolation == ~isolationViolation

====
