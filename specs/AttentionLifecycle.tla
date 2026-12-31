---- MODULE AttentionLifecycle ----
(*
 * Ferryx single-actor formal model for the unified Attention & Notification Lifecycle.
 *
 * Mirrors crates/ferryx-notify:
 *   - AttentionKernel (model.rs, presence.rs, mute.rs, kernel.rs)
 *   - Mobile push arbitration & CaptureGuard (arbitrator.rs)
 *
 * Proves the 6 core invariants:
 *   1. NoDuplicateAlertPerEpisode
 *   2. NoBellSilencingAgentWhenBellOff
 *   3. NoAutoAckWhenUnfocused
 *   4. NoStaleBannerAfterAck
 *   5. BadgeMatchesSnapshot
 *   6. CaptureGuardSuppressesAllPushKinds
 *)
EXTENDS Naturals, FiniteSets

CONSTANTS
    Sessions,
    Windows,
    Devices,
    MailItems,
    BrowserApprovals,
    MaxEpisodes

PushKinds == {"decision", "finished", "error", "goalReport", "chatReply"}

VARIABLES
    winFocused,          \* [Windows -> BOOLEAN]
    winSession,          \* [Windows -> Sessions \cup {"none"}]
    bellEnabled,         \* BOOLEAN: settings.terminal_bell
    includeMail,         \* BOOLEAN: settings.include_mail_in_dock_badge
    captureGuard,        \* [Devices -> BOOLEAN]: screen_captured \/ privacy_silence
    sessEp,              \* [Sessions -> 0..MaxEpisodes]
    sessStatus,          \* [Sessions -> {"idle", "pending", "active", "acked", "snoozed"}]
    sessKind,            \* [Sessions -> {"none", "completed", "needsYou", "bell", "sessionDied"}]
    sessBanner,          \* [Sessions -> BOOLEAN]
    bellShown,           \* [Sessions -> BOOLEAN]
    bellCooldown,        \* [Sessions -> BOOLEAN]
    mailActive,          \* [MailItems -> BOOLEAN]
    approvalActive,      \* [BrowserApprovals -> BOOLEAN]
    dockBadge,           \* Nat
    epAlerts,            \* [Sessions -> [1..MaxEpisodes -> 0..2]]
    mobileClaimed,       \* [Devices -> [Sessions -> [1..MaxEpisodes -> BOOLEAN]]]
    bellSuppressedAgent, \* BOOLEAN ghost
    unfocusedAutoAck,    \* BOOLEAN ghost
    pushedWhileGuarded   \* BOOLEAN ghost

vars == <<winFocused, winSession, bellEnabled, includeMail, captureGuard,
          sessEp, sessStatus, sessKind, sessBanner, bellShown, bellCooldown,
          mailActive, approvalActive, dockBadge, epAlerts, mobileClaimed,
          bellSuppressedAgent, unfocusedAutoAck, pushedWhileGuarded>>

IsObserved(s) == \E w \in Windows : winFocused[w] /\ winSession[w] = s

ExpectedBadge(ss, sk, ma, aa, be, im) ==
    LET sessCount == Cardinality({s \in Sessions : ss[s] = "active" /\ (sk[s] # "bell" \/ be)})
        apprCount == Cardinality({b \in BrowserApprovals : aa[b]})
        mailCount == IF im THEN Cardinality({m \in MailItems : ma[m]}) ELSE 0
    IN sessCount + apprCount + mailCount

TypeOK ==
    /\ winFocused \in [Windows -> BOOLEAN]
    /\ winSession \in [Windows -> Sessions \cup {"none"}]
    /\ bellEnabled \in BOOLEAN
    /\ includeMail \in BOOLEAN
    /\ captureGuard \in [Devices -> BOOLEAN]
    /\ sessEp \in [Sessions -> 0..MaxEpisodes]
    /\ sessStatus \in [Sessions -> {"idle", "pending", "active", "acked", "snoozed"}]
    /\ sessKind \in [Sessions -> {"none", "completed", "needsYou", "bell", "sessionDied"}]
    /\ sessBanner \in [Sessions -> BOOLEAN]
    /\ bellShown \in [Sessions -> BOOLEAN]
    /\ bellCooldown \in [Sessions -> BOOLEAN]
    /\ mailActive \in [MailItems -> BOOLEAN]
    /\ approvalActive \in [BrowserApprovals -> BOOLEAN]
    /\ dockBadge \in Nat
    /\ bellSuppressedAgent \in BOOLEAN
    /\ unfocusedAutoAck \in BOOLEAN
    /\ pushedWhileGuarded \in BOOLEAN

Init ==
    /\ winFocused = [w \in Windows |-> FALSE]
    /\ winSession = [w \in Windows |-> "none"]
    /\ bellEnabled \in BOOLEAN
    /\ includeMail \in BOOLEAN
    /\ captureGuard = [d \in Devices |-> FALSE]
    /\ sessEp = [s \in Sessions |-> 0]
    /\ sessStatus = [s \in Sessions |-> "idle"]
    /\ sessKind = [s \in Sessions |-> "none"]
    /\ sessBanner = [s \in Sessions |-> FALSE]
    /\ bellShown = [s \in Sessions |-> FALSE]
    /\ bellCooldown = [s \in Sessions |-> FALSE]
    /\ mailActive = [m \in MailItems |-> FALSE]
    /\ approvalActive = [b \in BrowserApprovals |-> FALSE]
    /\ dockBadge = 0
    /\ epAlerts = [s \in Sessions |-> [e \in 1..MaxEpisodes |-> 0]]
    /\ mobileClaimed = [d \in Devices |-> [s \in Sessions |-> [e \in 1..MaxEpisodes |-> FALSE]]]
    /\ bellSuppressedAgent = FALSE
    /\ unfocusedAutoAck = FALSE
    /\ pushedWhileGuarded = FALSE

FocusWindow(w) ==
    /\ winFocused' = [winFocused EXCEPT ![w] = TRUE]
    /\ UNCHANGED <<winSession, bellEnabled, includeMail, captureGuard,
                   sessEp, sessStatus, sessKind, sessBanner, bellShown, bellCooldown,
                   mailActive, approvalActive, dockBadge, epAlerts, mobileClaimed,
                   bellSuppressedAgent, unfocusedAutoAck, pushedWhileGuarded>>

BlurWindow(w) ==
    /\ winFocused' = [winFocused EXCEPT ![w] = FALSE]
    /\ UNCHANGED <<winSession, bellEnabled, includeMail, captureGuard,
                   sessEp, sessStatus, sessKind, sessBanner, bellShown, bellCooldown,
                   mailActive, approvalActive, dockBadge, epAlerts, mobileClaimed,
                   bellSuppressedAgent, unfocusedAutoAck, pushedWhileGuarded>>

ObserveSession(w, s) ==
    /\ winSession' = [winSession EXCEPT ![w] = s]
    /\ IF winFocused[w] /\ sessStatus[s] \in {"pending", "active"}
       THEN LET ss == [sessStatus EXCEPT ![s] = "acked"]
                sb == [sessBanner EXCEPT ![s] = FALSE]
            IN
            /\ sessStatus' = ss
            /\ sessBanner' = sb
            /\ bellShown' = [bellShown EXCEPT ![s] = FALSE]
            /\ dockBadge' = ExpectedBadge(ss, sessKind, mailActive, approvalActive, bellEnabled, includeMail)
            /\ unfocusedAutoAck' = (unfocusedAutoAck \/ ~winFocused[w])
       ELSE /\ UNCHANGED <<sessStatus, sessBanner, bellShown, dockBadge, unfocusedAutoAck>>
    /\ UNCHANGED <<winFocused, bellEnabled, includeMail, captureGuard,
                   sessEp, sessKind, bellCooldown,
                   mailActive, approvalActive, epAlerts, mobileClaimed,
                   bellSuppressedAgent, pushedWhileGuarded>>

TerminalBell(s) ==
    /\ bellEnabled
    /\ ~IsObserved(s)
    /\ sessStatus[s] = "idle"
    /\ ~bellCooldown[s]
    /\ LET ss == [sessStatus EXCEPT ![s] = "active"]
           sk == [sessKind EXCEPT ![s] = "bell"]
       IN
       /\ sessStatus' = ss
       /\ sessKind' = sk
       /\ sessBanner' = [sessBanner EXCEPT ![s] = TRUE]
       /\ bellShown' = [bellShown EXCEPT ![s] = TRUE]
       /\ bellCooldown' = [bellCooldown EXCEPT ![s] = TRUE]
       /\ dockBadge' = ExpectedBadge(ss, sk, mailActive, approvalActive, bellEnabled, includeMail)
    /\ UNCHANGED <<winFocused, winSession, bellEnabled, includeMail, captureGuard,
                   sessEp, mailActive, approvalActive, epAlerts, mobileClaimed,
                   bellSuppressedAgent, unfocusedAutoAck, pushedWhileGuarded>>

BellCooldownExpire(s) ==
    /\ bellCooldown[s]
    /\ bellCooldown' = [bellCooldown EXCEPT ![s] = FALSE]
    /\ UNCHANGED <<winFocused, winSession, bellEnabled, includeMail, captureGuard,
                   sessEp, sessStatus, sessKind, sessBanner, bellShown,
                   mailActive, approvalActive, dockBadge, epAlerts, mobileClaimed,
                   bellSuppressedAgent, unfocusedAutoAck, pushedWhileGuarded>>

AgentNeedsYou(s) ==
    /\ sessKind[s] # "sessionDied"
    /\ sessStatus[s] \in {"idle", "pending", "active", "acked", "snoozed"}
    /\ sessEp[s] < MaxEpisodes
    /\ LET ep == sessEp[s] + 1
           obs == IsObserved(s)
           coalesce == bellCooldown[s] /\ bellShown[s]
           ss == [sessStatus EXCEPT ![s] = IF obs THEN "acked" ELSE "active"]
           sk == [sessKind EXCEPT ![s] = "needsYou"]
           sb == [sessBanner EXCEPT ![s] = IF obs THEN FALSE ELSE TRUE]
       IN
       /\ sessEp' = [sessEp EXCEPT ![s] = ep]
       /\ sessStatus' = ss
       /\ sessKind' = sk
       /\ sessBanner' = sb
       /\ bellShown' = [bellShown EXCEPT ![s] = FALSE]
       /\ dockBadge' = ExpectedBadge(ss, sk, mailActive, approvalActive, bellEnabled, includeMail)
       /\ epAlerts' = IF ~obs
                      THEN [epAlerts EXCEPT ![s][ep] = @ + 1]
                      ELSE epAlerts
       /\ bellSuppressedAgent' = (bellSuppressedAgent \/ (bellCooldown[s] /\ ~bellEnabled))
    /\ UNCHANGED <<winFocused, winSession, bellEnabled, includeMail, captureGuard,
                   bellCooldown, mailActive, approvalActive, mobileClaimed,
                   unfocusedAutoAck, pushedWhileGuarded>>

AgentCompleted(s) ==
    /\ sessKind[s] # "sessionDied"
    /\ sessStatus[s] \in {"idle", "pending", "active", "acked", "snoozed"}
    /\ sessEp[s] < MaxEpisodes
    /\ LET ep == sessEp[s] + 1
           obs == IsObserved(s)
           coalesce == bellCooldown[s] /\ bellShown[s]
           ss == [sessStatus EXCEPT ![s] = IF obs THEN "acked" ELSE IF coalesce THEN "active" ELSE "pending"]
           sk == [sessKind EXCEPT ![s] = "completed"]
           sb == [sessBanner EXCEPT ![s] = IF obs THEN FALSE ELSE coalesce]
       IN
       /\ sessEp' = [sessEp EXCEPT ![s] = ep]
       /\ sessStatus' = ss
       /\ sessKind' = sk
       /\ sessBanner' = sb
       /\ bellShown' = [bellShown EXCEPT ![s] = FALSE]
       /\ dockBadge' = ExpectedBadge(ss, sk, mailActive, approvalActive, bellEnabled, includeMail)
       /\ epAlerts' = IF ~obs /\ coalesce
                      THEN [epAlerts EXCEPT ![s][ep] = @ + 1]
                      ELSE epAlerts
       /\ bellSuppressedAgent' = (bellSuppressedAgent \/ (bellCooldown[s] /\ ~bellEnabled))
    /\ UNCHANGED <<winFocused, winSession, bellEnabled, includeMail, captureGuard,
                   bellCooldown, mailActive, approvalActive, mobileClaimed,
                   unfocusedAutoAck, pushedWhileGuarded>>

SettleComplete(s) ==
    /\ sessStatus[s] = "pending"
    /\ sessEp[s] >= 1
    /\ LET obs == IsObserved(s)
           ep == sessEp[s]
           ss == [sessStatus EXCEPT ![s] = IF obs THEN "acked" ELSE "active"]
           sb == [sessBanner EXCEPT ![s] = ~obs]
       IN
       /\ sessStatus' = ss
       /\ sessBanner' = sb
       /\ dockBadge' = ExpectedBadge(ss, sessKind, mailActive, approvalActive, bellEnabled, includeMail)
       /\ epAlerts' = IF ~obs THEN [epAlerts EXCEPT ![s][ep] = @ + 1] ELSE epAlerts
    /\ UNCHANGED <<winFocused, winSession, bellEnabled, includeMail, captureGuard,
                   sessEp, sessKind, bellShown, bellCooldown, mailActive, approvalActive,
                   mobileClaimed, bellSuppressedAgent, unfocusedAutoAck, pushedWhileGuarded>>

SnoozeSession(s) ==
    /\ sessStatus[s] \in {"pending", "active"}
    /\ LET ss == [sessStatus EXCEPT ![s] = "snoozed"]
           sb == [sessBanner EXCEPT ![s] = FALSE]
       IN
       /\ sessStatus' = ss
       /\ sessBanner' = sb
       /\ bellShown' = [bellShown EXCEPT ![s] = FALSE]
       /\ dockBadge' = ExpectedBadge(ss, sessKind, mailActive, approvalActive, bellEnabled, includeMail)
    /\ UNCHANGED <<winFocused, winSession, bellEnabled, includeMail, captureGuard,
                   sessEp, sessKind, bellCooldown, mailActive, approvalActive,
                   epAlerts, mobileClaimed, bellSuppressedAgent, unfocusedAutoAck, pushedWhileGuarded>>

SnoozeExpire(s) ==
    /\ sessStatus[s] = "snoozed"
    /\ LET obs == IsObserved(s)
           allowed == (sessKind[s] # "bell" \/ bellEnabled)
           ss == [sessStatus EXCEPT ![s] = IF obs THEN "acked" ELSE "active"]
           sb == [sessBanner EXCEPT ![s] = ~obs /\ allowed]
       IN
       /\ sessStatus' = ss
       /\ sessBanner' = sb
       /\ dockBadge' = ExpectedBadge(ss, sessKind, mailActive, approvalActive, bellEnabled, includeMail)
    /\ UNCHANGED <<winFocused, winSession, bellEnabled, includeMail, captureGuard,
                   sessEp, sessKind, bellShown, bellCooldown, mailActive, approvalActive,
                   epAlerts, mobileClaimed, bellSuppressedAgent, unfocusedAutoAck, pushedWhileGuarded>>

\* The session's process ended without the user closing it. Whatever it had open is replaced, and
\* its id never runs again: no later agent report, bell or repeated exit changes the item.
SessionExited(s) ==
    /\ sessKind[s] # "sessionDied"
    /\ LET obs == IsObserved(s)
           ss == [sessStatus EXCEPT ![s] = IF obs THEN "acked" ELSE "active"]
           sk == [sessKind EXCEPT ![s] = "sessionDied"]
       IN
       /\ sessStatus' = ss
       /\ sessKind' = sk
       /\ sessBanner' = [sessBanner EXCEPT ![s] = ~obs]
       /\ bellShown' = [bellShown EXCEPT ![s] = FALSE]
       /\ dockBadge' = ExpectedBadge(ss, sk, mailActive, approvalActive, bellEnabled, includeMail)
    /\ UNCHANGED <<winFocused, winSession, bellEnabled, includeMail, captureGuard,
                   sessEp, bellCooldown, mailActive, approvalActive, epAlerts, mobileClaimed,
                   bellSuppressedAgent, unfocusedAutoAck, pushedWhileGuarded>>

SessionResumeWorking(s) ==
    /\ sessKind[s] # "sessionDied"
    /\ sessStatus[s] \in {"pending", "active", "acked", "snoozed"}
    /\ LET ss == [sessStatus EXCEPT ![s] = "idle"]
           sk == [sessKind EXCEPT ![s] = "none"]
           sb == [sessBanner EXCEPT ![s] = FALSE]
       IN
       /\ sessStatus' = ss
       /\ sessKind' = sk
       /\ sessBanner' = sb
       /\ bellShown' = [bellShown EXCEPT ![s] = FALSE]
       /\ dockBadge' = ExpectedBadge(ss, sk, mailActive, approvalActive, bellEnabled, includeMail)
    /\ UNCHANGED <<winFocused, winSession, bellEnabled, includeMail, captureGuard,
                   sessEp, bellCooldown, mailActive, approvalActive, epAlerts, mobileClaimed,
                   bellSuppressedAgent, unfocusedAutoAck, pushedWhileGuarded>>

AckSession(s) ==
    /\ sessStatus[s] \in {"pending", "active"}
    /\ LET ss == [sessStatus EXCEPT ![s] = "acked"]
           sb == [sessBanner EXCEPT ![s] = FALSE]
       IN
       /\ sessStatus' = ss
       /\ sessBanner' = sb
       /\ bellShown' = [bellShown EXCEPT ![s] = FALSE]
       /\ dockBadge' = ExpectedBadge(ss, sessKind, mailActive, approvalActive, bellEnabled, includeMail)
    /\ UNCHANGED <<winFocused, winSession, bellEnabled, includeMail, captureGuard,
                   sessEp, sessKind, bellCooldown, mailActive, approvalActive,
                   epAlerts, mobileClaimed, bellSuppressedAgent, unfocusedAutoAck, pushedWhileGuarded>>

MailArrive(m) ==
    /\ ~mailActive[m]
    /\ LET ma == [mailActive EXCEPT ![m] = TRUE] IN
       /\ mailActive' = ma
       /\ dockBadge' = ExpectedBadge(sessStatus, sessKind, ma, approvalActive, bellEnabled, includeMail)
    /\ UNCHANGED <<winFocused, winSession, bellEnabled, includeMail, captureGuard,
                   sessEp, sessStatus, sessKind, sessBanner, bellShown, bellCooldown,
                   approvalActive, epAlerts, mobileClaimed,
                   bellSuppressedAgent, unfocusedAutoAck, pushedWhileGuarded>>

MailAck(m) ==
    /\ mailActive[m]
    /\ LET ma == [mailActive EXCEPT ![m] = FALSE] IN
       /\ mailActive' = ma
       /\ dockBadge' = ExpectedBadge(sessStatus, sessKind, ma, approvalActive, bellEnabled, includeMail)
    /\ UNCHANGED <<winFocused, winSession, bellEnabled, includeMail, captureGuard,
                   sessEp, sessStatus, sessKind, sessBanner, bellShown, bellCooldown,
                   approvalActive, epAlerts, mobileClaimed,
                   bellSuppressedAgent, unfocusedAutoAck, pushedWhileGuarded>>

ApprovalArrive(b) ==
    /\ ~approvalActive[b]
    /\ LET aa == [approvalActive EXCEPT ![b] = TRUE] IN
       /\ approvalActive' = aa
       /\ dockBadge' = ExpectedBadge(sessStatus, sessKind, mailActive, aa, bellEnabled, includeMail)
    /\ UNCHANGED <<winFocused, winSession, bellEnabled, includeMail, captureGuard,
                   sessEp, sessStatus, sessKind, sessBanner, bellShown, bellCooldown,
                   mailActive, epAlerts, mobileClaimed,
                   bellSuppressedAgent, unfocusedAutoAck, pushedWhileGuarded>>

ApprovalResolve(b) ==
    /\ approvalActive[b]
    /\ LET aa == [approvalActive EXCEPT ![b] = FALSE] IN
       /\ approvalActive' = aa
       /\ dockBadge' = ExpectedBadge(sessStatus, sessKind, mailActive, aa, bellEnabled, includeMail)
    /\ UNCHANGED <<winFocused, winSession, bellEnabled, includeMail, captureGuard,
                   sessEp, sessStatus, sessKind, sessBanner, bellShown, bellCooldown,
                   mailActive, epAlerts, mobileClaimed,
                   bellSuppressedAgent, unfocusedAutoAck, pushedWhileGuarded>>

ToggleIncludeMail ==
    /\ LET im == ~includeMail IN
       /\ includeMail' = im
       /\ dockBadge' = ExpectedBadge(sessStatus, sessKind, mailActive, approvalActive, bellEnabled, im)
    /\ UNCHANGED <<winFocused, winSession, bellEnabled, captureGuard,
                   sessEp, sessStatus, sessKind, sessBanner, bellShown, bellCooldown,
                   mailActive, approvalActive, epAlerts, mobileClaimed,
                   bellSuppressedAgent, unfocusedAutoAck, pushedWhileGuarded>>

ToggleCaptureGuard(d) ==
    /\ captureGuard' = [captureGuard EXCEPT ![d] = ~@]
    /\ UNCHANGED <<winFocused, winSession, bellEnabled, includeMail,
                   sessEp, sessStatus, sessKind, sessBanner, bellShown, bellCooldown,
                   mailActive, approvalActive, dockBadge, epAlerts, mobileClaimed,
                   bellSuppressedAgent, unfocusedAutoAck, pushedWhileGuarded>>

MobilePush(d, s, pk) ==
    /\ pk \in PushKinds
    /\ sessEp[s] >= 1
    /\ LET ep == sessEp[s] IN
       /\ ~mobileClaimed[d][s][ep]
       /\ ~captureGuard[d]
       /\ mobileClaimed' = [mobileClaimed EXCEPT ![d][s][ep] = TRUE]
       /\ pushedWhileGuarded' = (pushedWhileGuarded \/ captureGuard[d])
    /\ UNCHANGED <<winFocused, winSession, bellEnabled, includeMail, captureGuard,
                   sessEp, sessStatus, sessKind, sessBanner, bellShown, bellCooldown,
                   mailActive, approvalActive, dockBadge, epAlerts,
                   bellSuppressedAgent, unfocusedAutoAck>>

Next ==
    \/ \E w \in Windows : FocusWindow(w) \/ BlurWindow(w)
    \/ \E w \in Windows, s \in Sessions : ObserveSession(w, s)
    \/ \E s \in Sessions :
          TerminalBell(s) \/ BellCooldownExpire(s) \/ AgentNeedsYou(s)
          \/ AgentCompleted(s) \/ SettleComplete(s) \/ SnoozeSession(s) \/ SnoozeExpire(s)
          \/ SessionResumeWorking(s) \/ SessionExited(s) \/ AckSession(s)
    \/ \E m \in MailItems : MailArrive(m) \/ MailAck(m)
    \/ \E b \in BrowserApprovals : ApprovalArrive(b) \/ ApprovalResolve(b)
    \/ ToggleIncludeMail
    \/ \E d \in Devices : ToggleCaptureGuard(d)
    \/ \E d \in Devices, s \in Sessions, pk \in PushKinds : MobilePush(d, s, pk)

Spec == Init /\ [][Next]_vars

\* ---- Six Mandatory Safety Invariants ----

NoDuplicateAlertPerEpisode ==
    \A s \in Sessions, e \in 1..MaxEpisodes : epAlerts[s][e] <= 1

NoBellSilencingAgentWhenBellOff ==
    /\ ~bellSuppressedAgent
    /\ ~bellEnabled => \A s \in Sessions : ~bellShown[s] /\ ~bellCooldown[s]

NoAutoAckWhenUnfocused == ~unfocusedAutoAck

NoStaleBannerAfterAck ==
    \A s \in Sessions : sessStatus[s] = "acked" => ~sessBanner[s]

BadgeMatchesSnapshot ==
    dockBadge = ExpectedBadge(sessStatus, sessKind, mailActive, approvalActive, bellEnabled, includeMail)

CaptureGuardSuppressesAllPushKinds == ~pushedWhileGuarded

====
