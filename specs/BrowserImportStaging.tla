---- MODULE BrowserImportStaging ----
(*
 * Ferryx Browser Import Staging & Ingest formal model.
 * Mirrors (post-#75/#84):
 *   - crates/ferryx-browser/src/browser/import/staging.rs (StagingWriter: .partial -> rename .jsonl)
 *   - crates/ferryx-browser/src/browser/import/ingest.rs (ingest_pending: shreds .partial only when
 *     pid != self.pid /\ !is_process_alive(pid))
 *)
EXTENDS Naturals

VARIABLES
    writerState,      \* "Idle" | "WritingPartial" | "Finished" | "Crashed" | "FailedRename"
    writerAlive,      \* BOOLEAN
    partialExists,    \* BOOLEAN (written by PID=100)
    finalExists,      \* BOOLEAN (.jsonl)
    ingestedPartial,  \* BOOLEAN (ghost)
    shreddedLivePart, \* BOOLEAN (ghost)
    ingestedFinal     \* BOOLEAN

vars == <<writerState, writerAlive, partialExists, finalExists, ingestedPartial, shreddedLivePart, ingestedFinal>>

Init ==
    /\ writerState = "Idle"
    /\ writerAlive = TRUE
    /\ partialExists = FALSE
    /\ finalExists = FALSE
    /\ ingestedPartial = FALSE
    /\ shreddedLivePart = FALSE
    /\ ingestedFinal = FALSE

WriterStart ==
    /\ writerState = "Idle"
    /\ writerAlive
    /\ writerState' = "WritingPartial"
    /\ partialExists' = TRUE
    /\ UNCHANGED <<writerAlive, finalExists, ingestedPartial, shreddedLivePart, ingestedFinal>>

WriterFinish ==
    /\ writerState = "WritingPartial"
    /\ writerAlive
    /\ IF partialExists THEN
           /\ partialExists' = FALSE
           /\ finalExists' = TRUE
           /\ writerState' = "Finished"
       ELSE
           /\ writerState' = "FailedRename"
           /\ UNCHANGED <<partialExists, finalExists>>
    /\ UNCHANGED <<writerAlive, ingestedPartial, shreddedLivePart, ingestedFinal>>

WriterCrash ==
    /\ writerState = "WritingPartial"
    /\ writerAlive
    /\ writerAlive' = FALSE
    /\ writerState' = "Crashed"
    /\ UNCHANGED <<partialExists, finalExists, ingestedPartial, shreddedLivePart, ingestedFinal>>

\* Whether ingest reads a staged file, by its suffix
Reads(suffix) == suffix = ".jsonl"

\* Ingester (PID=200) shreds .partial ONLY when !is_process_alive(pid)
IngestFromOtherPid ==
    /\ ingestedPartial' = (ingestedPartial \/ (partialExists /\ Reads(".partial")))
    /\ IF partialExists /\ ~writerAlive THEN
           /\ partialExists' = FALSE
           /\ shreddedLivePart' = (writerState = "WritingPartial")
       ELSE
           UNCHANGED <<partialExists, shreddedLivePart>>
    /\ IF finalExists /\ Reads(".jsonl") THEN
           /\ finalExists' = FALSE
           /\ ingestedFinal' = TRUE
       ELSE
           UNCHANGED <<finalExists, ingestedFinal>>
    /\ UNCHANGED <<writerState, writerAlive>>

Stutter == UNCHANGED vars

Next ==
    \/ WriterStart
    \/ WriterFinish
    \/ WriterCrash
    \/ IngestFromOtherPid
    \/ Stutter

Spec == Init /\ [][Next]_vars

\* ---- Safety Invariants ----
NoPartialEverIngested == ~ingestedPartial
LiveWriterPartialNeverShredded == ~shreddedLivePart
WriterNeverFailsDueToPeerShred == writerState # "FailedRename"
====
