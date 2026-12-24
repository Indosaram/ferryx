---- MODULE BrowserEngineInstall ----
(*
 * Ferryx CEF Browser Engine Install / Rollback / Remove concurrency model.
 * Mirrors crates/ferryx-browser/src/browser/engine_install.rs (post-#70/#80):
 *   - install_archive + activate + prune (guarded by InstallGuard)
 *   - rollback (guarded by InstallGuard)
 *   - remove_all (guarded by InstallGuard)
 *)
EXTENDS Naturals, FiniteSets

CONSTANTS
    Versions \* e.g. {"v1", "v2", "v3"}

None == "None"
VerOrNone == Versions \cup {None}

VARIABLES
    dirsOnDisk,      \* SUBSET Versions currently on disk
    activePtr,       \* VerOrNone
    prevPtr,         \* VerOrNone
    removedMarker,   \* BOOLEAN
    \* Active install state (holds InstallGuard while installStage # "Idle")
    installStage,    \* "Idle" | "Unpacked" | "WroteActive" | "WrotePrev"
    installVer,      \* VerOrNone
    installOldActive \* VerOrNone

vars == <<dirsOnDisk, activePtr, prevPtr, removedMarker, installStage, installVer, installOldActive>>

Init ==
    /\ dirsOnDisk = {"v1", "v2"}
    /\ activePtr = "v1"
    /\ prevPtr = "v2"
    /\ removedMarker = FALSE
    /\ installStage = "Idle"
    /\ installVer = None
    /\ installOldActive = None

InstallUnpack(v) ==
    /\ installStage = "Idle"
    /\ v \in Versions
    /\ v # activePtr
    /\ dirsOnDisk' = dirsOnDisk \cup {v}
    /\ installStage' = "Unpacked"
    /\ installVer' = v
    /\ installOldActive' = activePtr
    /\ UNCHANGED <<activePtr, prevPtr, removedMarker>>

InstallWriteActive ==
    /\ installStage = "Unpacked"
    /\ activePtr' = installVer
    /\ installStage' = "WroteActive"
    /\ UNCHANGED <<dirsOnDisk, prevPtr, removedMarker, installVer, installOldActive>>

InstallWritePrev ==
    /\ installStage = "WroteActive"
    /\ prevPtr' = IF installOldActive # None /\ installOldActive # installVer
                  THEN installOldActive
                  ELSE IF prevPtr # installVer THEN prevPtr ELSE None
    /\ installStage' = "WrotePrev"
    /\ UNCHANGED <<dirsOnDisk, activePtr, removedMarker, installVer, installOldActive>>

InstallPruneAndFinish ==
    /\ installStage = "WrotePrev"
    /\ dirsOnDisk' = dirsOnDisk \cap ({installVer, prevPtr} \ {None})
    /\ removedMarker' = FALSE
    /\ installStage' = "Idle"
    /\ installVer' = None
    /\ installOldActive' = None
    /\ UNCHANGED <<activePtr, prevPtr>>

\* rollback() acquires InstallGuard (serialized with install_archive)
Rollback ==
    /\ installStage = "Idle"
    /\ prevPtr # None
    /\ prevPtr \in dirsOnDisk
    /\ LET target == prevPtr
           cur == activePtr
       IN
       /\ activePtr' = target
       /\ prevPtr' = cur
       /\ UNCHANGED <<dirsOnDisk, removedMarker, installStage, installVer, installOldActive>>

\* remove_all() acquires InstallGuard (serialized with install_archive)
RemoveAll ==
    /\ installStage = "Idle"
    /\ dirsOnDisk' = {}
    /\ activePtr' = None
    /\ prevPtr' = None
    /\ removedMarker' = TRUE
    /\ UNCHANGED <<installStage, installVer, installOldActive>>

Stutter == UNCHANGED vars

Next ==
    \/ \E v \in Versions : InstallUnpack(v)
    \/ InstallWriteActive
    \/ InstallWritePrev
    \/ InstallPruneAndFinish
    \/ Rollback
    \/ RemoveAll
    \/ Stutter

Spec == Init /\ [][Next]_vars

\* ---- Safety Invariants ----
ActiveDirAlwaysExists ==
    (installStage = "Idle" /\ activePtr # None) => (activePtr \in dirsOnDisk)

ActiveNotEqualPrev ==
    (installStage = "Idle" /\ activePtr # None) => (activePtr # prevPtr)
====
