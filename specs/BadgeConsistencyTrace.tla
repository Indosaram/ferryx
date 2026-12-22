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
 *       write {window, page, seq, count, decision}   focus {window, focused}
 *       open {window} (a page started loading)       close {window}
 *       settled {badge}   (badge = the count the Dock finally holds)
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
    latest,     \* window -> [page, seq, count], the newest write kept (NoCount once closed)
    focused,
    history,    \* open windows that have been focused, the most recent last
    heir,       \* the leader while unfocused, after the previous one closed
    gone,       \* windows closed and not built again
    afterClose, \* a window closed since the last focus gain
    projectionViolation,
    decisionViolation,
    staleViolation,
    pageViolation,
    writeViolation,
    dockViolation,
    closeViolation

vars == <<pc, sess, decisions, panes, peers, latest, focused, history, heir, gone, afterClose,
          projectionViolation, decisionViolation, staleViolation, pageViolation, writeViolation,
          dockViolation, closeViolation>>

Rows(s, d, p, q) ==
    {x \in DOMAIN s : ~s[x].closed /\ (s[x].group = "unread" \/ (s[x].group = "needsYou" /\ ~s[x].stale))}
    \cup {x \in d : x \in DOMAIN s /\ ~s[x].closed /\ ~s[x].stale /\ s[x].group # "working"}
    \cup {k \in DOMAIN p : p[k] \in {"needsYou", "unread"}}
    \cup q

Expected(s, d, p, q) == Cardinality(Rows(s, d, p, q))

Put(f, k, v) == [x \in DOMAIN f \cup {k} |-> IF x = k THEN v ELSE f[x]]
Drop(f, k) == [x \in DOMAIN f \ {k} |-> f[x]]

NoCount == -1
Last(s) == IF s = <<>> THEN NoWindow ELSE s[Len(s)]
Without(s, w) == SelectSeq(s, LAMBDA x : x # w)
Has(l, w) == w \in DOMAIN l /\ l[w].count # NoCount

Leader == IF focused # NoWindow THEN focused ELSE IF heir # NoWindow THEN heir ELSE Primary
Shown(l) ==
    LET counted == SelectSeq(history, LAMBDA x : Has(l, x)) IN
    IF Has(l, Leader) THEN Leader
    ELSE IF Has(l, Primary) THEN Primary
    ELSE IF counted # <<>> THEN Last(counted)
    ELSE IF \E w \in DOMAIN l : Has(l, w) THEN CHOOSE w \in DOMAIN l : Has(l, w)
    ELSE NoWindow

Init ==
    /\ pc = 1
    /\ sess = [x \in {} |-> 0]
    /\ decisions = {}
    /\ panes = [x \in {} |-> 0]
    /\ peers = {}
    /\ latest = [x \in {} |-> 0]
    /\ focused = NoWindow
    /\ history = <<>>
    /\ heir = NoWindow
    /\ gone = {}
    /\ afterClose = FALSE
    /\ pageViolation = FALSE
    /\ closeViolation = FALSE
    /\ projectionViolation = FALSE
    /\ decisionViolation = FALSE
    /\ staleViolation = FALSE
    /\ writeViolation = FALSE
    /\ dockViolation = FALSE

Lead == <<focused, history, heir, afterClose>>
Verdicts == <<staleViolation, pageViolation, writeViolation, dockViolation, closeViolation>>
Backend == <<latest, gone, Lead, Verdicts>>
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
            LET known == e.window \in DOMAIN latest
                older == known /\ e.page < latest[e.window].page
                newer == /\ e.window \notin gone
                         /\ \/ ~known
                            \/ e.page > latest[e.window].page
                            \/ e.page = latest[e.window].page /\ e.seq > latest[e.window].seq
                l == IF newer
                     THEN Put(latest, e.window, [page |-> e.page, seq |-> e.seq, count |-> e.count])
                     ELSE latest
                expected == IF Shown(l) = e.window THEN "shown" ELSE "recorded"
                wrong == newer = (e.decision = "stale")
            IN
            /\ latest' = l
            /\ pageViolation' = (pageViolation \/ (wrong /\ older))
            /\ staleViolation' = (staleViolation \/ (wrong /\ ~older))
            /\ writeViolation' = (writeViolation \/ (newer /\ e.decision \notin {expected, "stale"}))
            /\ UNCHANGED <<gone, Lead, dockViolation, closeViolation>>
            /\ UNCHANGED Counts
       [] e.event = "focus" ->
            /\ focused' = IF e.focused THEN e.window
                          ELSE IF focused = e.window THEN NoWindow ELSE focused
            /\ heir' = IF e.focused THEN NoWindow ELSE heir
            /\ history' = IF e.focused THEN Append(Without(history, e.window), e.window) ELSE history
            /\ afterClose' = (afterClose /\ ~e.focused)
            /\ UNCHANGED <<latest, gone, Verdicts>>
            /\ UNCHANGED Counts
       [] e.event = "open" ->
            /\ gone' = gone \ {e.window}
            /\ UNCHANGED <<latest, Lead, Verdicts>>
            /\ UNCHANGED Counts
       [] e.event = "close" ->
            LET past == Without(history, e.window)
                led == Leader = e.window \/ Last(history) = e.window
            IN
            /\ latest' = IF e.window \in DOMAIN latest
                         THEN [latest EXCEPT ![e.window].count = NoCount] ELSE latest
            /\ gone' = gone \cup {e.window}
            /\ history' = past
            /\ focused' = IF focused = e.window THEN NoWindow ELSE focused
            /\ heir' = IF led THEN Last(past) ELSE heir
            /\ afterClose' = TRUE
            /\ UNCHANGED Verdicts
            /\ UNCHANGED Counts
       [] e.event = "settled" ->
            LET w == Shown(latest)
                wrong == e.badge # (IF w = NoWindow THEN 0 ELSE latest[w].count)
            IN
            /\ dockViolation' = (dockViolation \/ (wrong /\ ~afterClose))
            /\ closeViolation' = (closeViolation \/ (wrong /\ afterClose))
            /\ UNCHANGED <<latest, gone, Lead, staleViolation, pageViolation, writeViolation>>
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
OldPageWriteDropped == ~pageViolation
ClosedLeaderFallsBack == ~closeViolation
WriteDecisionsMatch == ~writeViolation
DockShowsLeaderCount == ~dockViolation

====
