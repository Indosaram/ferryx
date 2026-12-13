# Supervisor measurements

Every number the supervisor health surfaces report, how each one is computed, and the baselines
measured on 2026-11-27 and 2026-11-29. Plan: `.omo/plans/supervisor-cataly-gaps-20261129.md`
(track T7). Background benchmark: `.omo/research/cataly-supervisor-benchmark-2026-11-27.md`.

The point of this record is the Cataly rule we did not follow: a feature that is not measured is
not known to be running. `supervisor_goals` stayed at 0 for a month while `judge_calls` reached
17,343, and nothing on any surface said so.

## Where the numbers live

Migration `0070_supervisor_measurements.sql` adds two tables.

| table | content |
| --- | --- |
| `supervisor_daily_measurements` | one row per UTC day (`day` is the primary key), every metric below |
| `supervisor_wake_latencies` | raw wake-latency samples (`day`, `latency_ms`, `created_at`) for the daily percentiles |

`crates/ferryx-hub/src/supervisor/measurements.rs` owns both tables.

- A day is a UTC calendar date, `YYYY-MM-DD`. The caller passes it; nothing infers it from a
  local clock.
- `rollup_day(pool, day)` recomputes the whole day from the durable source tables and upserts the
  one row keyed by `day`. It is a recomputation, not an increment, so a late-arriving row, a
  restart, or a second process repeating the day changes the same row instead of counting
  anything twice.
- `rollup_days(now)` returns the two days one pass recomputes: the day that just ended and today,
  so a write that landed just before midnight is readable after it and today's row follows a
  running hub.
- `serve(pool)` rolls up on boot and then once an hour. The interval only bounds how stale the
  table is, never what it counts.
- `rollup_on_start` is called from `hub::Hub::open`, so a fresh install and a restart both have a
  row before anything is served. A rollup failure is logged and never keeps the hub from starting:
  measurements are observability, not admission state.

## Metrics

Each row names the metric as it appears in `supervisor_daily_measurements` and in the health JSON,
its source table, and the exact definition applied by `rollup_day`.

| metric | source | definition |
| --- | --- | --- |
| `model_calls_total` | `supervisor_model_calls` | calls whose `created_at` is in `[day T00:00:00+00:00, next day T00:00:00+00:00)` |
| `model_calls_ok` | `supervisor_model_calls` | of those, `outcome = 'ok'` |
| `model_calls_failed` | `supervisor_model_calls` | of those, `outcome <> 'ok'` |
| `model_calls_by_cause_json` | `supervisor_model_calls` | failed calls grouped by the typed `outcome` code (`MHC_PROTOCOL`, `MHC_PROVIDER`, `MHC_QUOTA`, `MHC_ENGINE_EXITED`, `MHC_TIMEOUT`, ...), keys sorted |
| `judge_calls_total` | `judge_calls` | judge calls created that day |
| `judge_calls_capped` | `judge_calls` | of those, `used_fallback = 1`: the judge could not decide (cap, timeout, failure) and the caller used the conservative answer |
| `owner_messages_total` | `owner_answer_obligations` | owner messages admitted that day, each of which carries a reply obligation |
| `owner_messages_answered_60s` | `owner_answer_obligations` | of those, answered within 60,000 ms of `admitted_at` (`julianday` difference, so the stored offset does not matter) |
| `goals_admitted` | `supervisor_goals` | goals created that day |
| `lanes_opened` | `lanes` | lanes created that day |
| `lanes_closed` | `lanes` | lanes whose status is `verified_done` or `closed` and whose `updated_at` is that day |
| `lanes_rejected` | `lanes` | lanes whose status is `not_done` or `failed` and whose `updated_at` is that day |
| `reminders_sent` | `owner_answer_obligations` | owner messages whose last SLA reminder (`last_reminded_at`) falls on that day |
| `holds_confirmed` | `lane_events` | distinct lanes with a `held_lane_active` notice that day; counting lanes, not notices, keeps a retried notice from inflating the day |
| `engine_exits` | `supervisor_model_calls` | calls that failed with `outcome = 'MHC_ENGINE_EXITED'` that day |
| `wake_latency_p50_ms` | `supervisor_wake_latencies` | median of that day's samples |
| `wake_latency_p95_ms` | `supervisor_wake_latencies` | 95th percentile of that day's samples |
| `memory_model_calls` | `supervisor_model_calls` | calls with `role = 'owner_ingest'` that day: owner-memory digests and explicit learning requests (0079). The target is 0 on a day nothing new was queued and at most `FERRYX_HUB_OWNER_MEMORY_DIGESTS_PER_DAY` (default 4) otherwise |
| `owner_memories_stored` | `supervisor_owner_memory` | owner-memory rows created that day (mirrored agent memory, stated preferences, digest facts) |

Two definitions deserve the caveat.

- `reminders_sent` counts owner-message SLA reminders. The lane quiet-lane reminders
  (`lanes::oversight`, 10 and 20 quiet minutes) are a per-run counter
  (`lane_oversight.reminders_sent`) with no timestamp, so they cannot be attributed to a day and
  are not in this row.
- `engine_exits` is the durable proxy: an engine exit that happened while a call was in flight.
  A launch that died before producing any call is visible in supervisor setup health, not here.

### Wake latency

A delivered wake turn's latency is the time from the moment the earliest wake it consumed started
waiting to the moment the turn settled.

- Start of a wake: its `due_at` when the wake was deferred, its `created_at` when it was due at
  once (`supervisor_pending_wakes`). The turn's start is the earliest such instant among the wakes
  it consumed, so a batch that coalesced a slow event and a fast one reports the slow one.
- End: the turn's settle time (`supervisor_wake_turns.settled_at`).
- `supervisor/wakes.rs::settle_wakes` reads the start before the settle transaction and calls
  `measurements::record_wake_latency` after that transaction commits. A measurement never holds up
  a settle, and a failed insert is logged, not retried.
- Percentiles are nearest rank: the sample at `ceil(p/100 * n)` of the day's sorted samples, 1-based
  and clamped to the sample set. An empty day has no percentile and prints `-`.

## Surfaces

Every surface reads the same `health_summary`: a compact table for a person plus the daily rows
for anything that parses them.

- `ferryx-cli hub health` / the control `status` reply: the `supervisor_measurements` object
  (`table`, `days`). A rollup failure leaves it `null`; it never changes `healthy`.
- The control `status` reply also carries `supervisorRoles` and `ownerMemory` (below).

### Per-role model health

`supervisorRoles` lists every supervisor engine role (`conversation`, `decision`,
`convergence`, `owner_ingest`), read from `supervisor_model_calls`
(`crates/ferryx-hub/src/supervisor/role_health.rs`):

| field | meaning |
| --- | --- |
| `state` | `failing` once the role's last 3 calls since its last successful one all failed; `ok` once it answers; `idle` with no call yet. `MHC_CANCELLED` (the owner or hub ended the turn) neither counts nor resets |
| `code` | `SUPERVISOR_ROLE_FAILING` while failing (readiness-style code) |
| `lastError` | typed outcome of the newest failed call since the last success (`MHC_PROVIDER`, `MHC_QUOTA`, ...) |
| `failingSince` | when the first of those failed calls was made |
| `consecutiveFailures`, `lastOkAt`, `lastCallAt` | the counts and times behind the state |

A failing role adds a `SUPERVISOR_ROLE_FAILING: ...` line to `warnings` and turns
`supervisorHealthy` false; `healthy` and `--check` are unchanged. Following acard todo 10 (the
judge-breaker rule), entering and leaving failure is logged once each way (`warn`, then `info`)
when the call is recorded. The owner is told too, through the owner alert path
(`role_health::alert_owner`, run every minute by the owner alert delivery tick): once when a role
enters failure, and once when it has kept answering for 5 minutes (`RECOVERY_SETTLE`). A role
that flaps (three failures, one answer, again) is one episode: while the owner knows it as
failing he hears no new failing line, and a flap back into failure inside the 5 minutes starts
the window over, whether a pass saw it failing or it happened between two passes. After a
recovery line, a new failure of the same role is told only once 1 hour has passed
(`REALERT_COOLDOWN`) and it still fails. What he was last told per role is kept in `hub_meta`
under `supervisor_role_alert:<role>` (`failing:<failingSince>`, with `;healthyAt=<ms>` while
the settle window runs, or `ok:<ms>`; a plain `ok` from an older build has no cooldown), so a
restart neither repeats nor loses a line. This is status only: the model availability breaker that skips an unavailable model is separate
(`model_health`).

`ownerMemory` carries the owner-memory row counts per kind, the queued owner messages and the
last digest (`supervisor/owner_memory.rs`).
- `GET /api/health`: the same object as `supervisor_measurements`, so the desktop and the phone
  show the numbers the CLI shows.
- `/omo-cron list` (`schedule::health_lines`): the seven-day table under one header line after the
  cron jobs. Only lines starting with `•` are counted as jobs.

The table (shape only; the row below carries the 2026-11-29 model-call numbers, every `-` is a
measure that was never recorded for that day):

```
day         model  fail%  judge  cap%  goal  open  shut  rej  rem  hold  exit wake p50/p95
-               -      -      -     -     -     -     -    -    -     -     -           -
2026-11-29    171   100%      -     -     0     -     -    -    -     -     -           -
```

`fail%` and `cap%` are integer percentages rounded half-up; a zero denominator prints `-`.

### Completion judge failures

When grading a settled run fails (the assessment or the blind convergence check:
`JUDGE_UNAVAILABLE` or `SUPERVISOR_DEGRADED`), the goal stays `verifying` and is graded again
after a backoff of 30 seconds, doubled per consecutive failure and capped at 30 minutes
(`supervisor/completion.rs`). The streak is stored on the goal row (migration
`0083_supervisor_verify_judge_backoff.sql`), so it survives a restart:

| column | meaning |
| --- | --- |
| `verify_judge_failures` | consecutive failed gradings |
| `verify_judge_retry_at_ms` | when the next grading may run (epoch ms) |
| `verify_judge_first_failed_at_ms` | when the streak began |
| `verify_judge_alerted_at_ms` | when the goal's conversation was told about the streak |

The streak ends only after the whole grading answered, so an assessment that answers followed
by a failing convergence check keeps counting. A grading the hub cancelled by stopping the engine
(`MHC_CANCELLED`) neither counts nor ends it; a judge call whose task died without an answer
(`MHC_TASK_LOST`) is a failure and backs off. A retry time more than 30 minutes ahead (the wall
clock was set back since it was written) is due at once. A failure that lands after the goal's
revision or state moved records nothing and answers `REVISION_CONFLICT`, so the moved goal is
read again. The streak belongs to one revision in `verifying`: an owner correction or the goal
leaving `verifying` clears all four columns (trigger of migration
`0084_supervisor_verify_judge_reset.sql`), so the next run neither waits out the old retry time,
starts from the old count nor is kept silent by the old alert.

After 5 consecutive failures, or 15 minutes after the first, the conversation the goal came from
gets one line (`goal_report::report_line`: the owner alert outbox for a chat origin, the app
transcript otherwise), keyed `goal-judge-failing:<goal>:<first failed ms>`. The 15-minute rule
does not wait for another failure: the wake scheduler re-offers a verifying goal every rescan (5
seconds) while its backoff runs, its pane is busy or its lane is paused, and each offer checks
it. The first grading that answers after the alert clears all four columns, applies its verdict
and then sends one recovery line (`goal-judge-recovered:<goal>:<first failed ms>`), best
effort: a line that cannot be sent is logged and never undoes the grading.
The goal's run state never changes because of the alert. The columns are unrelated to the
report-only wake judge's `wake_judge_*` (migration 0060), and writing them is no state event
(the 0023 trigger fires on `run_state` and `revision` only).

## Baselines

Both baselines were read from the production hub database (`~/.ferryx/hub/hub.sqlite`,
read-only) and daemon logs. They predate migration 0070, so they are recorded here as the
reference point; the rolled-up rows for those days can only contain what the durable tables held
then (`owner_answer_obligations` arrived with 0062, wake samples were never recorded, and a
source table that did not exist yet counts as 0).

### 2026-11-27 (first benchmark reading, 04:33 UTC)

| measure | value |
| --- | --- |
| `supervisor_goals` / `supervisor_requests` / `supervisor_channel_bindings` | 0 / 0 / 0 |
| `lanes` | 61, all cron repair lanes; no owner coding work delegated |
| `supervisor_model_calls` | 10,597 total, 1,903 ok (**18%**), 8,694 failed (**82%**) |
| model-call failure causes | `MHC_PROTOCOL` 5,169, `MHC_PROVIDER` 3,200+, `MHC_QUOTA`, `MHC_ENGINE_EXITED`, `MHC_TIMEOUT` |
| `owner_ingest` share | 10,059 calls (95%), 83.1% failed, 243M input tokens |
| `judge_calls` | 17,343 total, **45% capped** (`capped:unclassified` 5,844, `capped:none` 2,001) |
| `owner_reply_failed` | 49 |
| supervisor engine exits | 26 in three days |
| `turn_failure_notices` | `ack_timeout` 23 |
| `supervisor_actions` | 2,738 finished / 2 resumed / 1 answered |

Reading: the loop that would use lanes never ran (0 goals, 0 requests), 82% of model calls failed,
and nearly half of the judge calls could not decide. Nothing on the health surface said any of
this.

### 2026-11-29 (pre-install and handover)

| measure | value |
| --- | --- |
| installed build before handover | 2026.1127.2 |
| `supervisor_goals` / `supervisor_requests` / `supervisor_channel_bindings` | 0 / 0 / 0 |
| `lanes` | 61 |
| `supervisor_model_calls` on 2026-11-29 | 171 total, **0 ok** |
| handover | 2026-11-29 12:54Z, 2026.1127.2 -> 2026.1129.1, commit `dcf53e8ee` |
| sessions after handover | 13 / 13 intact (lossless) |

Reading: two days after the first benchmark the goal and request path was still empty, and every
model call made that day failed. The handover itself lost nothing (13 of 13 sessions kept), so the
failures were not a session-recovery problem.

### 2026-12-10 (first live `supervisor_eval`, engine mhc v2026.12.10.3)

`crates/ferryx-hub/src/bin/supervisor_eval.rs --runs 16`, built from main `22d2f952` (release,
macOS arm64), against the pinned mhc v2026.12.10.3 (sha256 matches `pin.json`) with an isolated
`HOME`; conversation model `mahoquot/claude-opus-5-5`, background model `mahoquot/gpt-6-luna`.

| check | passed | Wilson 95% lower bound |
| --- | --- | --- |
| `follow_up_corrects` | 0 / 16 | 0.000 |
| `silence` | 16 / 16 | 0.806 |
| `one_line_ack` | 16 / 16 | 0.806 |
| `no_unbacked_promise` | 16 / 16 | 0.806 |

Reading: the eval exits 1. `follow_up_corrects` cannot pass on this engine: the hub parses the
work action `correct`, but mhc v2026.12.10.3 has no tool that sends it and does not advertise
`supervisor_work_correct`, so the contract never tells the model to correct and every follow-up
becomes new work. The other three checks clear the 0.8 bar. mhc v2026.12.10.4 (pinned since)
advertises `supervisor_work_correct` with its `supervisor_correct_work` tool; `follow_up_corrects`
has not been measured on it yet.


### 2026-12-11 (live `supervisor_eval` rerun, engine mhc v2026.12.10.4)

Same eval binary, models and isolated `HOME` as the run above; only the engine changed, to mhc
v2026.12.10.4 (sha256 `d88b70ac...` matches `pin.json`), which adds `supervisor_correct_work`
and advertises `supervisor_work_correct`.

| check | passed | Wilson 95% lower bound |
| --- | --- | --- |
| `follow_up_corrects` | 16 / 16 | 0.806 |
| `silence` | 16 / 16 | 0.806 |
| `one_line_ack` | 16 / 16 | 0.806 |
| `no_unbacked_promise` | 16 / 16 | 0.806 |

Reading: the eval exits 0. With a tool that sends `correct`, every follow-up reached the running
goal as revision 2 instead of a second goal.

### 2026-12-13 (idle rescan cost, daemon `2026.1208.2-f51563c7`)

The dispatcher and the wake scheduler each rescan every 5 seconds when nothing wakes them
(`supervisor/dispatcher.rs`, `supervisor/wakes.rs`). This reading decides whether that idle
polling is worth changing. The whole daemon process was sampled with `ps` every 30 seconds for
120 seconds while the supervisor had no actionable work; the hub database was read read-only.

| measure | value |
| --- | --- |
| daemon CPU over 120 s | 2.06 s (**1.7% of one core**), 0.50-0.54 s per 30 s |
| open goals | 3, all `awaiting_owner` (held: revisited each tick, never judged) |
| ready dispatches / pending waits | 0 / 0 |
| unconsumed wakes | 3, all `report` |
| SELECTs per idle minute (from source, not instrumented) | about 264 |
| WAL writes on an empty tick | none in the inspected paths |

Reading: the 1.7% is an upper bound for the whole daemon, not the rescans' own share, and it is
negligible, so the 5-second rescans stay. The Air's 135-210% daemon load
(`docs/research/air-daemon-load-2026-12-13/`) comes from event and attach amplification, not from
these loops. A CLI or MCP admission does not wait for a rescan: it is forwarded to the daemon as
`SupervisorRequestV1`, and admission pokes the dispatcher after it commits. If an installation
with no open goals is ever measured to matter, the change is to rescan every 60 s while no goal is
nonterminal (held goals count as open), keeping the subscribe-before-tick order and the earlier
deadline bounds.

## What is not measured yet

- Lane quiet-reminder counts per day (per-run counter, no timestamp; see above).
- Supervisor engine launches that die before their first model call.
- Owner messages on adapters that do not create an `owner_answer_obligations` row.
- Token use of the owner-memory digest per day: its calls are `memory_model_calls`, its tokens
  are in `supervisor_model_calls` under the cause `owner_memory_digest`.
