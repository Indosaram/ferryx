# Journal schema step 56 — inbox, queued sends, deduplication and receipts

## Which store, and why it is not a SQL migration

These daemon-owned records live in `<data>/team-machine-state.v1.json`, implemented by
`remote::companion_state`, alongside `machine-operations.v1.json`. They are available without a
running hub. No hub SQL migration number is consumed.

Both `Store` and `Record` in the machine operation journal retain `#[serde(deny_unknown_fields)]`.
Adding even optional, populated fields there would prevent a step-55 daemon from opening the file.
The companion therefore owns all new-only fields. The baseline journal still emits exactly the
step-55 fields and schema stamp; a legacy daemon reads and persists it without touching the
companion. Missing baseline fields continue to use their existing step-55 defaults.

## The step

| Companion field | Added by | Initial value |
|---|---|---|
| `version` | step 56 | `1` |
| `schema_step` | step 56 | current companion step (`57` in this build) |
| `reconcile_epoch` | step 56 | `0` |
| `inbox_items: BTreeMap<String, InboxRecord>` | step 56 | empty map |
| `pending_sends: BTreeMap<String, PendingSendRecord>` | step 56 | empty map |
| `git_write_receipts: BTreeMap<String, GitWriteReceiptRecord>` | step 56 | empty map |
| `retirement_receipts: BTreeMap<String, RetirementReceiptRecord>` | step 56 | empty map |
| `input_dedup: BTreeMap<String, InputDedupSnapshot>` | step 56 | empty map |
| `expired_before_ms` | step 56 | `0` |

All companion timestamps are injected unsigned milliseconds. Existing baseline receipt timestamps
remain seconds and reconciliation converts them with saturating multiplication. Companion records
are self-contained serde types, independent of the parallel protocol implementation.

## How the step is applied

1. A missing companion reads as an empty version-1, step-57 state without writing a JSON file.
2. Each read-modify-write takes the handle's `parking_lot::Mutex`, then an exclusive
   `std::fs::File::lock` on a stable sibling `tx.lock` file, and re-reads the current bytes.
3. Writers reuse `auth::write_private_json`: private sibling temporary file, `sync_all`, and atomic
   rename over the destination, including Windows replacement without first deleting the original.
   The shared SSH `private_file` helper (exported as `crate::ssh::helper_runtime::private_file`)
   restricts Unix modes to `0600` and Windows ACLs to the owner; its directory is private before any
   staging file is created. Unix directory synchronization is required after publication.
4. Unknown versions, schema steps, fields, or malformed JSON return `CompanionStateError::Corrupt`.
   No replacement is written over corrupt bytes. Rejected edits likewise leave the file intact.
5. All APIs are blocking. Async callers use `crate::ipc::run_blocking`. Lock order is baseline journal
   then companion; companion update closures must never call back into the journal.

## Field compatibility

Baseline `pending_inputs` and step 55 are unchanged. The literal `Step55Store` and `Step55Record`
test types each deny unknown fields. The populated upgrade/downgrade test fills every companion map,
parses the baseline with those types, simulates a legacy write, and reconciles on re-upgrade.

`PendingSendRecord` binds the baseline composite key, device, request and digest. A queue row is
eligible only while `awaiting_dispatch` is true, `dispatch_started_at_ms` and `completed_at_ms` are
absent, and `outcome_unknown` is false. Recovery exposes it for fresh authorization; it never sends
input. A dispatch marker, missing row or identity mismatch produces terminal `OutcomeUnknown`.

## Retention

The retention interval is `604_800_000` milliseconds. Only resolved inbox answers, completed sends,
completed Git write receipts and completed baseline operation results older than the interval are
eligible. Baseline operations become existing `ResultExpired` tombstones, preserving deduplication.
The horizon advances monotonically in `expired_before_ms` whenever an eligible receipt is purged.
`check_request_id_freshness(request_id, issued_at_ms)` returns `REQUEST_ID_EXPIRED` strictly before
that horizon; the boundary itself remains fresh.

Open asks, active or undispatched sends, unknown outcomes, active custody, unpurged retirement
receipts and active deduplication snapshots survive indefinitely. No other companion map is pruned
by the time-based policy. Tests inject thirty days of elapsed time without sleeping.
