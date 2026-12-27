---- MODULE BrowserAdmissionCapture ----
(*
 * Ferryx Remote Browser Screencast Admission & Capture Lifecycle formal model.
 * Mirrors src-tauri/src/remote/browser_admission.rs:
 *   - Up to MaxCapturedBrowsers (4) browsers captured concurrently, with up to
 *     MaxViewersPerBrowser (4) viewers per browser.
 *   - try_subscribe, unsubscribe, set_viewer_paused, set_viewer_stalled call
 *     capture_tx.send((browser_id, capturing)) BEFORE dropping the viewers lock,
 *     preserving FIFO order and tagging every transition with its browserId.
 *   - Tabs with zero viewers stay stopped (no capture running).
 *
 * Checks R4-6: "a producer must never keep running with zero viewers", plus
 * multi-browser capture budgets and per-browser event routing.
 *)
EXTENDS Naturals, Sequences, FiniteSets

CONSTANTS
    Browsers,             \* e.g. {"b1", "b2", "b3", "b4", "b5"}
    MaxCapturedBrowsers,  \* 4
    MaxViewersPerBrowser, \* 4
    MaxSteps              \* Bounded subscribe/unsubscribe transitions (5 covers 4+1 cap tests)

VARIABLES
    viewers,          \* [Browsers -> 0..(MaxViewersPerBrowser + 1)] eligible viewer count per browser
    captured,         \* SUBSET Browsers currently holding a capture slot
    captureQueue,     \* FIFO Seq([browser: Browsers, capturing: BOOLEAN]) sent on capture_tx under lock
    stepCount,        \* Bounded transition count
    producerCapturing \* [Browsers -> BOOLEAN] each browser producer's last observed capture_tx state

vars == <<viewers, captured, captureQueue, stepCount, producerCapturing>>

TypeOK ==
    /\ viewers \in [Browsers -> 0..(MaxViewersPerBrowser + 1)]
    /\ captured \subseteq Browsers
    /\ producerCapturing \in [Browsers -> BOOLEAN]
    /\ stepCount \in 0..MaxSteps
    /\ \A i \in 1..Len(captureQueue) :
        /\ captureQueue[i].browser \in Browsers
        /\ captureQueue[i].capturing \in BOOLEAN

Init ==
    /\ viewers = [b \in Browsers |-> 0]
    /\ captured = {}
    /\ captureQueue = <<>>
    /\ stepCount = 0
    /\ producerCapturing = [b \in Browsers |-> FALSE]

Subscribe(b) ==
    /\ b \in Browsers
    /\ stepCount < MaxSteps
    /\ (b \in captured \/ Cardinality(captured) < MaxCapturedBrowsers)
    /\ viewers[b] < MaxViewersPerBrowser
    /\ LET wasCapturing == (viewers[b] > 0) IN
       /\ viewers' = [viewers EXCEPT ![b] = @ + 1]
       /\ captured' = captured \cup {b}
       /\ stepCount' = stepCount + 1
       /\ IF ~wasCapturing THEN
              captureQueue' = Append(captureQueue, [browser |-> b, capturing |-> TRUE])
          ELSE
              UNCHANGED captureQueue
       /\ UNCHANGED producerCapturing

Unsubscribe(b) ==
    /\ b \in Browsers
    /\ viewers[b] > 0
    /\ stepCount < MaxSteps
    /\ LET newCount == viewers[b] - 1 IN
       /\ viewers' = [viewers EXCEPT ![b] = newCount]
       /\ stepCount' = stepCount + 1
       /\ IF newCount = 0 THEN
              /\ captured' = captured \ {b}
              /\ captureQueue' = Append(captureQueue, [browser |-> b, capturing |-> FALSE])
          ELSE
              /\ UNCHANGED <<captured, captureQueue>>
       /\ UNCHANGED producerCapturing

\* Broadcast receiver drains browserId-tagged capture_tx events in FIFO order and updates only that browser.
DeliverCaptureEvent ==
    /\ Len(captureQueue) > 0
    /\ LET ev == Head(captureQueue) IN
       /\ producerCapturing' = [producerCapturing EXCEPT ![ev.browser] = ev.capturing]
       /\ captureQueue' = Tail(captureQueue)
    /\ UNCHANGED <<viewers, captured, stepCount>>

Stutter == UNCHANGED vars

Next ==
    \/ \E b \in Browsers : Subscribe(b)
    \/ \E b \in Browsers : Unsubscribe(b)
    \/ DeliverCaptureEvent
    \/ Stutter

Spec == Init /\ [][Next]_vars

\* ---- Safety Invariants ----
CapturedBrowsersBounded ==
    Cardinality(captured) <= MaxCapturedBrowsers

ViewersPerBrowserBounded ==
    \A b \in Browsers : viewers[b] <= MaxViewersPerBrowser

\* R4-6: when quiescent, every browser's capture state matches its viewer count (0 viewers => stopped).
NoCaptureWithZeroViewersWhenQuiescent ==
    (Len(captureQueue) = 0) =>
        \A b \in Browsers : producerCapturing[b] = (viewers[b] > 0)
====
