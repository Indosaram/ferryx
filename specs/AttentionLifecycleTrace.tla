---- MODULE AttentionLifecycleTrace ----
(*
 * Trace validation for AttentionLifecycle against NDJSON traces emitted by
 * `crates/ferryx-notify` (`trace_export_attention_lifecycle`).
 *
 * Each step in the trace records ONLY raw action inputs and observed kernel
 * outputs/snapshots. This module steps the TLA+ state machine (`winFocused`,
 * `sessStatus`, `sessKind`, `sessBanner`, `bellShown`, `bellCooldown`,
 * `mailActive`, `approvalActive`, `curEpAlerts`) and checks all 7 invariants
 * directly against the observed outputs on every transition. `SessionMatchesModel` compares the
 * recorded session status and banner with the stepped model, so a transition the kernel skipped
 * is rejected at that step even when the badge still agrees.
 *)
EXTENDS Naturals, Integers, Sequences, FiniteSets, Json, IOUtils, TLC

Trace == ndJsonDeserialize(IOEnv.TRACE_PATH)

Put(f, k, v) == [x \in DOMAIN f \cup {k} |-> IF x = k THEN v ELSE f[x]]

ExpectedBadge(ss, sk, ma, aa, be, im) ==
    (IF ss = "active" /\ (sk # "bell" \/ be) THEN 1 ELSE 0)
    + (IF aa THEN 1 ELSE 0)
    + (IF im /\ ma THEN 1 ELSE 0)

VARIABLES
    pc,
    winFocused,
    sessStatus,
    sessKind,
    sessBanner,
    bellShown,
    bellCooldown,
    mailActive,
    approvalActive,
    curEpAlerts,
    viol

vars == <<pc, winFocused, sessStatus, sessKind, sessBanner, bellShown, bellCooldown,
          mailActive, approvalActive, curEpAlerts, viol>>

Init ==
    /\ pc = 1
    /\ winFocused = [w \in {} |-> FALSE]
    /\ sessStatus = "idle"
    /\ sessKind = "none"
    /\ sessBanner = FALSE
    /\ bellShown = FALSE
    /\ bellCooldown = FALSE
    /\ mailActive = FALSE
    /\ approvalActive = FALSE
    /\ curEpAlerts = 0
    /\ viol = [
        dup |-> FALSE,
        bell |-> FALSE,
        unfocused |-> FALSE,
        staleBanner |-> FALSE,
        badge |-> FALSE,
        captureGuard |-> FALSE,
        session |-> FALSE
       ]

ApplyEvent(e) ==
    /\ e.step = pc
    /\ pc' = pc + 1
    /\ LET winKnown == "window" \in DOMAIN e /\ e.window \in DOMAIN winFocused
           winIsFocused == winKnown /\ winFocused[e.window]
           nextWinFocused ==
               CASE e.event = "focus" -> Put(winFocused, e.window, TRUE)
                 [] e.event = "blur" -> Put(winFocused, e.window, FALSE)
                 [] OTHER -> winFocused
           coalesce == bellCooldown /\ bellShown
           \* Nothing a dead session reports later changes its item.
           ev == IF sessKind = "sessionDied"
                    /\ e.event \in {"agentCompleted", "agentNeedsYou", "resumeWorking", "sessionExited"}
                 THEN "ignored" ELSE e.event
           nextSessStatus ==
               CASE ev = "observe" ->
                       IF winIsFocused /\ e.observed /\ sessStatus \in {"pending", "active"}
                       THEN "acked" ELSE sessStatus
                 [] ev = "bell" ->
                       IF e.bellEnabled /\ ~e.observed /\ sessStatus = "idle"
                       THEN "active" ELSE sessStatus
                 [] ev = "agentCompleted" ->
                       IF e.observed THEN "acked"
                       ELSE IF coalesce THEN "active"
                       ELSE "pending"
                 [] ev = "agentNeedsYou" ->
                       IF e.observed THEN "acked" ELSE "active"
                 [] ev = "settleTick" ->
                       IF sessStatus = "pending"
                       THEN (IF e.observed THEN "acked" ELSE "active")
                       ELSE sessStatus
                 [] ev = "snooze" ->
                       IF sessStatus \in {"pending", "active"} THEN "snoozed" ELSE sessStatus
                 [] ev = "snoozeTick" ->
                       IF sessStatus = "snoozed"
                       THEN (IF e.observed THEN "acked" ELSE "active")
                       ELSE sessStatus
                 [] ev = "ack" -> "acked"
                 [] ev = "resumeWorking" -> "idle"
                 [] ev = "sessionExited" -> IF e.observed THEN "acked" ELSE "active"
                 [] OTHER -> sessStatus
           nextSessKind ==
               CASE ev = "bell" ->
                       IF e.bellEnabled /\ ~e.observed /\ sessStatus = "idle"
                       THEN "bell" ELSE sessKind
                 [] ev = "agentCompleted" -> "completed"
                 [] ev = "agentNeedsYou" -> "needsYou"
                 [] ev = "resumeWorking" -> "none"
                 [] ev = "sessionExited" -> "sessionDied"
                 [] OTHER -> sessKind
           nextSessBanner ==
               CASE ev = "observe" ->
                       IF winIsFocused /\ e.observed /\ sessStatus \in {"pending", "active"}
                       THEN FALSE ELSE sessBanner
                 [] ev = "bell" ->
                       IF e.bellEnabled /\ ~e.observed /\ sessStatus = "idle"
                       THEN TRUE ELSE sessBanner
                 [] ev = "agentCompleted" ->
                       IF e.observed THEN FALSE ELSE coalesce
                 [] ev = "agentNeedsYou" -> ~e.observed
                 [] ev = "settleTick" ->
                       IF sessStatus = "pending" THEN ~e.observed ELSE sessBanner
                 [] ev = "snooze" -> FALSE
                 [] ev = "snoozeTick" ->
                       IF sessStatus = "snoozed"
                       THEN (~e.observed /\ (sessKind # "bell" \/ e.bellEnabled))
                       ELSE sessBanner
                 [] ev = "ack" -> FALSE
                 [] ev = "resumeWorking" -> FALSE
                 [] ev = "sessionExited" -> ~e.observed
                 [] OTHER -> sessBanner
           nextBellShown ==
               CASE ev = "bell" ->
                       IF e.bellEnabled /\ ~e.observed /\ sessStatus = "idle"
                       THEN TRUE ELSE bellShown
                 [] ev = "observe" ->
                       IF winIsFocused /\ e.observed /\ sessStatus \in {"pending", "active"}
                       THEN FALSE ELSE bellShown
                 [] ev \in {"agentCompleted", "agentNeedsYou", "snooze", "ack", "resumeWorking",
                              "sessionExited"} -> FALSE
                 [] OTHER -> bellShown
           nextBellCooldown ==
               CASE ev = "bell" ->
                       IF e.bellEnabled /\ ~e.observed /\ sessStatus = "idle"
                       THEN TRUE ELSE bellCooldown
                 [] OTHER -> bellCooldown
           nextMail ==
               CASE e.event = "mailSubmit" -> TRUE
                 [] e.event = "mailAck" -> FALSE
                 [] OTHER -> mailActive
           nextApproval ==
               CASE e.event = "approvalSubmit" -> TRUE
                 [] e.event = "approvalResolve" -> FALSE
                 [] OTHER -> approvalActive
           nextEpAlerts ==
               CASE ev = "agentCompleted" -> IF ~e.observed /\ coalesce THEN e.emittedBanners ELSE 0
                 [] ev = "agentNeedsYou" -> e.emittedBanners
                 [] ev = "settleTick" ->
                       IF sessStatus \in {"pending", "active"}
                       THEN curEpAlerts + e.emittedBanners
                       ELSE curEpAlerts
                 [] OTHER -> curEpAlerts
           expectedBadge ==
               ExpectedBadge(nextSessStatus, nextSessKind, nextMail, nextApproval, e.bellEnabled, e.includeMail)
           dupHit ==
               \/ nextEpAlerts > 1
               \/ (e.event \in {"agentCompleted", "agentNeedsYou", "settleTick", "sessionExited"}
                   /\ e.emittedBanners > 1)
               \/ (ev = "ignored" /\ e.emittedBanners > 0)
           bellHit ==
               \/ (e.event = "bell" /\ ~e.bellEnabled /\ (e.emittedBanners > 0 \/ e.emittedSound \/ e.sessionBannerShown))
               \/ (ev = "agentNeedsYou" /\ ~e.bellEnabled /\ ~e.observed /\ e.emittedBanners = 0)
               \/ (e.event = "settleTick" /\ sessStatus = "pending" /\ ~e.bellEnabled /\ ~e.observed
                   /\ (e.emittedBanners = 0 \/ ~e.emittedSound))
           unfocusedHit ==
               e.event = "observe" /\ ~winIsFocused
               /\ (("sessionStatus" \in DOMAIN e /\ e.sessionStatus = "acked") \/ e.withdrawnBanners > 0)
           staleHit ==
               nextSessStatus = "acked"
               /\ (e.sessionBannerShown \/ (sessBanner /\ e.withdrawnBanners = 0))
           badgeHit ==
               e.badgeCount # expectedBadge
           guardHit ==
               (e.screenCaptured \/ e.privacySilence) /\ e.pushEmitted
           \* Leaves out what the unfocused and stale flags already report.
           sessionHit ==
               /\ e.event \in {"observe", "bell", "agentCompleted", "agentNeedsYou", "settleTick",
                              "snooze", "snoozeTick", "ack", "resumeWorking", "sessionExited"}
               /\ ~unfocusedHit /\ ~staleHit
               /\ \/ e.sessionStatus # (IF nextSessStatus = "idle" THEN "none" ELSE nextSessStatus)
                  \/ e.sessionBannerShown # nextSessBanner
       IN
       /\ winFocused' = nextWinFocused
       /\ sessStatus' = nextSessStatus
       /\ sessKind' = nextSessKind
       /\ sessBanner' = nextSessBanner
       /\ bellShown' = nextBellShown
       /\ bellCooldown' = nextBellCooldown
       /\ mailActive' = nextMail
       /\ approvalActive' = nextApproval
       /\ curEpAlerts' = nextEpAlerts
       /\ viol' = [
            dup |-> viol.dup \/ dupHit,
            bell |-> viol.bell \/ bellHit,
            unfocused |-> viol.unfocused \/ unfocusedHit,
            staleBanner |-> viol.staleBanner \/ staleHit,
            badge |-> viol.badge \/ badgeHit,
            captureGuard |-> viol.captureGuard \/ guardHit,
            session |-> viol.session \/ sessionHit
          ]

Next ==
    IF pc <= Len(Trace) THEN
        ApplyEvent(Trace[pc])
    ELSE
        UNCHANGED vars

Spec == Init /\ [][Next]_vars

NoDuplicateAlertPerEpisode == ~viol.dup
NoBellSilencingAgentWhenBellOff == ~viol.bell
NoAutoAckWhenUnfocused == ~viol.unfocused
NoStaleBannerAfterAck == ~viol.staleBanner
BadgeMatchesSnapshot == ~viol.badge
CaptureGuardSuppressesAllPushKinds == ~viol.captureGuard
SessionMatchesModel == ~viol.session

====
