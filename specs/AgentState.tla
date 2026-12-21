---- MODULE AgentState ----
(*
 * Ferryx formal model for the agent state a session keeps.
 *
 * Mirrors crates/ferryx-core/src/protocol_kernels.rs, which the daemon's AgentStateHub
 * (src-tauri/src/daemon/agent_state.rs) calls for every publication:
 *   - AgentStateOrigin: Agent, ProcessReleased, ProcessObserved, ProcessDiscovered,
 *     ManualReset, Protocol (OSC 7501)
 *   - AgentStateWord: working, blocked, idle (AgentStateWord::admit is the ingress whitelist)
 *   - AgentOutcome (done, error) and AgentBlockedKind (permission, question, auth)
 *   - resolve_agent_state / AgentStateEffect::apply  ==  Resolve below
 *   - sanitize_activity_state                        ==  Sanitize below
 *
 * The identity (agent name, provider session) and the blocked detail are not modelled: the
 * kernel decides only the activity. Inputs carry the facts the daemon computes from identity
 * (another agent sighted, a live provider identity, an unchanged legacy frame) as booleans.
 *
 * Guarantees:
 *   1. NoClobberAuthoritative: a sighting of the same agent or a discovery never changes a live
 *      Agent report or a manual reset.
 *   2. ProtocolNeverOverridesAgent: an OSC 7501 report never replaces a live Agent report.
 *   3. NoRunningWithoutReport: a session becomes `working` only through a report (the agent's,
 *      a predecessor's frame, or the program's OSC 7501); releases, sightings and discovery
 *      never make it run.
 *   4. StateWellFormed: the state word is in the whitelist, an outcome rides only on `idle`, a
 *      blocked kind only on `blocked`, and a release or manual reset is always `idle`.
 *   5. OutcomeOnlyWhenReported: `done`/`error` appears only when a producer reported it, or as
 *      the `error` of an agent that left the foreground mid-turn.
 *   6. DiscoveryNamesOnly: discovery keeps the word, outcome and kind, and never installs an
 *      origin that claims the activity (it never suppresses screen inference).
 *   7. PresentedWhitelist: the remote gateway presents only working, waiting or done.
 *)
EXTENDS Naturals, TLC

Origins == {"Agent", "ProcessReleased", "ProcessObserved", "ProcessDiscovered", "ManualReset", "Protocol"}
Words == {"working", "blocked", "idle"}
Outcomes == {"none", "done", "error"}
Kinds == {"none", "permission", "question", "auth"}
\* OSC 7501 states with records left; "clear" means the program's records were cleared.
ProgramStates == {"working", "blocked", "done", "error", "idle"}
Presented == {"working", "waiting", "done"}

ProviderReport(o) == o \in {"Agent", "Protocol"}
ClaimsActivity(o) == o \in {"Agent", "ProcessReleased", "Protocol"}

Absent == [present |-> FALSE, origin |-> "None", word |-> "idle", outcome |-> "none", kind |-> "none"]
Act(o, w, out, k) == [present |-> TRUE, origin |-> o, word |-> w, outcome |-> out, kind |-> k]
Idle(o) == Act(o, "idle", "none", "none")

WellFormed(a) ==
    /\ a.word \in Words
    /\ (a.outcome # "none") => (a.word = "idle")
    /\ (a.kind # "none") => (a.word = "blocked")
    /\ (a.origin \in {"ProcessReleased", "ManualReset"}) => (a.word = "idle")

\* Frames another well-formed producer may publish (an agent report, a remote or predecessor frame).
Frames == {f \in [present: {TRUE}, origin: Origins, word: Words, outcome: Outcomes, kind: Kinds] : WellFormed(f)}

\* sanitize_activity_state on the canonical spellings; any other word is dropped ("none").
Sanitize(raw) ==
    CASE raw = "working" -> "working"
      [] raw \in {"waiting", "blocked"} -> "waiting"
      [] raw = "done" -> "done"
      [] OTHER -> "none"
CanonicalRaw == {"working", "waiting", "blocked", "done", "idle"}

ASSUME \A raw \in CanonicalRaw : Sanitize(raw) \in Presented \cup {"none"}

Input(ev, frame, snap, unch, rep, rk, sighted, other, repl, live) ==
    [event |-> ev, frame |-> frame, snapshot |-> snap, unchanged |-> unch, report |-> rep,
     rkind |-> rk, sighted |-> sighted, other |-> other, replaced |-> repl, live |-> live]

Plain(ev) == Input(ev, Absent, FALSE, FALSE, "clear", "none", FALSE, FALSE, FALSE, FALSE)

Inputs ==
    {Input("report", f, FALSE, FALSE, "clear", "none", FALSE, FALSE, FALSE, FALSE) : f \in Frames}
    \cup {Input("legacy", f, s, u, "clear", "none", FALSE, FALSE, FALSE, FALSE) :
            f \in Frames, s \in BOOLEAN, u \in BOOLEAN}
    \cup {Input("protocol", Absent, FALSE, FALSE, r, k, FALSE, FALSE, FALSE, FALSE) :
            r \in ProgramStates \cup {"clear"}, k \in Kinds}
    \cup {Plain("manual_reset"), Plain("remote_release"), Plain("foreground_release")}
    \cup {Input("observed", Absent, FALSE, FALSE, "clear", "none", s, o, r, FALSE) :
            s \in BOOLEAN, o \in BOOLEAN, r \in BOOLEAN}
    \cup {Input("discovered", Idle("ProcessDiscovered"), FALSE, FALSE, "clear", "none",
                FALSE, FALSE, FALSE, l) : l \in BOOLEAN}

ProtocolActivity(rep, rk) ==
    CASE rep = "working" -> Act("Protocol", "working", "none", "none")
      [] rep = "blocked" -> Act("Protocol", "blocked", "none", rk)
      [] rep = "done" -> Act("Protocol", "idle", "done", "none")
      [] rep = "error" -> Act("Protocol", "idle", "error", "none")
      [] rep = "idle" -> Act("Protocol", "idle", "none", "none")

Relabel(cur, o, clear) == [cur EXCEPT !.origin = o, !.outcome = IF clear THEN "none" ELSE cur.outcome]

Keep(cur) == [effect |-> "ignore", next |-> cur]
Put(e, a) == [effect |-> e, next |-> a]

\* resolve_agent_state followed by AgentStateEffect::apply.
Resolve(cur, inp) ==
    CASE inp.event = "report" -> Put("incoming", inp.frame)
      [] inp.event = "legacy" ->
            (IF ~cur.present THEN Put("baseline", inp.frame)
             ELSE IF inp.snapshot \/ inp.unchanged THEN Keep(cur)
             ELSE Put("incoming", inp.frame))
      [] inp.event = "protocol" ->
            (IF cur.present /\ cur.origin = "Agent" THEN Keep(cur)
             ELSE IF inp.report # "clear" THEN Put("replace", ProtocolActivity(inp.report, inp.rkind))
             ELSE IF cur.present /\ cur.origin = "Protocol" THEN Put("replace", Idle("ProcessObserved"))
             ELSE Keep(cur))
      [] inp.event = "manual_reset" -> Put("replace", Idle("ManualReset"))
      [] inp.event = "remote_release" ->
            (IF ~cur.present \/ (cur.origin = "ProcessReleased" /\ cur.word = "idle") THEN Keep(cur)
             ELSE Put("replace", Idle("ProcessReleased")))
      [] inp.event = "foreground_release" ->
            Put("replace", Act("ProcessReleased", "idle",
                               IF cur.present /\ cur.word = "working" /\ ProviderReport(cur.origin)
                               THEN "error" ELSE "none",
                               "none"))
      [] inp.event = "observed" ->
            (IF ~cur.present
             THEN (IF inp.sighted THEN Put("replace", Idle("ProcessObserved")) ELSE Keep(cur))
             ELSE LET released == cur.origin = "ProcessReleased"
                      rename == inp.other /\ (inp.replaced \/ released \/ ~ProviderReport(cur.origin))
                  IN (IF rename THEN Put("replace", Idle("ProcessObserved"))
                      ELSE IF released THEN Put("relabel", Relabel(cur, "ProcessObserved", TRUE))
                      ELSE Keep(cur)))
      [] inp.event = "discovered" ->
            (IF ~cur.present THEN Put("incoming", inp.frame)
             ELSE IF inp.live THEN Keep(cur)
             ELSE Put("relabel",
                      Relabel(cur,
                              IF ProviderReport(cur.origin) \/ cur.origin = "ManualReset"
                              THEN cur.origin ELSE "ProcessDiscovered",
                              FALSE)))

\* The calling contracts the daemon keeps: an unchanged frame equals the retained state, only a
\* sighted agent can be another agent, a replacing sighting follows a release, and a live
\* provider identity needs a retained state.
Admissible(cur, inp) ==
    /\ (inp.event = "legacy" /\ inp.unchanged) => (cur.present /\ inp.frame = cur)
    /\ (inp.event = "observed" /\ inp.other) => inp.sighted
    /\ (inp.event = "observed" /\ inp.replaced) => (inp.other /\ cur.present /\ cur.origin = "ProcessReleased")
    /\ (inp.event = "discovered" /\ inp.live) => cur.present

VARIABLES
    st,     \* the retained activity of one session
    last    \* the input that produced it, and the effect the kernel chose

vars == <<st, last>>

NoLast == [input |-> Plain("init"), effect |-> "ignore"]

TypeOK ==
    /\ st \in [present: BOOLEAN, origin: Origins \cup {"None"}, word: Words, outcome: Outcomes, kind: Kinds]
    /\ last.effect \in {"ignore", "incoming", "baseline", "relabel", "replace"}

Init ==
    /\ st = Absent
    /\ last = NoLast

Next ==
    \E inp \in Inputs :
        /\ Admissible(st, inp)
        /\ LET r == Resolve(st, inp) IN
               /\ st' = r.next
               /\ last' = [input |-> inp, effect |-> r.effect]

Spec == Init /\ [][Next]_vars

\* ---- Safety invariants ----

StateWellFormed == st.present => WellFormed(st)

AbsentIsBlank == ~st.present => st = Absent

\* ---- Action properties ----

ProtocolNeverOverridesAgent ==
    [][(last'.input.event = "protocol" /\ st.present /\ st.origin = "Agent") => st' = st]_vars

NoClobberAuthoritative ==
    [][(/\ st.present
        /\ st.origin \in {"Agent", "ManualReset"}
        /\ \/ last'.input.event = "discovered"
           \/ (last'.input.event = "observed" /\ ~last'.input.other))
       => st' = st]_vars

NoRunningWithoutReport ==
    [][(st'.word = "working" /\ ~(st.present /\ st.word = "working"))
       => last'.input.event \in {"report", "legacy", "protocol"}]_vars

DiscoveryNamesOnly ==
    [][(last'.input.event = "discovered") =>
        (/\ (st'.origin = st.origin \/ ~ClaimsActivity(st'.origin))
         /\ (st.present => (st'.word = st.word /\ st'.outcome = st.outcome /\ st'.kind = st.kind)))]_vars

OutcomeOnlyWhenReported ==
    [][(st'.outcome # "none" /\ ~(st.present /\ st.outcome = st'.outcome)) =>
        (\/ (last'.input.event \in {"report", "legacy"} /\ last'.input.frame.outcome = st'.outcome)
         \/ (last'.input.event = "protocol" /\ last'.input.report = st'.outcome)
         \/ (/\ last'.input.event = "foreground_release"
             /\ st'.outcome = "error"
             /\ st.word = "working"
             /\ ProviderReport(st.origin)))]_vars

====
