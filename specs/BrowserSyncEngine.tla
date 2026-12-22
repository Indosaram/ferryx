---- MODULE BrowserSyncEngine ----
(*
 * Ferryx Browser Sync Engine crash/error recovery formal model.
 * Mirrors src-tauri/src/browser/sync/engine.rs (post-#69/#79):
 *   - sync_once: pull() -> apply() -> commit_pulled() -> push()
 *   - pull() buffers pulled records, mirror entries, and pending cursor in memory.
 *   - commit_pulled() persists mirror entries and config.cursor ONLY AFTER apply() succeeds.
 *)
EXTENDS Naturals

VARIABLES
    serverVersion,     \* Server has change at cursor=1
    persistedCursor,   \* config.cursor persisted on disk (0 or 1)
    pendingCursor,     \* Buffered cursor from pull(), not yet persisted
    inMemoryPulled,    \* BOOLEAN: pulled change waiting for apply()
    localApplied,      \* BOOLEAN: change committed to local store
    syncPhase          \* "Idle" | "Pulled" | "Applied" | "FailedAfterPull"

vars == <<serverVersion, persistedCursor, pendingCursor, inMemoryPulled, localApplied, syncPhase>>

Init ==
    /\ serverVersion = 1
    /\ persistedCursor = 0
    /\ pendingCursor = 0
    /\ inMemoryPulled = FALSE
    /\ localApplied = FALSE
    /\ syncPhase = "Idle"

\* pull() fetches changes > persistedCursor into memory WITHOUT advancing persistedCursor
Pull ==
    /\ syncPhase \in {"Idle", "FailedAfterPull"}
    /\ IF persistedCursor < serverVersion THEN
           /\ pendingCursor' = serverVersion
           /\ inMemoryPulled' = TRUE
           /\ syncPhase' = "Pulled"
       ELSE
           /\ pendingCursor' = persistedCursor
           /\ inMemoryPulled' = FALSE
           /\ syncPhase' = "Pulled"
    /\ UNCHANGED <<serverVersion, persistedCursor, localApplied>>

\* apply() commits local stores, then commit_pulled() persists mirror + config.cursor
ApplyAndCommit ==
    /\ syncPhase = "Pulled"
    /\ localApplied' = (localApplied \/ inMemoryPulled)
    /\ persistedCursor' = IF pendingCursor > persistedCursor THEN pendingCursor ELSE persistedCursor
    /\ inMemoryPulled' = FALSE
    /\ syncPhase' = "Applied"
    /\ UNCHANGED <<serverVersion, pendingCursor>>

\* apply() fails or crashes before commit_pulled(): persistedCursor stays unchanged
ApplyFailOrCrash ==
    /\ syncPhase = "Pulled"
    /\ inMemoryPulled' = FALSE
    /\ syncPhase' = "FailedAfterPull"
    /\ UNCHANGED <<serverVersion, persistedCursor, pendingCursor, localApplied>>

Stutter == UNCHANGED vars

Next ==
    \/ Pull
    \/ ApplyAndCommit
    \/ ApplyFailOrCrash
    \/ Stutter

Spec == Init /\ [][Next]_vars

\* ---- Safety Invariant ----
\* Once a sync cycle completes cleanly ("Applied") with persistedCursor = serverVersion,
\* the server change MUST have been applied to the local store (no silent skip/data loss).
NoSilentDataLoss ==
    (syncPhase = "Applied" /\ persistedCursor = serverVersion) => localApplied
====
