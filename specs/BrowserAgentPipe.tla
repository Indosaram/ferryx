---- MODULE BrowserAgentPipe ----
(*
 * Ferryx Browser Agent Pipe / SocketTransport / CDP Paint Gate formal model.
 * Mirrors:
 *   - src-tauri/src/browser/agent/pipe.rs
 *   - src-tauri/src/browser/agent/cdp.rs
 *)
EXTENDS Naturals, Sequences, FiniteSets

VARIABLES
    nextReqId,
    inflightId,
    responses,
    presences,    \* controllers with an open presence connection
    presenceCtrl, \* controller whose connection the transport holds
    tabHidden,
    tabPainted,
    dispatchedOnHiddenUnpainted

vars == <<nextReqId, inflightId, responses, presences, presenceCtrl,
          tabHidden, tabPainted, dispatchedOnHiddenUnpainted>>

Init ==
    /\ nextReqId = 1
    /\ inflightId = 0
    /\ responses = <<>>
    /\ presences = {}
    /\ presenceCtrl = "None"
    /\ tabHidden = TRUE
    /\ tabPainted = "False"
    /\ dispatchedOnHiddenUnpainted = FALSE

ReadFrame ==
    /\ inflightId = 0
    /\ nextReqId <= 3
    /\ inflightId' = nextReqId
    /\ nextReqId' = nextReqId + 1
    /\ UNCHANGED <<responses, presences, presenceCtrl, tabHidden, tabPainted, dispatchedOnHiddenUnpainted>>

WriteResponse ==
    /\ inflightId # 0
    /\ responses' = Append(responses, inflightId)
    /\ inflightId' = 0
    /\ UNCHANGED <<nextReqId, presences, presenceCtrl, tabHidden, tabPainted, dispatchedOnHiddenUnpainted>>

\* Another controller's connection is closed before the new one opens
Attend(c) ==
    /\ c \in {"c1", "c2"}
    /\ IF presenceCtrl = c THEN
           UNCHANGED <<presences, presenceCtrl>>
       ELSE
           /\ presences' = (presences \ {presenceCtrl}) \cup {c}
           /\ presenceCtrl' = c
    /\ UNCHANGED <<nextReqId, inflightId, responses, tabHidden, tabPainted, dispatchedOnHiddenUnpainted>>

DropTransport ==
    /\ presenceCtrl # "None"
    /\ presences' = presences \ {presenceCtrl}
    /\ presenceCtrl' = "None"
    /\ UNCHANGED <<nextReqId, inflightId, responses, tabHidden, tabPainted, dispatchedOnHiddenUnpainted>>

TabPaint ==
    /\ tabPainted' = "True"
    /\ UNCHANGED <<nextReqId, inflightId, responses, presences, presenceCtrl, tabHidden, dispatchedOnHiddenUnpainted>>

TrustedInput ==
    /\ IF tabHidden /\ tabPainted # "True" THEN
           UNCHANGED vars
       ELSE
           /\ dispatchedOnHiddenUnpainted' = (tabHidden /\ tabPainted # "True")
           /\ UNCHANGED <<nextReqId, inflightId, responses, presences, presenceCtrl, tabHidden, tabPainted>>

Next ==
    \/ ReadFrame
    \/ WriteResponse
    \/ \E c \in {"c1", "c2"} : Attend(c)
    \/ DropTransport
    \/ TabPaint
    \/ TrustedInput

Spec == Init /\ [][Next]_vars

\* ---- Safety Invariants ----
StrictOrder == \A i \in 1..Len(responses) : responses[i] = i
AtMostOnePresence == Cardinality(presences) <= 1
HiddenUnpaintedBlocked == ~dispatchedOnHiddenUnpainted
====
