---- MODULE BrowserCefIpcOsr ----
(*
 * Ferryx CEF Engine IPC (OpeningTab / TABS) & Headless OSR Frame Surface model.
 * Mirrors:
 *   - src-tauri/src/browser/cef_engine/mod.rs
 *   - src-tauri/src/browser/cef_engine/headless_osr.rs
 *)
EXTENDS Naturals

CONSTANTS
    MaxGen \* e.g. 3

VARIABLES
    inOpening,
    queuedNav,
    inTabs,
    surfaceGen,
    frameSeq,
    lastPresentedOk

vars == <<inOpening, queuedNav, inTabs, surfaceGen, frameSeq, lastPresentedOk>>

Init ==
    /\ inOpening = FALSE
    /\ queuedNav = FALSE
    /\ inTabs = FALSE
    /\ surfaceGen = 0
    /\ frameSeq = 0
    /\ lastPresentedOk = FALSE

BeginOpening ==
    /\ ~inOpening
    /\ ~inTabs
    /\ inOpening' = TRUE
    /\ queuedNav' = FALSE
    /\ UNCHANGED <<inTabs, surfaceGen, frameSeq, lastPresentedOk>>

QueueNav ==
    /\ inOpening
    /\ queuedNav' = TRUE
    /\ UNCHANGED <<inOpening, inTabs, surfaceGen, frameSeq, lastPresentedOk>>

FinishOpening ==
    /\ inOpening
    /\ inTabs' = TRUE
    /\ inOpening' = FALSE
    /\ queuedNav' = FALSE
    /\ UNCHANGED <<surfaceGen, frameSeq, lastPresentedOk>>

AbandonOpening ==
    /\ inOpening
    /\ inOpening' = FALSE
    /\ queuedNav' = FALSE
    /\ UNCHANGED <<inTabs, surfaceGen, frameSeq, lastPresentedOk>>

SetOsrBuffer(g) ==
    /\ g \in 1..MaxGen
    /\ g > surfaceGen
    /\ surfaceGen' = g
    /\ lastPresentedOk' = FALSE
    /\ UNCHANGED <<inOpening, queuedNav, inTabs, frameSeq>>

PresentOsrFrame(g) ==
    /\ g \in 1..MaxGen
    /\ frameSeq < 4
    /\ IF surfaceGen # 0 /\ g = surfaceGen THEN
           /\ frameSeq' = frameSeq + 1
           /\ lastPresentedOk' = TRUE
       ELSE
           /\ lastPresentedOk' = FALSE
           /\ UNCHANGED frameSeq
    /\ UNCHANGED <<inOpening, queuedNav, inTabs, surfaceGen>>

Stutter == UNCHANGED vars

Next ==
    \/ BeginOpening
    \/ QueueNav
    \/ FinishOpening
    \/ AbandonOpening
    \/ \E g \in 1..MaxGen : SetOsrBuffer(g)
    \/ \E g \in 1..MaxGen : PresentOsrFrame(g)
    \/ Stutter

Spec == Init /\ [][Next]_vars

\* ---- Safety Invariants & Action Properties ----
OpeningAndTabsDisjoint == ~(inOpening /\ inTabs)
QueuedNavOnlyWhenOpening == queuedNav => inOpening
OsrSequenceMonotonic == [][frameSeq' >= frameSeq]_vars
====
