---- MODULE BadgeConsistencyTrace ----
(*
 * Trace-validation harness for BadgeConsistency against NDJSON execution traces emitted by
 * ui/src/lib/attentionProjection.trace.test.ts, which drives the real
 * selectUnifiedInboxItems / selectUnifiedAttentionCounts projection and the real
 * createBadgeWriteQueue with a fake IPC whose completions the test orders.
 *
 * Events:
 *   session  {session, group, stale, closed, dockBadge}  a session changed; dockBadge is the
 *                                                        projection's count afterwards
 *   leader   {window}                                    the app-state leader changed
 *   push     {window, count}                             the leader's effect queued a count
 *   send     {window, count, seq}                        a set-badge IPC reached the backend,
 *                                                        which gave it sequence number seq
 *   complete {window, count, seq}                        that IPC finished; the backend applied it
 *                                                        unless a newer seq was already applied
 *
 * A handover may happen while the old leader still has an IPC in flight.
 *   settled  {badge}                                     nothing changes or runs any more
 *)
EXTENDS Naturals, Sequences, FiniteSets, Json, IOUtils, TLC

Trace == ndJsonDeserialize(IOEnv.TRACE_PATH)

VARIABLES
    pc,
    sess,                  \* session id -> [group, stale, closed]
    leader,
    inflight,              \* window -> sequence of counts sent and not completed
    badge,
    applied,               \* seq of the last applied write (src-tauri BadgeWriteOrder)
    projectionViolation,   \* the projection disagreed with the modelled count
    pushViolation,         \* a non-leader pushed, or pushed something other than the count
    concurrencyViolation,  \* a second IPC was sent while one was in flight
    protocolViolation,     \* a completion for an IPC that was never sent, or a seq that
                           \* did not rise
    settleViolation        \* settled with the Dock not showing the count

vars == <<pc, sess, leader, inflight, badge, applied, projectionViolation, pushViolation,
          concurrencyViolation, protocolViolation, settleViolation>>

Expected(f) ==
    Cardinality({x \in DOMAIN f :
        /\ ~f[x].closed
        /\ \/ f[x].group = "unread"
           \/ f[x].group = "needsYou" /\ ~f[x].stale})

Q(w) == IF w \in DOMAIN inflight THEN inflight[w] ELSE <<>>

SetQ(w, q) == [x \in DOMAIN inflight \cup {w} |-> IF x = w THEN q ELSE inflight[x]]

RemoveAt(q, i) == SubSeq(q, 1, i - 1) \o SubSeq(q, i + 1, Len(q))

Init ==
    /\ pc = 1
    /\ sess = [x \in {} |-> 0]
    /\ leader = "none"
    /\ inflight = [x \in {} |-> <<>>]
    /\ badge = 0
    /\ applied = 0
    /\ projectionViolation = FALSE
    /\ pushViolation = FALSE
    /\ concurrencyViolation = FALSE
    /\ protocolViolation = FALSE
    /\ settleViolation = FALSE

ApplyEvent(e) ==
    /\ e.step = pc
    /\ pc' = pc + 1
    /\ CASE e.event = "session" ->
            LET next == [x \in DOMAIN sess \cup {e.session} |->
                            IF x = e.session
                            THEN [group |-> e.group, stale |-> e.stale, closed |-> e.closed]
                            ELSE sess[x]]
            IN
            /\ sess' = next
            /\ projectionViolation' = (projectionViolation \/ e.dockBadge # Expected(next))
            /\ UNCHANGED <<leader, inflight, badge, applied, pushViolation, concurrencyViolation,
                           protocolViolation, settleViolation>>
       [] e.event = "leader" ->
            /\ leader' = e.window
            /\ UNCHANGED <<sess, inflight, badge, applied, projectionViolation, pushViolation,
                           concurrencyViolation, protocolViolation, settleViolation>>
       [] e.event = "push" ->
            /\ pushViolation' = (pushViolation \/ e.window # leader \/ e.count # Expected(sess))
            /\ UNCHANGED <<sess, leader, inflight, badge, applied, projectionViolation,
                           concurrencyViolation, protocolViolation, settleViolation>>
       [] e.event = "send" ->
            /\ concurrencyViolation' = (concurrencyViolation \/ Q(e.window) # <<>>)
            /\ inflight' = SetQ(e.window, Append(Q(e.window), [count |-> e.count, seq |-> e.seq]))
            /\ protocolViolation' = (protocolViolation
                                      \/ \E w \in DOMAIN inflight : \E i \in 1..Len(inflight[w]) :
                                            inflight[w][i].seq >= e.seq)
            /\ UNCHANGED <<sess, leader, badge, applied, projectionViolation, pushViolation,
                           settleViolation>>
       [] e.event = "complete" ->
            LET q == Q(e.window)
                w == [count |-> e.count, seq |-> e.seq]
                sent == \E i \in 1..Len(q) : q[i] = w
                fresh == e.seq >= applied
            IN
            /\ badge' = IF fresh THEN e.count ELSE badge
            /\ applied' = IF fresh THEN e.seq ELSE applied
            /\ inflight' = IF sent
                           THEN SetQ(e.window, RemoveAt(q, CHOOSE i \in 1..Len(q) : q[i] = w))
                           ELSE inflight
            /\ protocolViolation' = (protocolViolation \/ ~sent)
            /\ UNCHANGED <<sess, leader, projectionViolation, pushViolation,
                           concurrencyViolation, settleViolation>>
       [] e.event = "settled" ->
            /\ settleViolation' = (settleViolation
                                   \/ \E w \in DOMAIN inflight : inflight[w] # <<>>
                                   \/ e.badge # badge
                                   \/ badge # Expected(sess))
            /\ UNCHANGED <<sess, leader, inflight, badge, applied, projectionViolation, pushViolation,
                           concurrencyViolation, protocolViolation>>

Next ==
    IF pc <= Len(Trace) THEN
        ApplyEvent(Trace[pc])
    ELSE
        UNCHANGED vars

Spec == Init /\ [][Next]_vars

ProjectionMatchesModel == ~projectionViolation
OnlyLeaderPushesTheCount == ~pushViolation
AtMostOneInFlight == ~concurrencyViolation
CompletionsMatchSends == ~protocolViolation
BadgeSettlesToCount == ~settleViolation

====
