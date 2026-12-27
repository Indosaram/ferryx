---- MODULE BrowserSyncEngine ----
(*
 * Ferryx Browser Sync Engine crash/error recovery & dual-cursor formal model.
 * Mirrors src-tauri/src/browser/sync/engine.rs and src-tauri/src/daemon/browser_registry.rs:
 *   - sync_once: pull() -> apply() -> commit_pulled() + commit_daemon_pull() -> push()
 *   - pull() buffers pulled legacy records, shared records, mirrors, and pending cursor in memory.
 *   - commit_pulled() / commit_daemon_pull() persist mirrors and cursors ONLY AFTER apply() succeeds.
 *   - An older app sharing state.sqlite may advance persistedCursor past shared collections it skips,
 *     while daemonCursor in registry.sqlite remains behind so the daemon still pulls and merges them.
 *   - An unknown collection advances daemonCursor (preventing a tight long-poll loop) and records
 *     unseenFirstSeq so a newer build replays from unseenFirstSeq - 1 once it knows the collection.
 *)
EXTENDS Naturals

VARIABLES
    serverVersion,     \* Server has change at seq=1
    persistedCursor,   \* state.sqlite config.cursor persisted on disk (0 or 1)
    daemonCursor,      \* registry.sqlite daemon_cursor persisted on disk (0 or 1)
    pendingCursor,     \* Buffered cursor from pull(), not yet persisted
    inMemoryPulled,    \* BOOLEAN: pulled legacy change waiting for apply()
    inMemoryShared,    \* BOOLEAN: pulled shared change waiting for apply()
    localApplied,      \* BOOLEAN: legacy change committed to local store
    sharedApplied,     \* BOOLEAN: shared change committed to registry.sqlite
    collectionKnown,   \* BOOLEAN: whether this build recognizes the shared collection
    unseenFirstSeq,    \* 0 (none) or 1 (first unseen seq recorded in registry.sqlite)
    syncPhase          \* "Idle" | "Pulled" | "Applied" | "FailedAfterPull"

vars == <<
    serverVersion, persistedCursor, daemonCursor, pendingCursor,
    inMemoryPulled, inMemoryShared, localApplied, sharedApplied,
    collectionKnown, unseenFirstSeq, syncPhase
>>

Init ==
    /\ serverVersion = 1
    /\ persistedCursor = 0
    /\ daemonCursor = 0
    /\ pendingCursor = 0
    /\ inMemoryPulled = FALSE
    /\ inMemoryShared = FALSE
    /\ localApplied = FALSE
    /\ sharedApplied = FALSE
    /\ collectionKnown \in {FALSE, TRUE}
    /\ unseenFirstSeq = 0
    /\ syncPhase = "Idle"

\* An older desktop app runs while daemon is paused, applies legacy records, and advances
\* state.sqlite's persistedCursor past shared collections without touching registry.sqlite.
OldAppSkipsShared ==
    /\ syncPhase \in {"Idle", "Applied", "FailedAfterPull"}
    /\ persistedCursor < serverVersion
    /\ persistedCursor' = serverVersion
    /\ localApplied' = TRUE
    /\ UNCHANGED <<
        serverVersion, daemonCursor, pendingCursor, inMemoryPulled,
        inMemoryShared, sharedApplied, collectionKnown, unseenFirstSeq, syncPhase
       >>

\* A newer build that recognizes the previously unknown collection starts up.
UpgradeKnowsCollection ==
    /\ syncPhase \in {"Idle", "Applied", "FailedAfterPull"}
    /\ ~collectionKnown
    /\ collectionKnown' = TRUE
    /\ syncPhase' = "Idle"
    /\ UNCHANGED <<
        serverVersion, persistedCursor, daemonCursor, pendingCursor,
        inMemoryPulled, inMemoryShared, localApplied, sharedApplied, unseenFirstSeq
       >>

\* pull() fetches changes from min(persistedCursor, daemonCursor, replay_since) into memory
\* WITHOUT advancing either persisted cursor.
Pull ==
    /\ syncPhase \in {"Idle", "Applied", "FailedAfterPull"}
    /\ LET needLegacy == persistedCursor < serverVersion
           needShared == (daemonCursor < serverVersion) \/ (collectionKnown /\ unseenFirstSeq = 1)
       IN /\ pendingCursor' = serverVersion
          /\ inMemoryPulled' = needLegacy
          /\ inMemoryShared' = (needShared /\ collectionKnown)
          /\ syncPhase' = "Pulled"
    /\ UNCHANGED <<
        serverVersion, persistedCursor, daemonCursor, localApplied,
        sharedApplied, collectionKnown, unseenFirstSeq
       >>

\* apply() commits local stores and registry.sqlite, then commits mirrors, cursors, and unseen seqs.
ApplyAndCommit ==
    /\ syncPhase = "Pulled"
    /\ localApplied' = (localApplied \/ inMemoryPulled)
    /\ sharedApplied' = (sharedApplied \/ inMemoryShared)
    /\ persistedCursor' = IF pendingCursor > persistedCursor THEN pendingCursor ELSE persistedCursor
    /\ daemonCursor' = IF pendingCursor > daemonCursor THEN pendingCursor ELSE daemonCursor
    /\ unseenFirstSeq' =
        IF ~collectionKnown /\ daemonCursor < serverVersion THEN 1
        ELSE IF collectionKnown /\ inMemoryShared THEN 0
        ELSE unseenFirstSeq
    /\ inMemoryPulled' = FALSE
    /\ inMemoryShared' = FALSE
    /\ syncPhase' = "Applied"
    /\ UNCHANGED <<serverVersion, pendingCursor, collectionKnown>>

\* apply() fails or crashes before commit: neither persistedCursor nor daemonCursor advances.
ApplyFailOrCrash ==
    /\ syncPhase = "Pulled"
    /\ inMemoryPulled' = FALSE
    /\ inMemoryShared' = FALSE
    /\ syncPhase' = "FailedAfterPull"
    /\ UNCHANGED <<
        serverVersion, persistedCursor, daemonCursor, pendingCursor,
        localApplied, sharedApplied, collectionKnown, unseenFirstSeq
       >>

Stutter == UNCHANGED vars

Next ==
    \/ OldAppSkipsShared
    \/ UpgradeKnowsCollection
    \/ Pull
    \/ ApplyAndCommit
    \/ ApplyFailOrCrash
    \/ Stutter

Spec == Init /\ [][Next]_vars

\* ---- Safety Invariants ----
\* Once a sync cycle completes cleanly ("Applied") with persistedCursor = serverVersion,
\* the legacy change MUST have been applied to the local store.
NoSilentDataLoss ==
    (syncPhase = "Applied" /\ persistedCursor = serverVersion) => localApplied

\* Once a sync cycle completes cleanly ("Applied") with daemonCursor = serverVersion for a known
\* collection and no pending unseen replay, the shared record MUST have been applied to registry.sqlite
\* even if an older app previously advanced state.sqlite's persistedCursor past it.
NoSilentSharedLoss ==
    (syncPhase = "Applied" /\ daemonCursor = serverVersion /\ collectionKnown /\ unseenFirstSeq = 0)
        => sharedApplied
====
