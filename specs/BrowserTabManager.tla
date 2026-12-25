---- MODULE BrowserTabManager ----
(*
 * Ferryx Browser Manager (superseding load guard & broker/native popup dedup) formal model.
 * Mirrors crates/ferryx-browser/src/browser/manager.rs.
 *)
EXTENDS Naturals

VARIABLES
    supersededUrl,
    currentUrl,
    loading,
    droppedFinishes,
    brokerClaimed,
    nativeClaimed,
    tabsOpenedForClick

vars == <<supersededUrl, currentUrl, loading, droppedFinishes,
          brokerClaimed, nativeClaimed, tabsOpenedForClick>>

Init ==
    /\ supersededUrl = "old"
    /\ currentUrl = "new"
    /\ loading = TRUE
    /\ droppedFinishes = 0
    /\ brokerClaimed = FALSE
    /\ nativeClaimed = FALSE
    /\ tabsOpenedForClick = 0

\* drops_superseded_engine_event for an address event
DropsAddress(url) == url = supersededUrl

\* The engine reports the replaced page's address only before the queued page's first event.
EventAddressOld ==
    /\ supersededUrl = "old"
    /\ currentUrl' = IF DropsAddress("old") THEN currentUrl ELSE "old"
    /\ UNCHANGED <<supersededUrl, loading, droppedFinishes, brokerClaimed, nativeClaimed, tabsOpenedForClick>>

EventAddressNew ==
    /\ supersededUrl = "old"
    /\ supersededUrl' = "None"
    /\ currentUrl' = "new"
    /\ UNCHANGED <<loading, droppedFinishes, brokerClaimed, nativeClaimed, tabsOpenedForClick>>

EventStarted ==
    /\ supersededUrl = "old"
    /\ supersededUrl' = "None"
    /\ UNCHANGED <<currentUrl, loading, droppedFinishes, brokerClaimed, nativeClaimed, tabsOpenedForClick>>

EventFinishedOld ==
    /\ supersededUrl = "old"
    /\ supersededUrl' = "None"
    /\ droppedFinishes' = droppedFinishes + 1
    /\ UNCHANGED <<currentUrl, loading, brokerClaimed, nativeClaimed, tabsOpenedForClick>>

EventFinishedNew ==
    /\ loading
    /\ supersededUrl' = "None"
    /\ loading' = FALSE
    /\ UNCHANGED <<currentUrl, droppedFinishes, brokerClaimed, nativeClaimed, tabsOpenedForClick>>

BrokerPopupArrive ==
    /\ ~brokerClaimed
    /\ brokerClaimed' = TRUE
    /\ IF ~nativeClaimed THEN
           tabsOpenedForClick' = tabsOpenedForClick + 1
       ELSE
           UNCHANGED tabsOpenedForClick
    /\ UNCHANGED <<supersededUrl, currentUrl, loading, droppedFinishes, nativeClaimed>>

NativePopupArrive ==
    /\ ~nativeClaimed
    /\ nativeClaimed' = TRUE
    /\ IF ~brokerClaimed THEN
           tabsOpenedForClick' = tabsOpenedForClick + 1
       ELSE
           UNCHANGED tabsOpenedForClick
    /\ UNCHANGED <<supersededUrl, currentUrl, loading, droppedFinishes, brokerClaimed>>

Stutter == UNCHANGED vars

Next ==
    \/ EventAddressOld
    \/ EventAddressNew
    \/ EventStarted
    \/ EventFinishedOld
    \/ EventFinishedNew
    \/ BrokerPopupArrive
    \/ NativePopupArrive
    \/ Stutter

Spec == Init /\ [][Next]_vars

\* ---- Safety Invariants ----
SupersededNeverOverwritesUrl == currentUrl = "new"
AtMostOneLoadEndDropped == droppedFinishes <= 1
PopupOpenedAtMostOnce == tabsOpenedForClick <= 1
====
