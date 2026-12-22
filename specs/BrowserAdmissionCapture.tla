---- MODULE BrowserAdmissionCapture ----
(*
 * Ferryx Remote Browser Screencast Admission & Capture Lifecycle formal model.
 * Mirrors src-tauri/src/remote/browser_admission.rs (post-#72/#82):
 *   - try_subscribe, unsubscribe, set_viewer_paused, set_viewer_stalled call
 *     capture_tx.send(...) BEFORE dropping the viewers lock, preserving FIFO order.
 *
 * Checks R4-6: "a producer must never keep running with zero viewers".
 *)
EXTENDS Naturals, Sequences, FiniteSets

CONSTANTS
    Subs \* e.g. {"s1", "s2"}

VARIABLES
    viewers,          \* SUBSET Subs currently registered on the single browser
    captureQueue,     \* FIFO Seq(BOOLEAN) sent on capture_tx while holding viewers lock
    sentCount,        \* Bounded event count
    producerCapturing \* Producer's last observed capture_tx boolean

vars == <<viewers, captureQueue, sentCount, producerCapturing>>

TypeOK ==
    /\ viewers \subseteq Subs
    /\ producerCapturing \in BOOLEAN
    /\ sentCount \in 0..4

Init ==
    /\ viewers = {}
    /\ captureQueue = <<>>
    /\ sentCount = 0
    /\ producerCapturing = FALSE

Subscribe(s) ==
    /\ s \in Subs
    /\ s \notin viewers
    /\ sentCount < 4
    /\ LET wasCapturing == (viewers # {}) IN
       /\ viewers' = viewers \cup {s}
       /\ IF ~wasCapturing THEN
              /\ captureQueue' = Append(captureQueue, TRUE)
              /\ sentCount' = sentCount + 1
          ELSE
              /\ UNCHANGED <<captureQueue, sentCount>>
       /\ UNCHANGED producerCapturing

Unsubscribe(s) ==
    /\ s \in viewers
    /\ sentCount < 4
    /\ LET newViewers == viewers \ {s} IN
       /\ viewers' = newViewers
       /\ IF newViewers = {} THEN
              /\ captureQueue' = Append(captureQueue, FALSE)
              /\ sentCount' = sentCount + 1
          ELSE
              /\ UNCHANGED <<captureQueue, sentCount>>
       /\ UNCHANGED producerCapturing

\* Broadcast receiver drains capture_tx strictly in FIFO order
DeliverCaptureEvent ==
    /\ Len(captureQueue) > 0
    /\ producerCapturing' = Head(captureQueue)
    /\ captureQueue' = Tail(captureQueue)
    /\ UNCHANGED <<viewers, sentCount>>

Stutter == UNCHANGED vars

Next ==
    \/ \E s \in Subs : Subscribe(s)
    \/ \E s \in Subs : Unsubscribe(s)
    \/ DeliverCaptureEvent
    \/ Stutter

Spec == Init /\ [][Next]_vars

\* ---- Safety Invariant (R4-6) ----
NoCaptureWithZeroViewersWhenQuiescent ==
    (Len(captureQueue) = 0) => (producerCapturing = (viewers # {}))
====
