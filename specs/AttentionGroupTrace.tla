---- MODULE AttentionGroupTrace ----
(*
 * Trace validation for AttentionGroup against NDJSON traces from two producers:
 *   - "daemon" events: crates/ferryx-hub/src/supervisor/panel_contract.rs tests drive the real
 *     attention_group / effective_attention_group.
 *   - "ui" events: ui/src/lib/attentionGroup.trace.test.ts drives the real
 *     attentionBySessionIdOf / withAttention / groupOf / summarizeActivities and
 *     effectiveAttentionGroup.
 *   - "reset" events start a new session in the same trace.
 * Every judgment is recomputed with the AttentionGroup operators and every invariant of the
 * model is checked on the emitted values.
 *)
EXTENDS Naturals, Integers, Sequences, Json, IOUtils, TLC

Trace == ndJsonDeserialize(IOEnv.TRACE_PATH)

AG == INSTANCE AttentionGroup
        WITH MaxEpisode <- 0, truth <- 0, snap <- 0, local <- 0, env <- 0, ghost <- 0

NoPrev == [group |-> "none", read |-> "unread", demand |-> "none", episode |-> 0,
           ownership |-> "owner"]

VARIABLES
    pc,
    prev,                  \* the last judged axes of this session
    uiReadEp,              \* the newest episode the UI received a read snapshot for
    mismatch,              \* an emitted judgment differs from the model's
    resurrected,
    staleLive,
    expiredWorking,
    oldSeenHid,
    supervisorNeedsYou,
    demandSlept,
    leftWithoutResolution

vars == <<pc, prev, uiReadEp, mismatch, resurrected, staleLive, expiredWorking, oldSeenHid,
          supervisorNeedsYou, demandSlept, leftWithoutResolution>>

flags == <<mismatch, resurrected, staleLive, expiredWorking, oldSeenHid, supervisorNeedsYou,
           demandSlept, leftWithoutResolution>>

Init ==
    /\ pc = 1
    /\ prev = NoPrev
    /\ uiReadEp = 0
    /\ mismatch = FALSE
    /\ resurrected = FALSE
    /\ staleLive = FALSE
    /\ expiredWorking = FALSE
    /\ oldSeenHid = FALSE
    /\ supervisorNeedsYou = FALSE
    /\ demandSlept = FALSE
    /\ leftWithoutResolution = FALSE

AxesOf(e) ==
    [demand |-> e.demand, activity |-> e.activity, completion |-> e.completion, read |-> e.read,
     ownership |-> e.ownership]

\* The daemon-side checks of one judged set of axes.
JudgedBad(e) ==
    \/ e.group # AG!GroupOf(AxesOf(e))
    \/ e.effective # AG!EffectiveOf(AxesOf(e), e.settled, e.snoozed)

LeftBad(e) ==
    /\ prev.group = "needsYou"
    /\ e.group # "needsYou"
    /\ ~(\/ e.read = "read"
         \/ e.demand = "none"
         \/ e.episode # prev.episode
         \/ e.ownership = "supervisor")

JudgeDaemon(e, judged) ==
    /\ supervisorNeedsYou' = (supervisorNeedsYou
                              \/ (judged /\ e.ownership = "supervisor" /\ e.group = "needsYou"))
    /\ demandSlept' = (demandSlept \/ (judged /\ e.demand # "none" /\ e.effective # "needsYou"))
    /\ leftWithoutResolution' = (leftWithoutResolution \/ (judged /\ LeftBad(e)))
    /\ prev' = IF judged
               THEN [group |-> e.group, read |-> e.read, demand |-> e.demand,
                     episode |-> e.episode, ownership |-> e.ownership]
               ELSE prev

ApplyDaemon(e) ==
    /\ mismatch' = (mismatch \/ JudgedBad(e))
    /\ JudgeDaemon(e, TRUE)
    /\ UNCHANGED <<uiReadEp, resurrected, staleLive, expiredWorking, oldSeenHid>>

ApplyUi(e) ==
    LET s == [present |-> e.snapPresent, group |-> e.group, read |-> e.read = "read",
              ep |-> e.episode, compl |-> e.compl, lease |-> e.leaseLive]
        l == [present |-> e.localPresent, source |-> e.localSource, state |-> e.localState,
              seen |-> e.localSeen, ep |-> e.localEp]
        staleAttention == e.stale /\ e.snapPresent
        readEp == IF e.snapPresent /\ e.read = "read" THEN e.episode ELSE uiReadEp
        summaryBad ==
            \/ e.sumWorking # AG!SumOf(e.shown, staleAttention, "working")
            \/ e.sumWaiting # AG!SumOf(e.shown, staleAttention, "needsYou")
            \/ e.sumDone # AG!SumOf(e.shown, staleAttention, "unread")
            \/ e.sumStale # (staleAttention /\ e.shown \in {"working", "needsYou"})
    IN
    /\ mismatch' = (mismatch
                    \/ e.shown # AG!ShownOf(s, l)
                    \/ summaryBad
                    \/ (e.snapPresent /\ JudgedBad(e)))
    /\ uiReadEp' = readEp
    /\ resurrected' = (resurrected \/ (readEp = e.truthEp /\ e.shown = "unread"))
    /\ staleLive' = (staleLive \/ (staleAttention /\ (e.sumWorking > 0 \/ e.sumWaiting > 0)))
    /\ expiredWorking' = (expiredWorking
                          \/ (/\ e.snapPresent /\ e.group = "working" /\ ~e.leaseLive
                              /\ e.shown = "working"
                              /\ ~(e.localPresent /\ e.localState = "working")))
    /\ oldSeenHid' = (oldSeenHid
                      \/ (/\ e.snapPresent /\ e.group = "seen" /\ AG!LiveLocal(l)
                          /\ ~AG!EpisodeMatchedRead(s, l)
                          /\ e.shown \notin {"working", "needsYou"}))
    /\ JudgeDaemon(e, e.snapPresent)

ApplyReset ==
    /\ prev' = NoPrev
    /\ uiReadEp' = 0
    /\ UNCHANGED flags

ApplyEvent(e) ==
    /\ e.step = pc
    /\ pc' = pc + 1
    /\ CASE e.kind = "daemon" -> ApplyDaemon(e)
         [] e.kind = "ui" -> ApplyUi(e)
         [] e.kind = "reset" -> ApplyReset

Next ==
    IF pc <= Len(Trace) THEN
        ApplyEvent(Trace[pc])
    ELSE
        UNCHANGED vars

Spec == Init /\ [][Next]_vars

JudgmentsMatchModel == ~mismatch
NoResurrectedSeen == ~resurrected
StaleNeverLive == ~staleLive
ExpiredLeaseNotWorking == ~expiredWorking
LocalWorkBeatsOldSeen == ~oldSeenHid
SupervisorOwnedNeverNeedsYou == ~supervisorNeedsYou
DemandWakes == ~demandSlept
NeedsYouLeavesOnlyByResolution == ~leftWithoutResolution

====
