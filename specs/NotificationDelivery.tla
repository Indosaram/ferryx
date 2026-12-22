---- MODULE NotificationDelivery ----
(*
 * Ferryx formal model for agent/bell notification delivery.
 *
 * Mirrors:
 *   - ui/src/lib/notificationCoordinator.ts (NotificationCoordinator), one per window:
 *       handleAgentStateChange: group edges, the DONE_SETTLE_MS settle timer armed in every
 *       window and leadership asked when it fires, bell/agent suppression, leaving attention
 *       withdraws the banner; handleTerminalBell: throttle and suppression;
 *       deliverDesktopNotification / withdrawForTarget: the per-pane chain (an idle chain runs
 *       in the caller's turn) and localSeqByTarget.sent;
 *   - ui/src/lib/notificationLeader.ts shouldNotifyForSession, over an owner that moves;
 *   - src-tauri/src/notification/service.rs NotificationOrderFence + dispatch_sequenced /
 *     withdraw_sequenced: next_seq stamped when the IPC intent is created, the two watermarks,
 *     the PER-PANE delivery lock, the identical-live-banner check, and the Linux
 *     `submit_fenced` registration window, with every blocking-thread completion order.
 *
 * Abstractions (documented, not hidden):
 *   - Time is abstracted to saturating ages advanced by fair tick actions:
 *       bellAge  0: < 1000 ms since the last accepted bell, 1: < 1500 ms, 2: >= 1500 ms or never
 *       complAge 0: < 1500 ms since the last completion edge, 1: < 2000 ms, 2: >= 2000 ms or never
 *     NotificationDeliveryTrace.tla checks the exact millisecond arithmetic against the code.
 *   - Every window receives every event (the broadcast fallback). Only so can a new owner have
 *     seen the edge. The group and the two ages are therefore shared by the windows.
 *   - DUPLICATE_WINDOW is not timed: a repeat of the live banner is always absorbed. Windows
 *     armed by one broadcast fire within that window.
 *   - The owner may move MaxMoves times. A move that lands between the firings of two windows
 *     for one edge marks the edge `x`: without shared state the windows cannot rule out that
 *     nobody sends it, so NoMissedEdge does not claim it (NoDuplicatePerEdge still does). The
 *     same holds when the new leader was the focused window at the edge, which never arms,
 *     and when a recall queued behind one window's in-flight dispatch is stamped after another
 *     window dispatched a newer edge: the chain orders recalls only within a window.
 *   - Every group frame carries the daemon's group; `seen` and `working` are both "idle".
 *     The local-working cancel of a grouped frame is covered by the unit tests only.
 *   - Permission is granted; the permission-retry branch and mail notifications are out of
 *     scope. Settings are enabled.
 *
 * DeliveryLock = FALSE is the fence before the lock: the backend withdrawal then runs after the
 * watermark lock is released.
 *)
EXTENDS Naturals, FiniteSets, Sequences

CONSTANTS
    Panes,         \* pane targets (workspaceId, sessionId)
    Windows,       \* Ferryx windows
    Primary,       \* the primary window label
    MaxSeq,        \* environment events are taken while allocated + pending sequences fit
    MaxMoves,      \* bound on ownership moves
    DeliveryLock   \* the fence serialises each pane's decision with its backend effect

NoWin == "none"
Groups == {"idle", "needsYou", "unread"}
Attention == {"needsYou", "unread"}
Contents == {"needsYou", "unread", "bell"}
Max(a, b) == IF a >= b THEN a ELSE b

ASSUME Primary \in Windows
ASSUME MaxSeq \in Nat /\ MaxMoves \in Nat
ASSUME DeliveryLock \in BOOLEAN

NoEdge == [owed |-> "none", s |-> 0, n |-> 0, c |-> "bell", a |-> {}, f |-> {}, x |-> FALSE]

VARIABLES
    owner,          \* [Panes -> Windows \cup {NoWin}]: the window whose store holds the pane
    moves,
    focusedWin,     \* Windows \cup {NoWin}: the OS-focused Ferryx window
    grp,            \* [Panes -> Groups]: coordinator lastGroup
    bellAge,        \* [Panes -> 0..2]
    complAge,       \* [Panes -> 0..2]
    timer,          \* [Panes -> SUBSET Windows]: windows with a settle timer armed
    sent,           \* [Windows -> [Panes -> Nat]]: localSeqByTarget.sent
    chain,          \* [Windows -> [Panes -> Seq(item)]]: s = 0 is a recall not yet issued
    nextSeq,        \* NotificationOrderFence.next_seq
    ops,            \* in-flight blocking-thread operations
    lastSub,        \* [Panes -> Nat]: last_submitted_seq
    lastWd,         \* [Panes -> Nat]: last_withdrawn_seq
    live,           \* [Panes -> Contents \cup {"none"}]: TargetFence.shown
    visible,        \* [Panes -> SUBSET Nat]: banners on screen, by sequence
    slots,          \* [Panes -> SUBSET [s, c]]: Linux waiter slots registered, not yet shown
    lock,           \* [Panes -> Nat]: 0, or the dispatch holding that pane's delivery lock
    edge,           \* [Panes -> record]: obligation of the latest attention edge (history)
    dupFlag,        \* a bell notified inside an agent completion's suppression window
    focusFlag,      \* a window raised a notification while it was focused
    sameGroupFlag,  \* a repeat of the same group raised a notification
    suppressedFlag, \* a notificationSuppressed frame raised a notification
    badClose        \* a withdrawal closed a banner or slot newer than itself

envVars == <<owner, moves, focusedWin>>
coordVars == <<grp, bellAge, complAge, timer>>
queueVars == <<sent, chain, nextSeq, ops>>
fenceVars == <<lastSub, lastWd, live, visible, slots, lock>>
flagVars == <<dupFlag, focusFlag, sameGroupFlag, suppressedFlag, badClose>>
vars == <<envVars, coordVars, queueVars, fenceVars, edge, flagVars>>

\* notificationLeader.ts shouldNotifyForSession for window w:
\*   ownsSession || (isPrimary && !claimedByOtherWindow)
Gate(w, p) == owner[p] = w \/ (w = Primary /\ owner[p] \in {w, NoWin})

PendingAlloc ==
    Cardinality(UNION {UNION {{<<w, p, i>> : i \in {j \in 1..Len(chain[w][p]) :
                                                    chain[w][p][j].s = 0}} :
                              p \in Panes} : w \in Windows})
    + Cardinality(UNION {{<<w, p>> : w \in timer[p]} : p \in Panes})

Budget == nextSeq + PendingAlloc <= MaxSeq

TypeOK ==
    /\ owner \in [Panes -> Windows \cup {NoWin}]
    /\ moves \in 0..MaxMoves
    /\ focusedWin \in Windows \cup {NoWin}
    /\ grp \in [Panes -> Groups]
    /\ bellAge \in [Panes -> 0..2]
    /\ complAge \in [Panes -> 0..2]
    /\ timer \in [Panes -> SUBSET Windows]
    /\ sent \in [Windows -> [Panes -> Nat]]
    /\ nextSeq \in Nat \ {0}
    /\ lastSub \in [Panes -> Nat]
    /\ lastWd \in [Panes -> Nat]
    /\ live \in [Panes -> Contents \cup {"none"}]
    /\ lock \in [Panes -> Nat]
    /\ \A o \in ops : o.k \in {"D", "W"} /\ o.p \in Panes /\ o.s \in 1..(nextSeq - 1)

Init ==
    /\ owner \in [Panes -> Windows \cup {NoWin}]
    /\ moves = 0
    /\ focusedWin = NoWin
    /\ grp = [p \in Panes |-> "idle"]
    /\ bellAge = [p \in Panes |-> 2]
    /\ complAge = [p \in Panes |-> 2]
    /\ timer = [p \in Panes |-> {}]
    /\ sent = [w \in Windows |-> [p \in Panes |-> 0]]
    /\ chain = [w \in Windows |-> [p \in Panes |-> <<>>]]
    /\ nextSeq = 1
    /\ ops = {}
    /\ lastSub = [p \in Panes |-> 0]
    /\ lastWd = [p \in Panes |-> 0]
    /\ live = [p \in Panes |-> "none"]
    /\ visible = [p \in Panes |-> {}]
    /\ slots = [p \in Panes |-> {}]
    /\ lock = [p \in Panes |-> 0]
    /\ edge = [p \in Panes |-> NoEdge]
    /\ dupFlag = FALSE
    /\ focusFlag = FALSE
    /\ sameGroupFlag = FALSE
    /\ suppressedFlag = FALSE
    /\ badClose = FALSE

\* deliverDesktopNotification in window w: cmd_notification_dispatch is invoked in the caller's
\* turn, which stamps the fence sequence; the chain keeps a step waiting on it.
IssueDispatch(w, p, c) ==
    /\ sent' = [sent EXCEPT ![w][p] = @ + 1]
    /\ nextSeq' = nextSeq + 1
    /\ ops' = ops \cup {[k |-> "D", p |-> p, s |-> nextSeq, ph |-> "issued", c |-> c]}
    /\ chain' = [chain EXCEPT ![w][p] = Append(@, [k |-> "D", n |-> sent[w][p] + 1, s |-> nextSeq])]

Recall(p, s) == [k |-> "W", p |-> p, s |-> s, ph |-> "issued", c |-> "bell"]

\* withdrawForTarget in every window of ws: issued at once on an idle chain, else queued.
EnqueueWithdraw(ws, p) ==
    LET idle == {w \in ws : chain[w][p] = <<>>}
        order == CHOOSE f \in [idle -> 0..(Cardinality(idle) - 1)] :
                    \A a, b \in idle : a # b => f[a] # f[b]
    IN
    /\ chain' = [w \in Windows |->
                  IF w \in ws
                  THEN [chain[w] EXCEPT ![p] = Append(@, [k |-> "W", n |-> sent[w][p],
                                                        s |-> IF w \in idle
                                                              THEN nextSeq + order[w] ELSE 0])]
                  ELSE chain[w]]
    /\ nextSeq' = nextSeq + Cardinality(idle)
    /\ ops' = ops \cup {Recall(p, nextSeq + order[w]) : w \in idle}
    /\ UNCHANGED sent

----------------------------------------------------------------------------
\* Environment

\* handleAgentStateChange with a daemon group frame, in every window.
Frame(p, g, sup) ==
    LET prev == grp[p]
        left == prev \in Attention /\ g \notin Attention
        isEdge == g \in Attention /\ prev # g
        fires == isEdge /\ ~sup
        bellSup == bellAge[p] < 2
        focusedNow == {w \in Windows : focusedWin = w}
        gated == IF fires /\ ~bellSup THEN Windows \ focusedNow ELSE {}
        arm == IF g = "unread" THEN gated ELSE {}
        now == IF g = "needsYou" THEN {w \in gated : Gate(w, p)} ELSE {}
        notifying == arm # {} \/ now # {}
        owed == now # {} \/ (\E w \in arm : Gate(w, p))
    IN
    /\ Budget
    /\ grp' = [grp EXCEPT ![p] = g]
    /\ timer' = [timer EXCEPT ![p] = IF g # "unread" THEN {}
                                     ELSE IF fires THEN arm ELSE @]
    /\ complAge' = IF fires THEN [complAge EXCEPT ![p] = 0] ELSE complAge
    /\ IF left THEN EnqueueWithdraw(Windows, p)
       ELSE IF now # {} THEN IssueDispatch(CHOOSE w \in now : TRUE, p, g)
       ELSE UNCHANGED queueVars
    /\ edge' = [edge EXCEPT ![p] =
           IF fires
           THEN IF owed \/ arm # {}
                THEN [owed |-> IF owed THEN "owed" ELSE "none",
                      s |-> IF now # {} THEN nextSeq ELSE 0,
                      n |-> 0, c |-> g, a |-> arm, f |-> focusedNow, x |-> FALSE]
                ELSE NoEdge
           \* Leaving attention, or a non-unread frame cancelling the settle timer, retires
           \* the pending banner.
           ELSE IF left \/ (g # "unread" /\ timer[p] # {}) THEN NoEdge
           ELSE @]
    /\ dupFlag' = (dupFlag \/ (bellSup /\ notifying))
    /\ sameGroupFlag' = (sameGroupFlag \/ (prev = g /\ notifying))
    /\ suppressedFlag' = (suppressedFlag \/ (sup /\ notifying))
    /\ focusFlag' = (focusFlag \/ (\E w \in now : focusedWin = w))
    /\ UNCHANGED <<envVars, bellAge, fenceVars, badClose>>

\* handleTerminalBell. A throttled or suppressed bell changes nothing, so it is a stutter.
Bell(p) ==
    LET accept == bellAge[p] > 0 /\ timer[p] = {} /\ complAge[p] > 0
        now == IF accept THEN {w \in Windows : focusedWin # w /\ Gate(w, p)} ELSE {}
    IN
    /\ Budget
    /\ accept
    /\ bellAge' = [bellAge EXCEPT ![p] = 0]
    /\ IF now # {} THEN IssueDispatch(CHOOSE w \in now : TRUE, p, "bell")
       ELSE UNCHANGED queueVars
    /\ dupFlag' = (dupFlag \/ (now # {} /\ (timer[p] # {} \/ complAge[p] = 0)))
    /\ focusFlag' = (focusFlag \/ (\E w \in now : focusedWin = w))
    /\ UNCHANGED <<envVars, grp, complAge, timer, fenceVars, edge, sameGroupFlag,
                   suppressedFlag, badClose>>

\* The user acknowledges the pane in the focused window that holds it: withdrawForSession.
Ack(w, p) ==
    /\ focusedWin = w
    /\ Gate(w, p)
    /\ Budget
    /\ timer' = [timer EXCEPT ![p] = @ \ {w}]
    /\ EnqueueWithdraw({w}, p)
    /\ edge' = [edge EXCEPT ![p] = NoEdge]
    /\ UNCHANGED <<envVars, grp, bellAge, complAge, fenceVars, flagVars>>

Focus(w) ==
    /\ w # focusedWin
    /\ focusedWin' = w
    /\ UNCHANGED <<owner, moves, coordVars, queueVars, fenceVars, edge, flagVars>>

\* The session moves to another window's store (or to none) while things are pending.
MoveOwner(p, o) ==
    /\ moves < MaxMoves
    /\ o # owner[p]
    /\ owner' = [owner EXCEPT ![p] = o]
    /\ moves' = moves + 1
    /\ LET leader == IF o = NoWin THEN Primary ELSE o
           straddles == timer[p] # {} /\ timer[p] # edge[p].a
       IN edge' = IF straddles \/ leader \in edge[p].f
                  THEN [edge EXCEPT ![p].x = TRUE]
                  ELSE edge
    /\ UNCHANGED <<focusedWin, coordVars, queueVars, fenceVars, flagVars>>

----------------------------------------------------------------------------
\* Coordinator internals

\* Window w's settle timer fires; notify() re-checks focus and leadership.
Fire(w, p) ==
    /\ w \in timer[p]
    /\ complAge[p] = 2
    /\ timer' = [timer EXCEPT ![p] = @ \ {w}]
    /\ IF Gate(w, p) /\ focusedWin # w
       THEN /\ IssueDispatch(w, p, "unread")
            /\ edge' = [edge EXCEPT ![p] = IF @.s = 0 THEN [@ EXCEPT !.s = nextSeq] ELSE @]
            /\ focusFlag' = (focusFlag \/ focusedWin = w)
       ELSE /\ UNCHANGED <<queueVars, focusFlag>>
            /\ edge' = [edge EXCEPT ![p] = IF Gate(w, p) /\ @.owed = "owed" THEN NoEdge ELSE @]
    /\ UNCHANGED <<envVars, grp, bellAge, complAge, fenceVars, dupFlag, sameGroupFlag,
                   suppressedFlag, badClose>>

BellTick(p) ==
    /\ bellAge[p] < 2
    /\ bellAge' = [bellAge EXCEPT ![p] = @ + 1]
    /\ UNCHANGED <<envVars, grp, complAge, timer, queueVars, fenceVars, edge, flagVars>>

ComplTick(p) ==
    /\ complAge[p] < 2
    /\ complAge' = [complAge EXCEPT ![p] = IF timer[p] # {} THEN @ + 1 ELSE 2]
    /\ UNCHANGED <<envVars, grp, bellAge, timer, queueVars, fenceVars, edge, flagVars>>

OpDone(s) == ~\E o \in ops : o.s = s

\* enqueueForTarget: the head step runs once everything before it settled. A recall reaching the
\* head after a newer dispatch was counted is dropped: that dispatch is the recall.
ChainStep(w, p) ==
    /\ chain[w][p] # <<>>
    /\ LET h == Head(chain[w][p]) IN
       IF h.s = 0
       THEN IF sent[w][p] > h.n
            THEN /\ chain' = [chain EXCEPT ![w][p] = Tail(@)]
                 /\ UNCHANGED <<nextSeq, ops, edge>>
            ELSE /\ chain' = [chain EXCEPT ![w][p][1].s = nextSeq]
                 /\ nextSeq' = nextSeq + 1
                 /\ ops' = ops \cup {Recall(p, nextSeq)}
                 \* A recall that waited behind this window's own dispatch is stamped now, so it
                 \* also supersedes a newer dispatch another window has issued meanwhile.
                 /\ edge' = IF edge[p].s # 0 THEN [edge EXCEPT ![p].x = TRUE] ELSE edge
       ELSE /\ OpDone(h.s)
            /\ chain' = [chain EXCEPT ![w][p] = Tail(@)]
            /\ UNCHANGED <<nextSeq, ops, edge>>
    /\ UNCHANGED <<envVars, coordVars, sent, fenceVars, flagVars>>

----------------------------------------------------------------------------
\* Rust NotificationOrderFence on blocking threads, any completion order

LockFree(p) == ~DeliveryLock \/ lock[p] = 0

\* Any banner for the pane at least as new as the edge's dispatch discharges it: a later bell that
\* overtakes a not-yet-delivered completion is what the user sees instead. Only the edge's own
\* content counts towards duplicates.
Owes(p, o) == edge[p].owed # "none" /\ edge[p].s # 0 /\ o.s >= edge[p].s

\* dispatch_sequenced: watermark check, the claim of last_submitted_seq, then the check for an
\* identical banner already on screen.
Claim(o) ==
    /\ o.k = "D"
    /\ o.ph = "issued"
    /\ LockFree(o.p)
    /\ IF o.s <= Max(lastSub[o.p], lastWd[o.p])
       THEN /\ ops' = ops \ {o}
            /\ UNCHANGED <<lastSub, lock, edge>>
       ELSE /\ lastSub' = [lastSub EXCEPT ![o.p] = o.s]
            /\ IF live[o.p] = o.c
               THEN /\ ops' = ops \ {o}
                    /\ edge' = IF Owes(o.p, o) THEN [edge EXCEPT ![o.p].owed = "shown"] ELSE edge
                    /\ UNCHANGED lock
               ELSE /\ ops' = (ops \ {o}) \cup {[o EXCEPT !.ph = "claimed"]}
                    /\ lock' = IF DeliveryLock THEN [lock EXCEPT ![o.p] = o.s] ELSE lock
                    /\ UNCHANGED edge
    /\ UNCHANGED <<envVars, coordVars, sent, chain, nextSeq, lastWd, live, visible, slots, flagVars>>

\* submit_fenced (Linux): the waiter slot is registered before the banner is shown.
Register(o) ==
    /\ o.ph = "claimed"
    /\ slots' = [slots EXCEPT ![o.p] = @ \cup {[s |-> o.s, c |-> FALSE]}]
    /\ ops' = (ops \ {o}) \cup {[o EXCEPT !.ph = "registered"]}
    /\ UNCHANGED <<envVars, coordVars, sent, chain, nextSeq, lastSub, lastWd, live, visible, lock,
                   edge, flagVars>>

\* superseded() re-check, show(), and the cancel check after show().
Show(o) ==
    /\ o.ph = "registered"
    /\ LET cancelled == [s |-> o.s, c |-> TRUE] \in slots[o.p]
           superseded == lastWd[o.p] >= o.s
           shown == ~cancelled /\ ~superseded
       IN
       /\ slots' = [slots EXCEPT ![o.p] = {x \in @ : x.s # o.s}]
       /\ ops' = ops \ {o}
       /\ lock' = IF DeliveryLock THEN [lock EXCEPT ![o.p] = 0] ELSE lock
       /\ visible' = IF shown THEN [visible EXCEPT ![o.p] = @ \cup {o.s}] ELSE visible
       /\ live' = IF shown THEN [live EXCEPT ![o.p] = o.c] ELSE live
       /\ edge' = IF shown /\ Owes(o.p, o)
                  THEN [edge EXCEPT ![o.p].owed = "shown",
                                       ![o.p].n = IF o.c = edge[o.p].c THEN @ + 1 ELSE @]
                  ELSE edge
    /\ UNCHANGED <<envVars, coordVars, sent, chain, nextSeq, lastSub, lastWd, flagVars>>

\* backend.withdraw: closes the pane's banners and cancels its registered slots.
CloseBanners(p, s) ==
    /\ badClose' = (badClose \/ (\E b \in visible[p] : b > s) \/ (\E x \in slots[p] : x.s > s))
    /\ visible' = [visible EXCEPT ![p] = {}]
    /\ slots' = [slots EXCEPT ![p] = {[s |-> x.s, c |-> TRUE] : x \in @}]

\* withdraw_sequenced: a recall older than an accepted dispatch is dropped.
Settle(o) ==
    /\ o.k = "W"
    /\ o.ph = "issued"
    /\ LockFree(o.p)
    /\ IF lastSub[o.p] > o.s
       THEN /\ ops' = ops \ {o}
            /\ UNCHANGED <<lastWd, live, visible, slots, badClose>>
       ELSE /\ lastWd' = [lastWd EXCEPT ![o.p] = Max(@, o.s)]
            /\ live' = [live EXCEPT ![o.p] = "none"]
            /\ IF DeliveryLock
               THEN /\ ops' = ops \ {o}
                    /\ CloseBanners(o.p, o.s)
               ELSE /\ ops' = (ops \ {o}) \cup {[o EXCEPT !.ph = "settled"]}
                    /\ UNCHANGED <<visible, slots, badClose>>
    /\ UNCHANGED <<envVars, coordVars, sent, chain, nextSeq, lastSub, lock, edge, dupFlag,
                   focusFlag, sameGroupFlag, suppressedFlag>>

\* Without the delivery lock the backend call runs after the watermark lock is released.
Close(o) ==
    /\ o.ph = "settled"
    /\ ops' = ops \ {o}
    /\ CloseBanners(o.p, o.s)
    /\ UNCHANGED <<envVars, coordVars, sent, chain, nextSeq, lastSub, lastWd, live, lock, edge,
                   dupFlag, focusFlag, sameGroupFlag, suppressedFlag>>

RustStep == \E o \in ops : Claim(o) \/ Register(o) \/ Show(o) \/ Settle(o) \/ Close(o)

----------------------------------------------------------------------------

Env ==
    \/ \E p \in Panes, g \in Groups, sup \in BOOLEAN : Frame(p, g, sup)
    \/ \E p \in Panes : Bell(p)
    \/ \E w \in Windows, p \in Panes : Ack(w, p)
    \/ \E w \in Windows \cup {NoWin} : Focus(w)
    \/ \E p \in Panes, o \in Windows \cup {NoWin} : MoveOwner(p, o)

System ==
    \/ \E p \in Panes : BellTick(p) \/ ComplTick(p)
    \/ \E w \in Windows, p \in Panes : Fire(w, p) \/ ChainStep(w, p)
    \/ RustStep

Next == Env \/ System

\* Each window's timer and dispatch chain advance on their own, and queued blocking-thread
\* operations drain.
Fairness ==
    /\ \A p \in Panes : WF_vars(ComplTick(p))
    /\ \A w \in Windows, p \in Panes : WF_vars(Fire(w, p)) /\ WF_vars(ChainStep(w, p))
    /\ WF_vars(RustStep)

Spec == Init /\ [][Next]_vars /\ Fairness

----------------------------------------------------------------------------
\* Safety

\* After a withdrawal settles, no banner for an older (or equal) sequence is visible.
NoBannerAfterWithdraw == \A p \in Panes : \A s \in visible[p] : s > lastWd[p]

\* A recall never closes the banner of a dispatch newer than itself.
WithdrawNeverClosesNewer == ~badClose

\* One edge raises at most one banner, and a bell and an agent edge of one completion raise one.
NoDuplicatePerEdge ==
    /\ ~dupFlag
    /\ \A p \in Panes : edge[p].n <= 1

\* With several windows open, exactly one window passes the ownership gate at any instant.
SingleNotifier == \A p \in Panes : Cardinality({w \in Windows : Gate(w, p)}) = 1

NoBannerWhileFocused == ~focusFlag

NoNotifyOnSameGroup == ~sameGroupFlag

SuppressedRestoreSilent == ~suppressedFlag

\* Liveness: an edge into needsYou/unread while the leader is unfocused eventually has a banner,
\* unless retired by leaving attention, an acknowledgement, focus at fire time, or marked `x`.
NoMissedEdge ==
    \A p \in Panes : (edge[p].owed = "owed" /\ ~edge[p].x) ~> (edge[p].owed # "owed" \/ edge[p].x)

====
