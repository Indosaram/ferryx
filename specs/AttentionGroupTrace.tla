---- MODULE AttentionGroupTrace ----
(*
 * Trace validation for AttentionGroup against NDJSON traces from two producers:
 *   - "daemon" events: crates/ferryx-hub/src/supervisor/panel_contract.rs drives the real
 *     attention_group / effective_attention_group.
 *   - "ui" events: ui/src/lib/attentionGroup.trace.test.ts drives the desktop store path:
 *     sessionStatusStore apply + derive -> workspaceStore attentionBySessionIdFor ->
 *     withAttention -> groupOf -> summarizeActivities.
 *   - "reset" starts a new session.
 * Every judgment is recomputed with the AttentionGroup operators. Each invariant has its own
 * flag; the cfg lists JudgmentsMatchModel last so a violation names the specific invariant.
 *)
EXTENDS Naturals, Integers, Sequences, Json, IOUtils, TLC

Trace == ndJsonDeserialize(IOEnv.TRACE_PATH)

AG == INSTANCE AttentionGroup
        WITH MaxEpisode <- 0, MaxStamp <- 0, truth <- 0, clock <- 0, inflight <- 0, snap <- 0,
             local <- 0, acked <- 0, env <- 0, ghost <- 0

NoPrev == [group |-> "none", read |-> "unread", demand |-> "none", episode |-> 0,
           ownership |-> "owner"]

VARIABLES pc, prev, uiReadEp, held, flags

vars == <<pc, prev, uiReadEp, held, flags>>

Names == {"mismatch", "resurrected", "staleLive", "summary", "expiredWorking", "oldSeenHid",
          "staleUnfollowed", "supervisorPinged",
          "supervisorNeedsYou", "demandSlept", "triage", "runningNotWorking", "staleAccepted",
          "leftWithoutResolution"}

Init ==
    /\ pc = 1
    /\ prev = NoPrev
    /\ uiReadEp = 0
    /\ held = 0
    /\ flags = [n \in Names |-> FALSE]

AxesOf(e) ==
    [demand |-> e.demand, activity |-> e.activity, completion |-> e.completion, read |-> e.read,
     ownership |-> e.ownership]

LeftBad(e) ==
    /\ prev.group = "needsYou"
    /\ e.group # "needsYou"
    /\ ~(\/ e.read = "read" \/ e.demand = "none" \/ e.episode # prev.episode
         \/ e.ownership = "supervisor")

\* What the daemon-side invariants say about one judged set of axes.
DaemonFlags(e) ==
    [mismatch |-> e.group # AG!GroupOf(AxesOf(e))
                  \/ e.effective # AG!EffectiveOf(AxesOf(e), e.settled, e.snoozed),
     supervisorNeedsYou |-> e.ownership = "supervisor" /\ e.group = "needsYou",
     demandSlept |-> e.demand # "none" /\ e.effective # "needsYou",
     triage |-> e.demand = "none"
                /\ e.effective # IF e.group = "unread" /\ (e.settled \/ e.snoozed)
                                 THEN "seen" ELSE e.group,
     runningNotWorking |-> e.activity = "working" /\ e.ownership # "supervisor"
                           /\ e.demand = "none" /\ e.group # "working",
     leftWithoutResolution |-> LeftBad(e)]

Raise(f, new) == [n \in Names |-> f[n] \/ (n \in DOMAIN new /\ new[n])]

Judged(e) == [group |-> e.group, read |-> e.read, demand |-> e.demand, episode |-> e.episode,
              ownership |-> e.ownership]

ApplyDaemon(e) ==
    /\ flags' = Raise(flags, DaemonFlags(e))
    /\ prev' = Judged(e)
    /\ UNCHANGED <<uiReadEp, held>>

ApplyUi(e) ==
    LET raw == [present |-> e.snapPresent, stamp |-> e.heldStamp, group |-> e.group,
                read |-> e.read = "read", ep |-> e.episode, compl |-> e.compl,
                lastSeenEp |-> 0, lease |-> e.lease, ownership |-> e.ownership]
        s == IF e.snapPresent THEN AG!DeriveOf(raw, e.acked) ELSE raw
        l == [present |-> e.localPresent, source |-> e.localSource, state |-> e.localState,
              seen |-> e.localSeen, ep |-> e.localEp, sinceEp |-> 0]
        shown == AG!ShownOf(s, l, e.covers)
        stale == e.stale /\ e.snapPresent
        fresh == e.stamp >= held
        readEp == IF fresh /\ e.read = "read" THEN e.episode ELSE uiReadEp
        sums == <<AG!SumOf(e.shown, stale, "working"), AG!SumOf(e.shown, stale, "needsYou"),
                  AG!SumOf(e.shown, stale, "unread")>>
        uiFlags ==
            [mismatch |-> e.shown # shown,
             resurrected |-> e.truthRead = "read" /\ (e.ackedTruth \/ readEp = e.truthEp)
                             /\ e.shown = "unread",
             staleLive |-> stale /\ (e.sumWorking > 0 \/ e.sumWaiting > 0),
             staleUnfollowed |->
                 e.snapPresent /\ e.stamp > 0 /\ fresh /\ e.stale # e.frameStale,
             supervisorPinged |->
                 e.snapPresent /\ e.ownership = "supervisor" /\ ~AG!LiveLocal(l)
                 /\ e.shown \notin {"working", "seen"},
             summary |-> ~stale /\ <<e.sumWorking, e.sumWaiting, e.sumDone>> # sums,
             expiredWorking |-> e.snapPresent /\ e.lease = "expired" /\ e.shown = "working"
                                /\ ~(e.localPresent /\ e.localState = "working"),
             oldSeenHid |->
                 \/ (AG!LiveLocal(l) /\ l.state = "working"
                     /\ s.group \notin {"needsYou", "unread"} /\ e.shown # "working")
                 \/ (e.snapPresent /\ s.group = "seen" /\ AG!LiveLocal(l)
                     /\ ~AG!MatchedRead(s, l, e.covers)
                     /\ e.shown \notin {"working", "needsYou"}),
             staleAccepted |->
                 \/ e.heldStamp < held
                 \/ (e.stamp > 0 /\ fresh /\ e.heldStamp # e.stamp)
                 \/ ((e.stamp = 0 \/ ~fresh) /\ e.heldStamp # held)]
    IN
    /\ flags' = Raise(Raise(flags, uiFlags), IF e.snapPresent THEN DaemonFlags(e) ELSE <<>>)
    /\ uiReadEp' = readEp
    /\ held' = e.heldStamp
    /\ prev' = IF e.snapPresent THEN Judged(e) ELSE prev

ApplyReset ==
    /\ prev' = NoPrev
    /\ uiReadEp' = 0
    /\ held' = 0
    /\ UNCHANGED flags

ApplyEvent(e) ==
    /\ e.step = pc
    /\ pc' = pc + 1
    /\ CASE e.kind = "daemon" -> ApplyDaemon(e)
         [] e.kind = "ui" -> ApplyUi(e)
         [] e.kind = "reset" -> ApplyReset

Next == IF pc <= Len(Trace) THEN ApplyEvent(Trace[pc]) ELSE UNCHANGED vars

Spec == Init /\ [][Next]_vars

NoResurrectedSeen == ~flags.resurrected
StaleNeverLive == ~flags.staleLive
StaleFollowsHost == ~flags.staleUnfollowed
SupervisorSnapshotNeverPings == ~flags.supervisorPinged
SummaryMatchesModel == ~flags.summary
ExpiredLeaseNotWorking == ~flags.expiredWorking
LocalWorkBeatsOldSeen == ~flags.oldSeenHid
SupervisorOwnedNeverNeedsYou == ~flags.supervisorNeedsYou
DemandWakes == ~flags.demandSlept
TriageHidesOnlyUnread == ~flags.triage
RunningTurnIsWorking == ~flags.runningNotWorking
NoStaleFrameAccepted == ~flags.staleAccepted
NeedsYouLeavesOnlyByResolution == ~flags.leftWithoutResolution
JudgmentsMatchModel == ~flags.mismatch

====
