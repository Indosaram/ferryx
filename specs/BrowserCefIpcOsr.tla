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
    presentedGen \* generation of the last accepted frame

vars == <<inOpening, queuedNav, inTabs, surfaceGen, frameSeq, presentedGen>>

Init ==
    /\ inOpening = FALSE
    /\ queuedNav = FALSE
    /\ inTabs = FALSE
    /\ surfaceGen = 0
    /\ frameSeq = 0
    /\ presentedGen = 0

BeginOpening ==
    /\ ~inOpening
    /\ ~inTabs
    /\ inOpening' = TRUE
    /\ queuedNav' = FALSE
    /\ UNCHANGED <<inTabs, surfaceGen, frameSeq, presentedGen>>

QueueNav ==
    /\ inOpening
    /\ queuedNav' = TRUE
    /\ UNCHANGED <<inOpening, inTabs, surfaceGen, frameSeq, presentedGen>>

FinishOpening ==
    /\ inOpening
    /\ inTabs' = TRUE
    /\ inOpening' = FALSE
    /\ queuedNav' = FALSE
    /\ UNCHANGED <<surfaceGen, frameSeq, presentedGen>>

AbandonOpening ==
    /\ inOpening
    /\ inOpening' = FALSE
    /\ queuedNav' = FALSE
    /\ UNCHANGED <<inTabs, surfaceGen, frameSeq, presentedGen>>

SetOsrBuffer(g) ==
    /\ g \in 1..MaxGen
    /\ g > surfaceGen
    /\ surfaceGen' = g
    /\ UNCHANGED <<inOpening, queuedNav, inTabs, frameSeq, presentedGen>>

PresentOsrFrame(g) ==
    /\ g \in 1..MaxGen
    /\ frameSeq < 4
    /\ IF surfaceGen # 0 /\ g = surfaceGen THEN
           /\ frameSeq' = frameSeq + 1
           /\ presentedGen' = g
       ELSE
           UNCHANGED <<frameSeq, presentedGen>>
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
\* Judged per frame: a new buffer leaves the last frame's generation behind until its own first frame.
FramesOnlyFromCurrentBuffer == [][frameSeq' # frameSeq => presentedGen' = surfaceGen]_vars
====
