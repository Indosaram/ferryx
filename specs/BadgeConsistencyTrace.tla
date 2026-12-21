---- MODULE BadgeConsistencyTrace ----
(*
 * Trace-validation harness for BadgeConsistency. Two producers drive the real code:
 *   - ui/src/lib/attentionProjection.trace.test.ts (count events): the real projection over
 *     fleet sessions, decisions, workspace panes and other windows' items; every event carries
 *     the dockBadge the projection gave after it.
 *       session  {session, group, stale, closed}   pane {key, group}
 *       decision {session, open}                   peer {key, present}
 *   - src-tauri/src/ipc/notifications.rs tests (backend events): real command futures through
 *     BadgeWriteOrder, polled first in a chosen order.
 *       write {window, seq, count, decision}   focus {window, focused}   close {window}
 *       settled {badge}   (badge = the count the tray finally holds)
 *)
EXTENDS Naturals, Sequences, FiniteSets, Json, IOUtils, TLC

Trace == ndJsonDeserialize(IOEnv.TRACE_PATH)

Primary == "main"
NoWindow == "none"

VARIABLES
    pc,
    sess,       \* session id -> [group, stale, closed]
    decisions,  \* session ids with an open decision
    panes,      \* local-only workspace pane key -> group
    peers,      \* row keys other windows published
    latest,     \* window -> [seq, count], the newest write the backend kept
    focused,
    projectionViolation,
    decisionViolation,
    staleViolation,
    writeViolation,
    dockViolation

vars == <<pc, sess, decisions, panes, peers, latest, focused, projectionViolation,
          decisionViolation, staleViolation, writeViolation, dockViolation>>

Rows(s, d, p, q) ==
    {x \in DOMAIN s : ~s[x].closed /\ (s[x].group = "unread" \/ (s[x].group = "needsYou" /\ ~s[x].stale))}
    \cup {x \in d : x \in DOMAIN s /\ ~s[x].closed /\ ~s[x].stale /\ s[x].group # "working"}
    \cup {k \in DOMAIN p : p[k] \in {"needsYou", "unread"}}
    \cup q

Expected(s, d, p, q) == Cardinality(Rows(s, d, p, q))

Put(f, k, v) == [x \in DOMAIN f \cup {k} |-> IF x = k THEN v ELSE f[x]]
Drop(f, k) == [x \in DOMAIN f \ {k} |-> f[x]]

Leader == IF focused = NoWindow THEN Primary ELSE focused
Shown(l) == IF Leader \in DOMAIN l THEN Leader ELSE Primary

Init ==
    /\ pc = 1
    /\ sess = [x \in {} |-> 0]
    /\ decisions = {}
    /\ panes = [x \in {} |-> 0]
    /\ peers = {}
    /\ latest = [x \in {} |-> 0]
    /\ focused = NoWindow
    /\ projectionViolation = FALSE
    /\ decisionViolation = FALSE
    /\ staleViolation = FALSE
    /\ writeViolation = FALSE
    /\ dockViolation = FALSE

Backend == <<latest, focused, staleViolation, writeViolation, dockViolation>>
Counts == <<sess, decisions, panes, peers, projectionViolation, decisionViolation>>

ApplyEvent(e) ==
    /\ e.step = pc
    /\ pc' = pc + 1
    /\ CASE e.event = "session" ->
            LET s == Put(sess, e.session, [group |-> e.group, stale |-> e.stale, closed |-> e.closed]) IN
            /\ sess' = s
            /\ projectionViolation' = (projectionViolation \/ e.dockBadge # Expected(s, decisions, panes, peers))
            /\ UNCHANGED <<decisions, panes, peers, decisionViolation>>
            /\ UNCHANGED Backend
       [] e.event = "decision" ->
            LET d == IF e.open THEN decisions \cup {e.session} ELSE decisions \ {e.session} IN
            /\ decisions' = d
            /\ decisionViolation' = (decisionViolation \/ e.dockBadge # Expected(sess, d, panes, peers))
            /\ UNCHANGED <<sess, panes, peers, projectionViolation>>
            /\ UNCHANGED Backend
       [] e.event = "pane" ->
            LET p == Put(panes, e.key, e.group) IN
            /\ panes' = p
            /\ projectionViolation' = (projectionViolation \/ e.dockBadge # Expected(sess, decisions, p, peers))
            /\ UNCHANGED <<sess, decisions, peers, decisionViolation>>
            /\ UNCHANGED Backend
       [] e.event = "peer" ->
            LET q == IF e.present THEN peers \cup {e.key} ELSE peers \ {e.key} IN
            /\ peers' = q
            /\ projectionViolation' = (projectionViolation \/ e.dockBadge # Expected(sess, decisions, panes, q))
            /\ UNCHANGED <<sess, decisions, panes, decisionViolation>>
            /\ UNCHANGED Backend
       [] e.event = "write" ->
            LET newer == e.window \notin DOMAIN latest \/ e.seq > latest[e.window].seq
                l == IF newer THEN Put(latest, e.window, [seq |-> e.seq, count |-> e.count]) ELSE latest
                expected == IF Shown(l) = e.window THEN "shown" ELSE "recorded"
            IN
            /\ latest' = l
            /\ staleViolation' = (staleViolation \/ newer = (e.decision = "stale"))
            /\ writeViolation' = (writeViolation \/ (newer /\ e.decision # expected))
            /\ UNCHANGED <<focused, dockViolation>>
            /\ UNCHANGED Counts
       [] e.event = "focus" ->
            /\ focused' = IF e.focused THEN e.window
                          ELSE IF focused = e.window THEN NoWindow ELSE focused
            /\ UNCHANGED <<latest, staleViolation, writeViolation, dockViolation>>
            /\ UNCHANGED Counts
       [] e.event = "close" ->
            /\ latest' = Drop(latest, e.window)
            /\ focused' = IF focused = e.window THEN NoWindow ELSE focused
            /\ UNCHANGED <<staleViolation, writeViolation, dockViolation>>
            /\ UNCHANGED Counts
       [] e.event = "settled" ->
            /\ dockViolation' = (dockViolation
                                 \/ (Shown(latest) \in DOMAIN latest /\ e.badge # latest[Shown(latest)].count))
            /\ UNCHANGED <<latest, focused, staleViolation, writeViolation>>
            /\ UNCHANGED Counts

Next ==
    IF pc <= Len(Trace) THEN
        ApplyEvent(Trace[pc])
    ELSE
        UNCHANGED vars

Spec == Init /\ [][Next]_vars

ProjectionMatchesDefinition == ~projectionViolation
DecisionCountMatchesDefinition == ~decisionViolation
NonNewerWriteDropped == ~staleViolation
WriteDecisionsMatch == ~writeViolation
DockShowsLeaderCount == ~dockViolation

====
