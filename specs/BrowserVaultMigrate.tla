---- MODULE BrowserVaultMigrate ----
(*
 * Ferryx Browser Vault First-Open Migration concurrency & crash safety model.
 * Mirrors crates/ferryx-browser/src/browser/vault/migrate.rs (post-#76/#78):
 *   - open_or_migrate_with_owner acquires OS file lock (vault.json.migrate.lock)
 *     and re-checks legacy_path.exists() under the lock before decrypt/import/rename.
 *)
EXTENDS Naturals

CONSTANTS
    Callers \* e.g. {"t1", "t2"}

None == "None"

VARIABLES
    legacyExists,     \* BOOLEAN (vault.json on disk)
    backupExists,     \* BOOLEAN (vault.json.migrated-<ts>)
    brokerHasRecords, \* BOOLEAN (records imported & verified in daemon broker)
    lockHolder,       \* Callers \cup {None}
    \* Per-caller state: "Idle" | "LockAcquired" | "VerifiedImport" | "Migrated" | "NoLegacy" | "SpuriousErr"
    callerState

vars == <<legacyExists, backupExists, brokerHasRecords, lockHolder, callerState>>

Init ==
    /\ legacyExists = TRUE
    /\ backupExists = FALSE
    /\ brokerHasRecords = FALSE
    /\ lockHolder = None
    /\ callerState = [c \in Callers |-> "Idle"]

\* Fast-path skip when vault.json is already gone, or acquire migration lock and re-check
AcquireLockOrSkip(c) ==
    /\ callerState[c] = "Idle"
    /\ IF ~legacyExists THEN
           /\ callerState' = [callerState EXCEPT ![c] = "NoLegacy"]
           /\ UNCHANGED lockHolder
       ELSE
           /\ lockHolder = None
           /\ lockHolder' = c
           /\ callerState' = [callerState EXCEPT ![c] = "LockAcquired"]
    /\ UNCHANGED <<legacyExists, backupExists, brokerHasRecords>>

\* Re-check legacy_path.exists() under lock; if migrated by peer, release lock cleanly
ReCheckAndImport(c) ==
    /\ callerState[c] = "LockAcquired"
    /\ lockHolder = c
    /\ IF ~legacyExists THEN
           /\ lockHolder' = None
           /\ callerState' = [callerState EXCEPT ![c] = "NoLegacy"]
           /\ UNCHANGED brokerHasRecords
       ELSE
           /\ brokerHasRecords' = TRUE
           /\ callerState' = [callerState EXCEPT ![c] = "VerifiedImport"]
           /\ UNCHANGED lockHolder
    /\ UNCHANGED <<legacyExists, backupExists>>

\* Rename legacy vault.json -> backup while holding lock, then release lock
RenameToBackup(c) ==
    /\ callerState[c] = "VerifiedImport"
    /\ lockHolder = c
    /\ IF legacyExists THEN
           /\ legacyExists' = FALSE
           /\ backupExists' = TRUE
           /\ lockHolder' = None
           /\ callerState' = [callerState EXCEPT ![c] = "Migrated"]
       ELSE
           /\ lockHolder' = None
           /\ callerState' = [callerState EXCEPT ![c] = "SpuriousErr"]
           /\ UNCHANGED <<legacyExists, backupExists>>
    /\ UNCHANGED brokerHasRecords

Stutter == UNCHANGED vars

Next ==
    \/ \E c \in Callers : AcquireLockOrSkip(c)
    \/ \E c \in Callers : ReCheckAndImport(c)
    \/ \E c \in Callers : RenameToBackup(c)
    \/ Stutter

Spec == Init /\ [][Next]_vars

\* ---- Safety Invariants ----
NeverRenameBeforeVerified == (~legacyExists) => brokerHasRecords
BackupAlwaysPreserved == (~legacyExists) => backupExists
NoSpuriousConcurrentFailure == \A c \in Callers : callerState[c] # "SpuriousErr"
====
