---- MODULE NotificationDelivery ----
(*
 * Ferryx formal model for agent/bell notification delivery.
 *
 * Mirrors:
 *   - ui/src/lib/notificationCoordinator.ts (NotificationCoordinator), one per window:
 *       handleAgentStateChange: group edges, the DONE_SETTLE_MS settle timer armed in every
 *       window and leadership asked when it fires, bell/agent suppression, leaving attention
 *       withdraws the banner; handleTerminalBell: throttle and suppression;
 *       deliverDesktopNotification / withdrawForTarget: both invoke in the caller's turn;
 *   - ui/src/lib/notificationLeader.ts shouldNotifyForSession, over an owner that moves;
 *   - src-tauri/src/notification/service.rs NotificationOrderFence + dispatch_sequenced /
 *     withdraw_sequenced: intents ordered by the page's own count, else by arrival, with
 *     command futures polled in any order, the two watermarks,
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
 *   - The owner may move MaxMoves times. NoMissedEdge skips (`x`) only a move that hands
 *     leadership to a window that already fired while the old leader had not, or to the window
 *     that was focused at the edge (suppressed by design: the user was looking).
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

\* What "later" means to the user: a page's own count within it, arrival across pages.
Later(a, b) == IF a.w = b.w THEN a.r > b.r ELSE a.q > b.q

\* Intent::newer_than in service.rs.
Newer(a, b) == IF a.w = b.w THEN a.r > b.r ELSE a.q > b.q

NoIntent == [w |-> NoWin, r |-> 0, q |-> 0]
Id(o) == [w |-> o.w, r |-> o.r, q |-> o.q]
NoEdge == [owed |-> "none", s |-> 0, n |-> 0, c |-> "bell", a |-> {}, f |-> {}, x |-> FALSE]

VARIABLES
    owner,          \* [Panes -> Windows \cup {NoWin}]: the window whose store holds the pane
    moves,
    focusedWin,     \* Windows \cup {NoWin}: the OS-focused Ferryx window
    grp,            \* [Panes -> Groups]: coordinator lastGroup
    bellAge,        \* [Panes -> 0..2]
    complAge,       \* [Panes -> 0..2]
    timer,          \* [Panes -> SUBSET Windows]: windows with a settle timer armed
    nextSeq,        \* NotificationOrderFence.next_seq
    ops,            \* in-flight operations; q is the poll order of its command, 0 = not polled
    polls,          \* commands arrived at the backend so far (the fence's arrival counter)
    pseq,           \* [Windows -> Nat]: each page's own count of intents, unrelated across pages
    lost,           \* a dispatch was dropped with nothing newer to justify it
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
queueVars == <<nextSeq, ops>>
fenceVars == <<lastSub, lastWd, live, visible, slots, lock>>
flagVars == <<dupFlag, focusFlag, sameGroupFlag, suppressedFlag, badClose>>
vars == <<envVars, coordVars, queueVars, polls, pseq, lost, fenceVars, edge, flagVars>>

\* notificationLeader.ts shouldNotifyForSession for window w:
\*   ownsSession || (isPrimary && !claimedByOtherWindow)
Gate(w, p) == owner[p] = w \/ (w = Primary /\ owner[p] \in {w, NoWin})

PendingAlloc == Cardinality(UNION {{<<w, p>> : w \in timer[p]} : p \in Panes})

Budget == nextSeq + PendingAlloc <= MaxSeq

TypeOK ==
    /\ owner \in [Panes -> Windows \cup {NoWin}]
    /\ moves \in 0..MaxMoves
    /\ focusedWin \in Windows \cup {NoWin}
    /\ grp \in [Panes -> Groups]
    /\ bellAge \in [Panes -> 0..2]
    /\ complAge \in [Panes -> 0..2]
    /\ timer \in [Panes -> SUBSET Windows]
    /\ nextSeq \in Nat \ {0}
    /\ DOMAIN lastSub = Panes
    /\ DOMAIN lastWd = Panes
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
    /\ nextSeq = 1
    /\ ops = {}
    /\ polls = 0
    \* The other page is far ahead of the primary's: only a cross-page comparison could care.
    /\ pseq = [w \in Windows |-> IF w = Primary THEN 0 ELSE 9]
    /\ lost = FALSE
    /\ lastSub = [p \in Panes |-> NoIntent]
    /\ lastWd = [p \in Panes |-> {}]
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
\* turn, which stamps the fence sequence; nothing else waits on it.
IssueDispatch(w, p, c) ==
    /\ nextSeq' = nextSeq + 1
    /\ ops' = ops \cup {[k |-> "D", p |-> p, s |-> nextSeq, ph |-> "issued", c |-> c, w |-> w, r |-> pseq[w] + 1, q |-> 0]}
    /\ pseq' = [pseq EXCEPT ![w] = @ + 1]

Recall(p, s, w) == [k |-> "W", p |-> p, s |-> s, ph |-> "issued", c |-> "bell", w |-> w,
                    r |-> pseq[w] + 1, q |-> 0]

\* withdrawForTarget in every window of ws: invoked, and so stamped, in the request's own turn.
EnqueueWithdraw(ws, p) ==
    LET order == CHOOSE f \in [ws -> 0..(Cardinality(ws) - 1)] :
                    \A a, b \in ws : a # b => f[a] # f[b]
    IN
    /\ nextSeq' = nextSeq + Cardinality(ws)
    /\ ops' = ops \cup {Recall(p, nextSeq + order[w], w) : w \in ws}
    /\ pseq' = [w \in Windows |-> IF w \in ws THEN pseq[w] + 1 ELSE pseq[w]]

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
       ELSE UNCHANGED <<queueVars, pseq>>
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
       ELSE UNCHANGED <<queueVars, pseq>>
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
    /\ UNCHANGED <<owner, moves, coordVars, queueVars, pseq, fenceVars, edge, flagVars>>

\* The session moves to another window's store (or to none) while things are pending.
MoveOwner(p, o) ==
    /\ moves < MaxMoves
    /\ o # owner[p]
    /\ owner' = [owner EXCEPT ![p] = o]
    /\ moves' = moves + 1
    /\ LET leader == IF o = NoWin THEN Primary ELSE o
           old == IF owner[p] = NoWin THEN Primary ELSE owner[p]
           \* The only loss: the new leader already fired (and was not leader then) while the old
           \* one has yet to fire. Production cannot reach it: App passes ownsSession: true, so
           \* every window holding the session passes the gate and none of this is consulted.
           straddles == old \in timer[p] /\ leader \in (edge[p].a \ timer[p])
       IN edge' = IF straddles \/ leader \in edge[p].f
                  THEN [edge EXCEPT ![p].x = TRUE]
                  ELSE edge
    /\ UNCHANGED <<focusedWin, coordVars, queueVars, pseq, fenceVars, flagVars>>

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
       ELSE /\ UNCHANGED <<queueVars, pseq, focusFlag>>
            /\ edge' = [edge EXCEPT ![p] = IF Gate(w, p) /\ @.owed = "owed" THEN NoEdge ELSE @]
    /\ UNCHANGED <<envVars, grp, bellAge, complAge, fenceVars, dupFlag, sameGroupFlag,
                   suppressedFlag, badClose>>

BellTick(p) ==
    /\ bellAge[p] < 2
    /\ bellAge' = [bellAge EXCEPT ![p] = @ + 1]
    /\ UNCHANGED <<envVars, grp, complAge, timer, queueVars, pseq, fenceVars, edge, flagVars>>

ComplTick(p) ==
    /\ complAge[p] < 2
    /\ complAge' = [complAge EXCEPT ![p] = IF timer[p] # {} THEN @ + 1 ELSE 2]
    /\ UNCHANGED <<envVars, grp, bellAge, timer, queueVars, pseq, fenceVars, edge, flagVars>>


----------------------------------------------------------------------------
\* Rust NotificationOrderFence on blocking threads, any completion order

LockFree(p) == ~DeliveryLock \/ lock[p] = 0

\* A command arrives when its future is first polled, in any order.
Poll(o) ==
    /\ o.q = 0
    /\ polls' = polls + 1
    /\ ops' = (ops \ {o}) \cup {[o EXCEPT !.q = polls + 1]}
    \* Across pages only arrival orders intents (no shared clock exists). So another window's
    \* command asked before the edge's dispatch but arriving after it wins; NoMissedEdge skips
    \* exactly that. The window is the delivery delay between two webviews' invocations.
    /\ edge' = IF \E d \in ops : d.p = o.p /\ d.s = edge[o.p].s /\ d.q # 0 /\ d.w # o.w /\ o.s < d.s
               THEN [edge EXCEPT ![o.p].x = TRUE]
               ELSE edge
    /\ UNCHANGED <<envVars, coordVars, nextSeq, pseq, lost, fenceVars, flagVars>>

Recalled(o) == \E x \in lastWd[o.p] : Newer(x, o)

\* Any banner for the pane at least as new as the edge's dispatch discharges it: a later bell that
\* overtakes a not-yet-delivered completion is what the user sees instead. Only the edge's own
\* content counts towards duplicates.
Owes(p, o) == edge[p].owed # "none" /\ edge[p].s # 0 /\ o.s >= edge[p].s

\* dispatch_sequenced: watermark check, the claim of last_submitted_seq, then the check for an
\* identical banner already on screen.
Claim(o) ==
    /\ o.k = "D"
    /\ o.ph = "issued" /\ o.q # 0
    /\ LockFree(o.p)
    /\ IF ~Newer(o, lastSub[o.p]) \/ Recalled(o)
       THEN /\ ops' = ops \ {o}
            /\ lost' = (lost \/ (~Later(lastSub[o.p], o) /\ ~\E x \in lastWd[o.p] : Later(x, o)))
            /\ UNCHANGED <<lastSub, lock, edge, visible>>
       ELSE /\ lastSub' = [lastSub EXCEPT ![o.p] = Id(o)]
            /\ UNCHANGED lost
            /\ IF live[o.p] = o.c
               THEN /\ ops' = ops \ {o}
                    \* The banner on screen now stands for this intent.
                    /\ visible' = [visible EXCEPT ![o.p] = IF @ = {} THEN @
                                   ELSE {[s |-> o.s, w |-> o.w, r |-> o.r, q |-> o.q]}]
                    /\ edge' = IF Owes(o.p, o) THEN [edge EXCEPT ![o.p].owed = "shown"] ELSE edge
                    /\ UNCHANGED lock
               ELSE /\ ops' = (ops \ {o}) \cup {[o EXCEPT !.ph = "claimed"]}
                    /\ lock' = IF DeliveryLock THEN [lock EXCEPT ![o.p] = o.s] ELSE lock
                    /\ UNCHANGED <<edge, visible>>
    /\ UNCHANGED <<envVars, coordVars, nextSeq, pseq, lastWd, live, slots, flagVars>>

\* submit_fenced (Linux): the waiter slot is registered before the banner is shown.
Register(o) ==
    /\ o.ph = "claimed"
    /\ slots' = [slots EXCEPT ![o.p] = @ \cup {[s |-> o.s, w |-> o.w, r |-> o.r, q |-> o.q, c |-> FALSE]}]
    /\ ops' = (ops \ {o}) \cup {[o EXCEPT !.ph = "registered"]}
    /\ UNCHANGED <<envVars, coordVars, nextSeq, pseq, lost, lastSub, lastWd, live, visible, lock,
                   edge, flagVars>>

\* A new banner replaces the pane's previous one (same target identifier). superseded() re-check, show(), and the cancel check after show().
Show(o) ==
    /\ o.ph = "registered"
    /\ LET cancelled == \E x \in slots[o.p] : x.s = o.s /\ x.c
           superseded == Recalled(o)
           shown == ~cancelled /\ ~superseded
       IN
       /\ slots' = [slots EXCEPT ![o.p] = {x \in @ : x.s # o.s}]
       /\ ops' = ops \ {o}
       /\ lock' = IF DeliveryLock THEN [lock EXCEPT ![o.p] = 0] ELSE lock
       /\ visible' = IF shown THEN [visible EXCEPT ![o.p] = {[s |-> o.s, w |-> o.w, r |-> o.r, q |-> o.q]}] ELSE visible
       /\ live' = IF shown THEN [live EXCEPT ![o.p] = o.c] ELSE live
       /\ edge' = IF shown /\ Owes(o.p, o)
                  THEN [edge EXCEPT ![o.p].owed = "shown",
                                       \* A duplicate is the same banner shown again while it is on screen. One
                                       \* that a late cross-window command removed or replaced is announced again.
                                       ![o.p].n = IF o.c # edge[o.p].c THEN @
                                                  ELSE IF live[o.p] # o.c THEN 1 ELSE @ + 1]
                  ELSE edge
    /\ UNCHANGED <<envVars, coordVars, nextSeq, pseq, lost, lastSub, lastWd, flagVars>>

\* backend.withdraw: closes the pane's banners and cancels its registered slots.
CloseBanners(p, o) ==
    /\ badClose' = (badClose \/ (\E b \in visible[p] : Later(b, o)) \/ (\E x \in slots[p] : Later(x, o)))
    /\ visible' = [visible EXCEPT ![p] = {}]
    /\ slots' = [slots EXCEPT ![p] = {[x EXCEPT !.c = TRUE] : x \in @}]

\* withdraw_sequenced: a recall older than an accepted dispatch is dropped.

\* The watermark uses the stamp; CloseBanners judges against the request (o.s).
Settle(o) ==
    /\ o.k = "W"
    /\ o.ph = "issued" /\ o.q # 0
    /\ LockFree(o.p)
    /\ lastWd' = [lastWd EXCEPT ![o.p] = @ \cup {Id(o)}]
    /\ IF Newer(lastSub[o.p], o)
       THEN /\ ops' = ops \ {o}
            /\ UNCHANGED <<live, visible, slots, badClose>>
       ELSE /\ live' = [live EXCEPT ![o.p] = "none"]
            /\ IF DeliveryLock
               THEN /\ ops' = ops \ {o}
                    /\ CloseBanners(o.p, o)
               ELSE /\ ops' = (ops \ {o}) \cup {[o EXCEPT !.ph = "settled"]}
                    /\ UNCHANGED <<visible, slots, badClose>>
    /\ UNCHANGED <<envVars, coordVars, nextSeq, pseq, lost, lastSub, lock, edge, dupFlag,
                   focusFlag, sameGroupFlag, suppressedFlag>>

\* Without the delivery lock the backend call runs after the watermark lock is released.
Close(o) ==
    /\ o.ph = "settled"
    /\ ops' = ops \ {o}
    /\ CloseBanners(o.p, o)
    /\ UNCHANGED <<envVars, coordVars, nextSeq, pseq, lost, lastSub, lastWd, live, lock, edge,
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
    \/ \E w \in Windows, p \in Panes : Fire(w, p)
    \/ RustStep

Next ==
    \/ \E o \in ops : Poll(o)
    \/ (Env /\ UNCHANGED <<polls, lost>>)
    \/ (\E p \in Panes : BellTick(p) \/ ComplTick(p)) /\ UNCHANGED <<polls, lost>>
    \/ (\E w \in Windows, p \in Panes : Fire(w, p)) /\ UNCHANGED <<polls, lost>>
    \/ RustStep /\ UNCHANGED polls

\* Each window's timer advances on their own, and queued blocking-thread
\* operations drain.
Fairness ==
    /\ \A p \in Panes : WF_vars(ComplTick(p) /\ UNCHANGED <<polls, lost>>)
    /\ \A w \in Windows, p \in Panes : WF_vars(Fire(w, p) /\ UNCHANGED <<polls, lost>>)
    /\ WF_vars(RustStep /\ UNCHANGED polls)
    /\ WF_vars(\E o \in ops : Poll(o))

Spec == Init /\ [][Next]_vars /\ Fairness

----------------------------------------------------------------------------
\* Safety

\* After a withdrawal settles, no banner for an older (or equal) sequence is visible.
NoBannerAfterWithdraw == \A p \in Panes : \A b \in visible[p] : ~\E x \in lastWd[p] : Later(x, b)

\* A dispatch is dropped only for something later than it.
NoNewDispatchDropped == ~lost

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
