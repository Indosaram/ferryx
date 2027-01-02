# Hub work core

How the hub moves a piece of work. The code is `crates/ferryx-hub-work`: `decide` is the only
transition function (pure: no I/O, no clock) and `store` writes its effects in one transaction.
Nothing else writes work state.

## One state: a phase and open blocks

Phases: `queued`, `sending`, `running`, `checking`, `done`, `cancelled`. The last two are final.
A block never changes the phase, and the hub starts the next step only when none is open.
`run_state` and a goal's `lanes.status` are outputs derived from phase and blocks
(`src/project.rs`).

A `queued` goal always has one `ready` dispatch for the current request, or an
`owner_decision` block saying there is nothing to send. An observed goal watches a session the
owner handed over: nothing is ever typed into it.

## Blocks

| Kind | Released by | Owner actions | Limit or notice |
| --- | --- | --- | --- |
| `owner_pause` | owner | resume, cancel | answered by the owner's own command |
| `ceiling_pause` | owner | resume, cancel | notice |
| `unknown_send` | owner | resend, delivered, cancel | notice |
| `owner_decision` | owner | approve, correct, cancel (unmapped host: map_host, cancel; nothing to send or too long: correct, cancel) | notice |
| `worker_question` | owner | live run: answer, cancel; ended run: correct, cancel | notice |
| `grant_missing` | owner | approve, retry, cancel | notice |
| `limit_reached`, `run_failed` | owner | retry, correct, cancel | notice |
| `setup_missing` | owner, or the clock (3 retries, 60 s apart) | retry, correct, cancel | notice |
| `host_unreachable` | host | correct, cancel | 1 h |
| `child_goal`, `external_event` | dependency | correct, cancel | 24 h |
| `capacity` | capacity | correct, cancel | 30 min |
| `checker_unavailable` | clock | retry, correct, cancel | 1 h |
| `objection_window` | clock | correct, cancel | 300 s, 0 for a plan part; then done |

A passed limit adds one notice and keeps the goal where it is. An owner block is reminded once,
24 h after its first notice. Deadlines: `sending` 2 min, `checking` 60 min, `running` 240 min
wall time. All constants are in `src/limits.rs`.

There is no command to map a host: pair that computer with the one running the supervisor; the
hub maps it the next time it opens. A worker's question is answered in the supervisor chat with
`answer <code> <number>`.

## Commands

| Command | What it does |
| --- | --- |
| `Admit` | Creates the goal: `queued`, or `running` for an observed session |
| `Claim` | `queued` without blocks to `sending`, with a run |
| `NotSent` | Gives the claim back; the 6th refusal opens `run_failed` |
| `Started` | `sending` to `running` |
| `SendUnknown` | Opens `unknown_send`; nothing is resent on its own |
| `Steer`, `Steered`, `SteerUnknown`, `SteerRefused` | Types a correction into a live run and records how that went |
| `Asked` | A live run waits on the owner |
| `RunEnded` | Success goes to `checking` (or `queued` if a correction is owed); failure to `queued`; unknown opens `unknown_send` |
| `ObservedEnded` | A handed-over session finished or its pane is gone |
| `DependencyEnded` | A child goal or external event ended |
| `CheckPassed`, `CheckFailed`, `Finish` | Opens the objection window, queues a correction, or ends as `done` |
| `Overdue` | A block's time passed |
| `OpenBlock`, `CloseBlock`, `ClockRetry`, `ReleasePartHold` | Hub-side block changes, clock retry, and a plan approval reaching a part |
| `Pause`, `Resume` | Owner pause; the phase is kept |
| `Correct` | New request revision; unsent work is replaced; `checking` goes to `queued` |
| `Retry`, `Approve`, `Answer`, `ResolveSend` | The owner releases the matching block |
| `Cancel` | `cancelled`: blocks closed, worker asked to stop, open parts cancelled |

Owner commands carry the revision the owner saw. Worker results carry request, generation and
run ids; a stale one is refused and writes nothing. Only the holder applies commands.

## Outbox

Effects outside the database happen after the commit and are found again after a crash. Owner
notices are rows of `work_outbox` with a unique `notice_key`, written in the command's
transaction. The relay in `ferryx-hub-supervisor` marks a row accepted in the transaction that
stores its message, so a crash does not send it twice. A failed handover retries after 10 s,
1 min, 5 min, then every 15 min.

## Upgrade

Only the hub converts the database (`storage::connect_for_hub`, under a lock on
`<db>.owner`). It first copies the database to `<db>.before-work-core`, then migrates (from
`0980_work_core.sql` on). Until then every other process gets `HUB_UPGRADE_PENDING` and writes
nothing; restart the hub to finish the update. Goals that were stopped at the upgrade are listed
to the owner in one message.

## Rollback

1. Stop the hub.
2. Install the previous build.
3. Replace the hub database with `<db>.before-work-core`.

Work admitted after the upgrade is lost, so say so in the release note.
