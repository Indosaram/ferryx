---- MODULE BrowserTabHandoff ----
(*
 * Ferryx Browser Adoption Ack + Sign-In Handoff + Synced Tab Lifecycle model.
 * Mirrors:
 *   - src-tauri/src/browser/adoption.rs
 *   - crates/ferryx-browser/src/browser/sign_in_handoff.rs
 *   - crates/ferryx-browser/src/browser/webview_ready.rs
 *   - ui/src/lib/syncedTabBehavior.ts
 *   - ui/src/state/browserStore.ts
 *)
EXTENDS Naturals

VARIABLES
    \* Adoption ack + sign-in handoff variables (existing contract)
    waiterPresent,
    cliOutcome,
    guiDelivered,
    handoffTracked,
    seenIdp,
    completedCount,
    \* Synced tab lifecycle variables (Todo 14)
    tabKind,            \* "web" | "foreignLocalhost"
    originOnline,       \* BOOLEAN: whether originMachineId is online
    syncReceived,       \* BOOLEAN: synced tab has arrived from another machine
    userSelected,       \* BOOLEAN: user explicitly selected the tab on this machine
    localState,         \* "none" | "asleep" | "liveLocal" | "liveView" | "offlinePlaceholder" | "archived"
    sharedUrl,          \* 1..2: shared registry URL version
    liveUrl,            \* 0..2: URL currently loaded in local live webview (0 when not liveLocal)
    pendingNavBanner,   \* BOOLEAN: "Newer address from <machine>" banner shown on live tab
    forcedLiveNav,      \* BOOLEAN: witness flag - TRUE if a remote nav ever overwrote liveUrl
    protectedLive,      \* BOOLEAN: tab is visible, playing media, has unsaved input, or agent-driven
    remotelyClosedMark, \* BOOLEAN: "Closed on <machine>" banner keeping protected tab open
    evictedProtected,   \* BOOLEAN: witness flag - TRUE if remote close ever evicted a protected tab
    localTabId,         \* 1..2: current tabId (Undo after remote close must allocate a NEW tabId)
    reopenedSameId      \* BOOLEAN: witness flag - TRUE if Undo reused the closed tabId

handoffVars == <<waiterPresent, cliOutcome, guiDelivered, handoffTracked, seenIdp, completedCount>>
syncVars == <<
    tabKind,
    originOnline,
    syncReceived,
    userSelected,
    localState,
    sharedUrl,
    liveUrl,
    pendingNavBanner,
    forcedLiveNav,
    protectedLive,
    remotelyClosedMark,
    evictedProtected,
    localTabId,
    reopenedSameId
>>
vars == <<
    waiterPresent,
    cliOutcome,
    guiDelivered,
    handoffTracked,
    seenIdp,
    completedCount,
    tabKind,
    originOnline,
    syncReceived,
    userSelected,
    localState,
    sharedUrl,
    liveUrl,
    pendingNavBanner,
    forcedLiveNav,
    protectedLive,
    remotelyClosedMark,
    evictedProtected,
    localTabId,
    reopenedSameId
>>

Init ==
    /\ waiterPresent = TRUE
    /\ cliOutcome = "Pending"
    /\ guiDelivered = FALSE
    /\ handoffTracked = TRUE
    /\ seenIdp = FALSE
    /\ completedCount = 0
    /\ tabKind \in {"web", "foreignLocalhost"}
    /\ originOnline \in {TRUE, FALSE}
    /\ syncReceived = FALSE
    /\ userSelected = FALSE
    /\ localState = "none"
    /\ sharedUrl = 1
    /\ liveUrl = 0
    /\ pendingNavBanner = FALSE
    /\ forcedLiveNav = FALSE
    /\ protectedLive = FALSE
    /\ remotelyClosedMark = FALSE
    /\ evictedProtected = FALSE
    /\ localTabId = 1
    /\ reopenedSameId = FALSE

\* ---- Existing Adoption & Sign-In Handoff Actions ----

GuiResolve ==
    /\ waiterPresent
    /\ waiterPresent' = FALSE
    /\ guiDelivered' = TRUE
    /\ cliOutcome' = IF cliOutcome = "Pending" THEN "Adopted" ELSE cliOutcome
    /\ UNCHANGED <<handoffTracked, seenIdp, completedCount, syncVars>>

CliTimeout ==
    /\ cliOutcome = "Pending"
    /\ waiterPresent' = FALSE
    /\ cliOutcome' = "NoGuiAck"
    /\ UNCHANGED <<guiDelivered, handoffTracked, seenIdp, completedCount, syncVars>>

NavToIdp ==
    /\ handoffTracked
    /\ seenIdp' = TRUE
    /\ UNCHANGED <<waiterPresent, cliOutcome, guiDelivered, handoffTracked, completedCount, syncVars>>

NavToTarget ==
    /\ handoffTracked
    /\ IF seenIdp THEN
           /\ handoffTracked' = FALSE
           /\ completedCount' = completedCount + 1
       ELSE
           UNCHANGED <<handoffTracked, completedCount>>
    /\ UNCHANGED <<waiterPresent, cliOutcome, guiDelivered, seenIdp, syncVars>>

CloseHandoffTab ==
    /\ handoffTracked
    /\ handoffTracked' = FALSE
    /\ UNCHANGED <<waiterPresent, cliOutcome, guiDelivered, seenIdp, completedCount, syncVars>>

\* ---- Synced Tab Lifecycle Actions (Todo 14) ----

\* A synced tab from another machine ALWAYS arrives asleep (zero sessions created).
ReceiveSyncedTab ==
    /\ ~syncReceived
    /\ localState = "none"
    /\ syncReceived' = TRUE
    /\ localState' = "asleep"
    /\ UNCHANGED <<
        handoffVars, tabKind, originOnline, userSelected, sharedUrl, liveUrl,
        pendingNavBanner, forcedLiveNav, protectedLive, remotelyClosedMark,
        evictedProtected, localTabId, reopenedSameId
       >>

\* Origin machine connectivity can toggle between online and offline.
ToggleOriginOnline ==
    /\ syncReceived
    /\ originOnline' = ~originOnline
    /\ localState' =
           IF tabKind = "foreignLocalhost" /\ localState = "liveView" /\ originOnline
           THEN "offlinePlaceholder"
           ELSE IF tabKind = "foreignLocalhost" /\ localState = "offlinePlaceholder" /\ ~originOnline
           THEN "liveView"
           ELSE localState
    /\ UNCHANGED <<
        handoffVars, tabKind, syncReceived, userSelected, sharedUrl, liveUrl,
        pendingNavBanner, forcedLiveNav, protectedLive, remotelyClosedMark,
        evictedProtected, localTabId, reopenedSameId
       >>

\* User selects an asleep synced tab:
\*   - Foreign localhost opens via Live View when origin is online, else Offline placeholder ("Only on <machine>").
\*   - Normal web tab wakes locally into a live session at sharedUrl.
SelectSyncedTab ==
    /\ syncReceived
    /\ localState = "asleep"
    /\ userSelected' = TRUE
    /\ IF tabKind = "foreignLocalhost" THEN
           /\ localState' = IF originOnline THEN "liveView" ELSE "offlinePlaceholder"
           /\ liveUrl' = 0
           /\ protectedLive' = FALSE
       ELSE
           /\ localState' = "liveLocal"
           /\ liveUrl' = sharedUrl
           /\ protectedLive' = TRUE
    /\ UNCHANGED <<
        handoffVars, tabKind, originOnline, syncReceived, sharedUrl,
        pendingNavBanner, forcedLiveNav, remotelyClosedMark,
        evictedProtected, localTabId, reopenedSameId
       >>

\* Protection signals on a local live tab (visible, playing media, unsaved form input, agent-driven)
\* may become active or clear while the tab is open.
ToggleProtection ==
    /\ localState = "liveLocal"
    /\ IF protectedLive /\ remotelyClosedMark THEN
           \* Leaving/clearing protection on a remotely closed tab finishes closing it cleanly.
           /\ protectedLive' = FALSE
           /\ localState' = "archived"
           /\ liveUrl' = 0
           /\ pendingNavBanner' = FALSE
           /\ remotelyClosedMark' = FALSE
       ELSE
           /\ protectedLive' = ~protectedLive
           /\ UNCHANGED <<localState, liveUrl, pendingNavBanner, remotelyClosedMark>>
    /\ UNCHANGED <<
        handoffVars, tabKind, originOnline, syncReceived, userSelected,
        sharedUrl, forcedLiveNav, evictedProtected, localTabId, reopenedSameId
       >>

\* Another machine navigates the shared tab to a newer URL:
\*   - Live local tabs are NEVER auto-navigated; they surface pendingNavBanner ("Newer address from <machine>").
\*   - Asleep tabs silently update sharedUrl without creating a session.
RemoteNavigate ==
    /\ syncReceived
    /\ localState \in {"asleep", "liveLocal"}
    /\ sharedUrl = 1
    /\ sharedUrl' = 2
    /\ IF localState = "liveLocal" THEN
           /\ pendingNavBanner' = TRUE
           /\ UNCHANGED <<liveUrl, forcedLiveNav>>
       ELSE
           /\ UNCHANGED <<pendingNavBanner, liveUrl, forcedLiveNav>>
    /\ UNCHANGED <<
        handoffVars, tabKind, originOnline, syncReceived, userSelected, localState,
        protectedLive, remotelyClosedMark, evictedProtected, localTabId, reopenedSameId
       >>

\* User clicks "Go" on the "Newer address from <machine>" banner.
AcceptRemoteNavigation ==
    /\ localState = "liveLocal"
    /\ pendingNavBanner
    /\ liveUrl' = sharedUrl
    /\ pendingNavBanner' = FALSE
    /\ UNCHANGED <<
        handoffVars, tabKind, originOnline, syncReceived, userSelected, localState,
        sharedUrl, forcedLiveNav, protectedLive, remotelyClosedMark,
        evictedProtected, localTabId, reopenedSameId
       >>

\* Another machine closes the tab:
\*   - Sleeping or unprotected hidden tabs are removed/archived immediately.
\*   - Protected live tabs (visible/media/unsaved input/agent-driven) stay open marked remotelyClosedMark.
RemoteClose ==
    /\ syncReceived
    /\ localState \in {"asleep", "liveLocal"}
    /\ ~remotelyClosedMark
    /\ IF localState = "liveLocal" /\ protectedLive THEN
           /\ remotelyClosedMark' = TRUE
           /\ UNCHANGED <<localState, liveUrl, pendingNavBanner, evictedProtected>>
       ELSE
           /\ localState' = "archived"
           /\ liveUrl' = 0
           /\ pendingNavBanner' = FALSE
           /\ UNCHANGED <<remotelyClosedMark, evictedProtected>>
    /\ UNCHANGED <<
        handoffVars, tabKind, originOnline, syncReceived, userSelected,
        sharedUrl, forcedLiveNav, protectedLive, localTabId, reopenedSameId
       >>

\* User clicks Undo (from toast or "Keep open (Undo)" banner): allocates a NEW tabId (never reuses tombstoned id).
UndoRemoteClose ==
    /\ (localState = "archived" \/ remotelyClosedMark)
    /\ localTabId = 1
    /\ localTabId' = 2
    /\ reopenedSameId' = (2 = localTabId)
    /\ remotelyClosedMark' = FALSE
    /\ IF localState = "archived" THEN
           /\ localState' = "asleep"
           /\ userSelected' = FALSE
       ELSE
           /\ UNCHANGED <<localState, userSelected>>
    /\ UNCHANGED <<
        handoffVars, tabKind, originOnline, syncReceived, sharedUrl, liveUrl,
        pendingNavBanner, forcedLiveNav, protectedLive, evictedProtected
       >>

Stutter == UNCHANGED vars

Next ==
    \/ GuiResolve
    \/ CliTimeout
    \/ NavToIdp
    \/ NavToTarget
    \/ CloseHandoffTab
    \/ ReceiveSyncedTab
    \/ ToggleOriginOnline
    \/ SelectSyncedTab
    \/ ToggleProtection
    \/ RemoteNavigate
    \/ AcceptRemoteNavigation
    \/ RemoteClose
    \/ UndoRemoteClose
    \/ Stutter

Spec == Init /\ [][Next]_vars

\* ---- Safety Invariants ----
NoLateAdoptionDelivery == (cliOutcome = "NoGuiAck") => (~guiDelivered)
HandoffAtMostOnce == completedCount <= 1
HandoffRequiresSeenIdp == (completedCount > 0) => seenIdp

\* A synced tab that the user has not explicitly selected NEVER spawns a live session.
SyncedTabArrivesAsleep == (~userSelected) => (localState \in {"none", "asleep", "archived"})

\* Foreign localhost tabs NEVER open a local webview on another machine; online -> liveView, offline -> placeholder.
ForeignLocalhostNeverOpensLocally ==
    (tabKind = "foreignLocalhost") => (localState # "liveLocal")

ForeignLocalhostRequiresOriginOnlineForLiveView ==
    (tabKind = "foreignLocalhost" /\ localState = "liveView") => originOnline

\* Remote navigation never overwrites a live tab's URL without user "Go".
LivePageNeverAutoNavigated ==
    /\ ~forcedLiveNav
    /\ (localState = "liveLocal" /\ liveUrl # sharedUrl) => pendingNavBanner

\* Remote close never evicts a protected live tab (visible, media, unsaved input, or agent-driven).
ProtectedLiveTabNeverRemotelyEvicted == ~evictedProtected

\* Undo after remote close never reuses the tombstoned tabId.
UndoRemoteCloseCreatesNewTabId == ~reopenedSameId
====
