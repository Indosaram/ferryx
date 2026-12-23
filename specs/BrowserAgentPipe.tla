---- MODULE BrowserAgentPipe ----
(*
 * Ferryx Browser Agent Pipe / SocketTransport / CDP Paint Gate formal model.
 * Mirrors:
 *   - src-tauri/src/browser/agent/pipe.rs
 *   - src-tauri/src/browser/agent/cdp.rs
 *)
EXTENDS Naturals, Sequences

VARIABLES
    nextReqId,
    inflightId,
    responses,
    activePresenceCnt,
    presenceCtrl,
    tabHidden,
    tabPainted,
    dispatchedOnHiddenUnpainted

vars == <<nextReqId, inflightId, responses, activePresenceCnt, presenceCtrl,
          tabHidden, tabPainted, dispatchedOnHiddenUnpainted>>

Init ==
    /\ nextReqId = 1
    /\ inflightId = 0
    /\ responses = <<>>
    /\ activePresenceCnt = 0
    /\ presenceCtrl = "None"
    /\ tabHidden = TRUE
    /\ tabPainted = "False"
    /\ dispatchedOnHiddenUnpainted = FALSE

ReadFrame ==
    /\ inflightId = 0
    /\ nextReqId <= 3
    /\ inflightId' = nextReqId
    /\ nextReqId' = nextReqId + 1
    /\ UNCHANGED <<responses, activePresenceCnt, presenceCtrl, tabHidden, tabPainted, dispatchedOnHiddenUnpainted>>

WriteResponse ==
    /\ inflightId # 0
    /\ responses' = Append(responses, inflightId)
    /\ inflightId' = 0
    /\ UNCHANGED <<nextReqId, activePresenceCnt, presenceCtrl, tabHidden, tabPainted, dispatchedOnHiddenUnpainted>>

Attend(c) ==
    /\ c \in {"c1", "c2"}
    /\ IF presenceCtrl = c /\ activePresenceCnt = 1 THEN
           UNCHANGED <<activePresenceCnt, presenceCtrl>>
       ELSE
           /\ activePresenceCnt' = 1
           /\ presenceCtrl' = c
    /\ UNCHANGED <<nextReqId, inflightId, responses, tabHidden, tabPainted, dispatchedOnHiddenUnpainted>>

DropTransport ==
    /\ activePresenceCnt = 1
    /\ activePresenceCnt' = 0
    /\ presenceCtrl' = "None"
    /\ UNCHANGED <<nextReqId, inflightId, responses, tabHidden, tabPainted, dispatchedOnHiddenUnpainted>>

TabPaint ==
    /\ tabPainted' = "True"
    /\ UNCHANGED <<nextReqId, inflightId, responses, activePresenceCnt, presenceCtrl, tabHidden, dispatchedOnHiddenUnpainted>>

TrustedInput ==
    /\ IF tabHidden /\ tabPainted # "True" THEN
           UNCHANGED vars
       ELSE
           /\ dispatchedOnHiddenUnpainted' = (tabHidden /\ tabPainted # "True")
           /\ UNCHANGED <<nextReqId, inflightId, responses, activePresenceCnt, presenceCtrl, tabHidden, tabPainted>>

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
AtMostOnePresence == activePresenceCnt <= 1
HiddenUnpaintedBlocked == ~dispatchedOnHiddenUnpainted
====
