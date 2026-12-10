# Hub closed-loop repair plan (2026-12-10)

## Why

A 14-day read of the live hub (`~/.ferryx/hub/hub.sqlite`, 2026-11-26 to 2026-12-10) showed
that work goes into the hub and never comes out. Every queue has an intake and no working
exit:

| Queue | Evidence | Effect |
|---|---|---|
| Action loop (`autonomy.rs`) | `record_outcome` is called only from tests; the only non-test exit is the 72 h expiry | 0 items resolved, 79 expired, 37 pending; the same PR notice was re-injected every 30 min, up to 3 times each |
| Cron scheduler (`schedule.rs`) | `failure_backoff` caps at 1 h; nothing stops a job that keeps failing | `omon-playstore-daily-publish` failed 35 times in a row every 2 h, retrying a publish whose outcome was `PUBLISH_UNCERTAIN` |
| Supervisor dispatch (`supervisor/dispatcher.rs`) | every `Delivery::Refused` holds `awaiting_owner` and is never resent | 5 of 5 dispatches since the 2026-11-08 cutover were released within 30 s; no worker ever started |
| Model fallback (`meta/omo_client.rs`) | `OMON_OMO_FALLBACK_MODEL` equals `OMON_BACKGROUND_MODEL`; an exhausted model is called again on every turn | owner messages answered with "모델 사용량 한도" while judge, ingest and digest calls kept hitting the same exhausted pool (503 `no available accounts`) |
| Health (`readiness.rs`) | hub status reports `ok` while none of the above completes | a month of zero executed goals went unnoticed |

Already fixed on main and out of scope here: a missing `FERRYX_HUB_WORKSPACE` now registers
a machine workspace (`hub_runtime.rs` `lane_workspace_with`); cron failures open supervisor
goals instead of `lane.drive` lanes (`ccd079b5b`); repositories on disk become projects on
submission (`supervisor/discovery.rs`).

## Changes

Each change ships with unit tests in `crates/ferryx-hub` and keeps existing tests green.

### 1. Action loop: delivery closes the item

- When a lane event is receipted `lead_turn` or `supervisor_wake`, every `action_loop_outcomes`
  row whose `lane_event_id` is one of those events and whose status is `enqueued` moves to
  `executed` with detail `delivered: <reason>`. The lead's turn is the handling; a failed turn is
  already re-injected by the hub resume path, so the loop does not requeue it.
- `requeue_stale` keeps its contract (only `enqueued` rows), so delivered items are never shown
  again. Items still `enqueued` (never delivered) keep the 30 min requeue and 72 h expiry.
- Test: flush, admit to a lead turn, advance past `REQUEUE_AFTER`, flush again: nothing re-listed.

### 2. Cron circuit breaker and uncertain publishes

- A job whose last `CRON_BREAKER_THRESHOLD` (5) finished runs all failed with the same
  normalized failure signature is paused: `enabled = 0`, `next_run_at = NULL`, payload
  `paused_reason`, `paused_at`, `paused_signature`. One `cron_incidents` row of kind `paused`
  is opened, and the owner is told once through the existing incident notice path. A run that
  succeeds, or the owner re-enabling the job, clears the pause fields.
- A failed run of a publishing job (the existing `cron_remediate::publishing` rule) whose error
  or output carries `PUBLISH_UNCERTAIN` or the generic marker `FERRYX_CRON_UNCERTAIN` pauses the
  job at once with reason `uncertain_publish` and opens no remediation: a rerun could publish
  twice. The owner reconciles, then re-enables.
- Failure backoff scales with the job's own period: the ceiling is the larger of 1 h and the
  job's interval, so a 2 h job no longer retries on its normal cadence after repeated failures.
- Tests: five identical failures pause; four do not; differing signatures do not; an
  uncertain publish pauses on the first failure; a success clears the pause fields.

### 3. Supervisor dispatch: a refusal that typed nothing is retried

- `Delivery::Refused { code: CONTROL_CONFLICT }` for a request the hub itself did not revoke
  (`supervisor::delivery::check_before_typing` passes) is a transient busy pane: the goal goes
  back to `ready` after `REFUSED_RETRY_DELAY` (90 s), up to `REFUSED_RETRY_LIMIT` (5)
  refusals per goal revision. The detail names the attempt (`SEND_REFUSED_RETRY n/5`).
- A request the owner revoked (pause, cancel, correction), any other refusal code, or the
  sixth refusal holds `awaiting_owner` as before, with the refusal history in the detail.
- Nothing typed is the precondition, so a resend can never duplicate an instruction.
- Tests: a busy-pane refusal requeues with a delay and the dispatcher does not re-claim before
  it; the limit holds for the owner; an owner-revoked request is not retried.

### 4. Model availability breaker and a real fallback chain

- An error that reports a provider retry delay above the client maximum (`Server requested
  Ns retry delay`) or `no available accounts for this model` marks that model unavailable
  until `now + min(N, 6 h)` (30 min when no delay is given). The mark is in-process and logged
  once per window.
- Background roles (judge, convergence, owner ingest, action loop, cron agent turns) skip an
  unavailable model at once with a typed `MODEL_UNAVAILABLE` error instead of a network call.
- An owner turn's fallback chain skips unavailable models and never repeats the failed model;
  `OMON_DEFAULT_MODEL` joins the chain when the primary is the background model, so a chain is
  never one model long when another is configured.
- Readiness reports `MODEL_FALLBACK_SAME_AS_PRIMARY` when every configured fallback equals the
  primary or the background model.
- Tests: retry-delay parsing; skip while unavailable and recover after the window; chain dedupe.

### 5. Readiness reports pipelines that do not complete

`readiness.rs` gains liveness checks that turn hub status `degraded` with a code and the
evidence count:

- `SUPERVISOR_DISPATCH_STALLED`: dispatches were claimed in the last 7 days and none reached
  `started` or `settled`.
- `CRON_JOB_PAUSED` / `CRON_JOB_FAILING`: a job paused by the breaker, or an enabled job with
  `consecutive_failures >= 3`.
- `ACTION_LOOP_UNDELIVERED`: action-loop items enqueued for more than 24 h.

Tests seed each state and assert the code.

## Verification

- `cargo test -p ferryx-hub` and `cargo check --manifest-path src-tauri/Cargo.toml` on a host
  from `scripts/pick-build-host.sh`; nothing builds on the Mac.
- After the next release reaches the daemon, re-run the 14-day queries in the appendix: the
  action loop shows `executed` rows, paused jobs appear instead of 2-hourly failures, and a
  goal reaches `started`.

## Operations outside this change

These are state, not code, and need the owner:

- `omon-playstore-daily-publish`: reconcile the nine `PUBLISH_UNCERTAIN` items before re-enabling.
- `vultr-build-destroy-20261205` failed on 2026-12-05; confirm the server is gone.
- Relay account answered `402 REMOTE_SUSPENDED`; paired hosts are `MACHINE_OFFLINE`.
- `OMON_OMO_FALLBACK_MODEL` should name a model on another provider or account pool.

## Appendix: queries

```sql
SELECT status, count(*) FROM action_loop_outcomes WHERE enqueued_at >= :since GROUP BY 1;
SELECT job_id, count(*), sum(status = 'succeeded') FROM cron_runs WHERE started_at >= :since GROUP BY 1;
SELECT state, count(*) FROM supervisor_dispatches GROUP BY 1;
```
