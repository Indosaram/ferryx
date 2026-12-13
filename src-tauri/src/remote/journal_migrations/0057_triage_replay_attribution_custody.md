# Journal schema step 57 — triage, replay, attribution and custody

## Which store, and why it is not a SQL migration

Step 57 extends the daemon's companion file `team-machine-state.v1.json`, not a hub SQL database
and not the strict step-55 baseline `machine-operations.v1.json`. See step 56 for atomic persistence,
private permissions, writer locking, corrupt-file refusal and downgrade compatibility. New-only
maps remain in the companion because removing `deny_unknown_fields` or emitting these fields in
the baseline would break the step-55 reader contract.

## The step

| Companion field | Added by | Initial value |
|---|---|---|
| `session_triage: BTreeMap<String, SessionTriageMark>` | step 57 | empty map |
| `replay_queue: BTreeMap<String, ReplaySafeEntry>` | step 57 | empty map |
| `attribution_tokens: BTreeMap<String, AttributionRecord>` | step 57 | empty map |
| `session_file_edits: BTreeMap<String, Vec<FileEditStamp>>` | step 57 | empty map |
| `worktree_custody: BTreeMap<String, CustodyRecord>` | step 57 | empty map |

`SessionTriageMark` records `episode`, `settled_at_ms`, `snooze_until_ms` and `revision`.
`ReplaySafeEntry` binds device, request, kind, digest, resource, issuance time and baseline revision.
Attribution ties edits to an actor and session. Custody records acquisition and explicit release;
retirement receipts record retirement and explicit purge independently of elapsed time.

## How the step is applied

`MachineOperationJournal::reconcile_with_companion(companion, now_ms)` is a blocking startup helper.
It reads the latest baseline under its transaction lock and updates the companion under its own
transaction lock, incrementing `reconcile_epoch` with checked arithmetic. The report exposes the
current baseline session revision so a caller can invalidate an older projected view. Pending send
and replay entries are refreshed against that revision, never used to roll the baseline backward.

The closed `ReplayClass` classification is conservative:

| Class | Exact operation kinds | Restart action |
|---|---|---|
| `PureStateMutation` | `settleSession`, `snoozeSession`, `markSessionSeen` | requeue pending baseline receipt |
| `QueuedInputIntent` | `queueSend` | expose intact, never-dispatched intent for reauthorization |
| `DispatchedInput` | `sendInput`, `answerInput` | terminal `OutcomeUnknown` |
| `ExternalSideEffect` | every other kind, including future unknown kinds | terminal `OutcomeUnknown` |

Only pure state mutations enter `replay_queue`. Queued input never enters it. Baseline startup load
keeps the two potentially safe classes pending for companion reconciliation and converts dispatched
input and external effects to `OutcomeUnknown`. A queued send with a dispatch marker is converted
to unknown immediately during reconciliation; neither a restart nor a later retry clears it.

Terminal baseline unknowns are persisted before publishing the companion update. If the process
dies between the two writes, the next reconciliation still sees an unsafe baseline receipt and
cannot dispatch its stale companion intent. This is ordered reconciliation, not a two-file atomic
transaction. A write failure is returned to the caller.

## Field compatibility

A legacy daemon can change baseline session revisions or complete operations while ignoring the
companion. On re-upgrade, baseline completion wins: obsolete replay entries disappear, completed
sends receive the baseline completion time, and terminal unknowns disable queued pickup. Replay
entries with no pending, digest-matched baseline receipt are removed. All unrelated populated
companion maps survive the downgrade round trip, including triage, attribution and custody.

The baseline `Store`, `Record`, field names and schema step remain compatible with the literal
strict step-55 test structs. No change is made to `pending_input.rs` or the step-55 migration.

## Retention

The selective step-56 policy also applies at step 57. Triage, replay, attribution, edit history,
custody, retirement and deduplication are not discarded merely because seven days elapsed. Replay
cleanup requires authoritative baseline evidence, and custody release and retirement purge remain
explicit state transitions. Unresolved `OutcomeUnknown` baseline receipts are never expired.
