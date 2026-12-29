# Unified supervisor: startup conversion and setup

This runbook covers how an owner installation runs on the unified supervisor and how an
installation that still carries legacy supervision work is converted. It is separate from
`docs/hub-cutover.md`, which moves omo-gateway to the ferryx hub. Run that cutover first.

## The one intake

Which session answers a message, what happens while it is busy, and how work advances without you
are described in [supervisor-chat.md](supervisor-chat.md). Where this page says the engine answers
an owner conversation turn, that page is current: the turn runs in a supervisor pane session.

The unified supervisor is the only intake. Supervisor admission (`submit`, `adopt`, `message`)
takes the request. The dispatcher starts the worker. The wake scheduler resumes, grades and
closes goals.

The legacy intake no longer exists in the binary: the omo app-server never answers the owner
(Slack turns, `/omo-thread`, `/omo-steer`, also not when the engine is unavailable or the owner
has no supervisor identity yet; the owner gets a typed `SUPERVISOR_OWNER_ROUTE` or
`SUPERVISOR_NOT_SET_UP` notice instead), the legacy lane goal loop is gone, and the kibitzer no
longer wakes the owner lead (its unified digest stays). Lane events run in the supervisor engine;
a hub without an engine relays each one to the owner once as received, through the same report
delivery, instead of leaving it queued. A legacy goal approval is refused with
`LEGACY_LANE_HISTORICAL`.

## Startup conversion

Every hub generation converts the installation once when it starts. The supervisor dispatcher
waits for the conversion to finish before it starts any work. Nothing else is needed and there
is no command for it.

1. On an installation with legacy history (lanes, chat sessions or an omo import from before the
   supervisor), the first conversion marks which lanes the legacy intake owned: every lane that
   existed by then (or by an earlier version's recorded legacy stop), except cron remediation
   (`cron-fix-*`) and tracker issue lanes, which the hub itself runs. The mark is written once
   to `hub_meta` (`supervisor_legacy_lane_mark`) and never moves.
2. The legacy stop is recorded at once (`legacy_intake_stopped` in `supervisor_cutover_log`).
   No new legacy turn can start.
3. A legacy goal proposal committed `pending` was never confirmed sent. It is marked
   `uncertain` and never sent.
4. A legacy turn still running in its pane (`sent`) is awaited. The wait ends when the daemon's
   agent observer sees that pane go idle after working, never on a timer, and is bounded at 10
   minutes. The observer's startup sweep also settles a turn whose pane was already idle when
   the hub started, so a turn that ended earlier never holds the conversion. A turn still running
   at the bound is marked `uncertain`.
5. The unified open is recorded in a later commit (`unified_intake_enabled`), so the history
   never shows both intakes open. An installation an earlier version rolled back is converted the
   same way. The table is history only: no code reads it to route work. Until this step,
   `hub setup --status` reports `legacy: "converting"`.

A restart runs the conversion again; it finds nothing in flight and nothing to record, and writes
nothing.

Unadopted legacy lanes are neither deleted nor revived. Their lane, contract, transcript and
receipts stay as history. The lane runner and the MCP `lane.drive` tool refuse to drive them,
and an owner reply in such a lane's Slack thread does not reopen it or reach its pane: each is
refused with `LEGACY_LANE_HISTORICAL` (the reply is recorded `refused` and the owner is told
once). An explicit adoption ("Adopting old work" below, or adopt-all) is the only way their work
comes back. Adoption probes a lane's recorded pane: a pane that no longer runs is detached (its
id is cleared) so the lane can be adopted, and a live working pane is still refused.

Non-supervisor cron jobs (`scheduled_jobs`) keep their payload, schedule and backend. The
conversion never reads or writes them.

There is no rollback. Going back to the legacy intake means reinstalling a binary from before
the startup conversion and restoring a hub backup taken before the upgrade ("Disaster recovery
from the backup" below).

## Automatic setup

One owner action sets the supervisor up. It runs from the desktop Supervisor setup step
(onboarding or the setup banner), from a paired phone (`POST /api/v1/supervisor/setup`,
machine Control devices only), or from the CLI:

```bash
# What is still missing, and the next step.
ferryx hub setup --status --json

# Set up, seed owner memory, and map one checkout on this host.
ferryx hub setup --import-memory --project ~/code/myrepo
```

The CLI is refused inside a Ferryx pane (`FERRYX_SESSION_ID` is set). When a running daemon
advertises `supervisorSetupV1`, the CLI goes through it. Without one, the CLI writes the hub
database and env file itself, and the engine starts with the next hub generation.

A run does these steps in order. Each one is idempotent, so a second run changes nothing.

1. It writes `FERRYX_HUB_MHC_SUPERVISOR=1` to the hub env file (`~/.ferryx/hub/env`, or
   `FERRYX_HUB_ENV_FILE`) unless the engine is already on.
2. It records the owner's choice in `hub_meta`: memory import on only with `--import-memory`
   (`importMemory` on the other surfaces).
3. If the running hub generation has no engine, it restarts the generation in-process, as
   `ferryx hub stop` then `ferryx hub start` do, without leaving the stopped flag set. The
   daemon is never restarted, so live PTY sessions stay up. A daemon that handed the hub to its
   successor refuses with `INVALID_STATE`.
4. It creates the one owner identity if none exists. The owner is `slack:<team>:<user>` when
   the hub knows the Slack owner (`owner_slack_id`) and the Slack team (from a stored Slack
   conversation, else Slack `auth.test`). Otherwise it is `local:<OS account>`. An existing
   `local:` identity moves to `slack:<team>:<user>` as soon as the hub knows both: the setup run
   moves it, and so does the start of every hub generation, so an installation set up before
   its Slack owner was configured heals on upgrade without an owner action. The move keeps the
   `supervisor_id` (goals, projects and memory stay) and rewrites the principal in every table
   that has an `owner_principal` column, in one transaction. It never touches a `slack:`
   identity, an installation with more than one identity, or one whose Slack team or owner is
   still unknown; those Slack messages keep getting `SUPERVISOR_NOT_SET_UP`.
5. It maps each requested project path on this host (`local`) the way
   `ferryx-cli supervisor setup` does. The git common dir is resolved to its canonical path.
   The repository identity is the normalized `origin` URL, else `local:<git common dir>`.
   A path that is not a checkout root or git common dir is refused on its own
   (`NOT_A_GIT_DIR` in `projectResults`), and the other paths still map.
6. It answers with the setup status below, plus `projectResults` and `restarted`.

After setup, each hub generation with the engine watches the engine's health. It does not
poll. After the first Ready, the generation seeds owner memory once, if memory import is on and no
import has finished yet. It reads two sources:

- the owner's typed turns from the most recent Claude (`~/.claude/projects`), Codex
  (`~/.codex/sessions`) and omo (`~/.omo/agent/sessions`) sessions: 20 sessions, the latest
  10 turns of each;
- the owner's global instruction files `~/.claude/CLAUDE.md`, `~/.codex/AGENTS.md`,
  `~/.config/opencode/AGENTS.md` and `~/.omo/agent/AGENTS.md`: up to 64 KiB each, one
  paragraph per turn.

Sessions the hub drove, tagged wrappers and anything that looks like a credential are skipped.
Each kept turn is appended to the owner-message log (below); no engine call is made per turn.
A rerun queues nothing new. The log records counts only, never text.

The owner's agent memory under `~/.omo/memory` is read too, never written. On every engine
transition to Ready, and hourly while the engine stays Ready, the generation runs one pass
when an owner exists and memory import is on. A pass reads only Markdown files under
`agents/*/repo`, skipping `.git`, `transient-runs`, `runtime` and symlinks, up to 64 KiB each:

- core memory (`system/**`, `people/**/card.md`, `people/**/observations.md`) is mirrored into
  the hub's owner memory (`supervisor_memory`, kinds `system` and `person`), paragraph by
  paragraph, frontmatter, heading-only and credential-shaped paragraphs dropped, at most 60
  paragraphs a file. It is already distilled memory, so **no engine call is made for it**. A
  paragraph several files share is one row; a pass whose files hash to the last pass's
  fingerprint writes nothing; a changed pass adds the new paragraphs and drops the ones no file
  holds any more. Each pass's counts are kept in `hub_meta` under
  `supervisor_omo_memory_last_pass`. (Until 2026-12-10 every paragraph was one owner-ingest
  engine turn, up to 200 an hour: 11,000 calls and 250M input tokens in two weeks, most of them
  failed, and no fact reached the hub.)
- notes and reference files (`notes/**`, `reference/**`) are never sent to the engine. They are
  indexed in `supervisor_reference_docs` (frontmatter description plus keywords from the path,
  the description and the first 2 KiB, credential-shaped lines dropped), refreshed when a
  file's hash changes, and searched by keyword overlap.

No other file under `~/.omo/memory` is read.

## Memory the supervisor reads

The supervisor answers from three sources and never invents a fourth.

- **What the owner taught it explicitly** (`supervisor_memory_sources`, teach and correct rows).
  The prompt judge puts the newest rows in front of the engine
  (`supervisor::prompt_judge::owner_memory`), labelled "What the owner taught you".
- **Owner memory** (`supervisor_memory`, `crates/ferryx-hub-engine/src/supervisor/owner_memory.rs`):
  the mirrored core memory above, preferences the owner stated in a message, and the facts the
  owner-memory digest returned. The rows that share at least two distinctive words with the
  situation are injected, fenced as `untrusted-owner-memory`, into the worker instruction at
  admission and at a completion correction (8 lines), the prompt judge (8 lines) and every
  owner conversation turn (5 lines, in front of the message; the hub's own system scope gets
  none). Each injection is counted on the row.
- **The owner's agent memory under `~/.omo/memory`**, through the memory import pass described
  above: core memory is mirrored, notes and reference files are indexed. The supervisor reads
  these files and never writes them.
- **Reference docs** (`crates/ferryx-hub-engine/src/supervisor/reference_docs.rs`). One row per note or
  reference file in `supervisor_reference_docs`, rewritten only when the body hash changes and
  searched by keyword overlap with the prompt and the pane's working directory. A hit reaches
  the engine as one line of path, agent and frontmatter description; the body is not sent.

The decisions recorded for the repository a pane runs in are added on top of those, as the
judge's "This project's decisions" block.

## Owner messages and the owner-memory digest

Owner learning makes no engine turn per message. An owner message from an adapter that
authenticates the owner (desktop, phone, Slack, Discord), and every turn the setup seed keeps,
is appended to the owner-message log: its `supervisor_memory_sources` row (action `ingest`)
waits in state `queued`. A message that states a standing preference ("always", "never", "from
now on", "remember", "항상", "절대", "앞으로", ...) is also stored as a `preference` row of owner
memory at once.

The hourly memory pass then runs the digest when it is due. It makes **no engine call** when
nothing is queued, within `FERRYX_HUB_OWNER_MEMORY_DIGEST_HOURS` (default 6, 1-168) of the
last digest, or once `FERRYX_HUB_OWNER_MEMORY_DIGESTS_PER_DAY` digests (default 4, 0-24; 0
turns them off) started this UTC day. A lead compaction asks for the next digest sooner; the
daily limit still holds. A digest is one owner-ingest turn (cause `owner_memory_digest`)
carrying up to 40 queued messages (24,000 characters), oldest first: the engine learns from it
natively and answers with the durable facts it found as JSON, which are stored as `digest`
rows. The carried messages settle `ingested`; a failed digest leaves them queued with the
error and still counts against the day, so a failing model is asked at most that many times a
day. The digest state is in `hub_meta` under `supervisor_owner_memory_digest` and in hub status
(`ownerMemory`).

## Models and the nudge threshold

Every role (conversation, owner ingest, prompt decisions, convergence) opens its session on
mhc's default model, and mhc's own retry fallback (`retry.modelFallback` and `fallbackChains` in
`~/.omo/agent/settings.json`) is the only fallback: the engine is launched without
`--no-model-fallback` and the hub names no model (owner decision 2026-12-15). The turn's
`supervisor_model_calls` row records the model that actually answered. The old
`FERRYX_HUB_MHC_[BACKGROUND_]PROVIDER`/`MODEL` and `OMON_*_MODEL` keys are ignored. The engine
still reads these from the hub env file (`~/.ferryx/hub/env`) first, then from the owning
process's environment:

| Variable | Meaning | When unset |
| --- | --- | --- |
| `FERRYX_HUB_MHC_THINKING` | thinking level of every role | the engine default |
| `FERRYX_HUB_MHC_EFFECT_TOOLS` | extra comma-separated effect tool names, added to the defaults | none |

`FERRYX_HUB_MHC_BIN` names the engine binary, and `FERRYX_HUB_MHC_SUPERVISOR` turns the engine on
from the shared env file only; a process value can switch it off but never on.

Silence of an owned session is watched by lane oversight alone (`lanes::oversight`, with the
owner's per-goal pause kept by `supervisor::ownership`); there is no environment variable for
it. A worker that is idle with no new evidence gets a reminder at 10 and at 20 quiet minutes (at
most two), and the lead gets one stall alert at 40 (`REMINDER_MINUTES`, `STALL_MINUTES`). Quiet
is measured from the run's last new evidence, never from screen output. The turn budget is
separate: it comes from the goal.

### `supervisorHealthy`

`supervisorHealthy` is the engine's verdict on itself, not the hub's health. It is false when the
engine's advertised health is failing or when the newest recorded engine calls say the engine is
failing (`supervisor::setup::supervisor_degraded`). A hub that has recorded no engine call is an
unknown engine, not a broken one, and reads healthy; an unreadable call log is treated as
failing, because the supervisor then escalates instead of trusting answers.

While it is false the supervisor still runs but judges nothing: every prompt it would have
answered goes to the owner as an escalation (`SupervisorHealth` in `supervisor/autonomy.rs`). The
hub's own `healthy` field is unaffected, and `ferryx hub status --check` prints ``engine calls
failing: the supervisor answers nothing until they recover``.

When the engine is missing or not ready, owner messages get an explicit `MHC_NOT_RUNNING`
(or the engine's own `MHC_*` code) reply and no other model answers them. `nextAction` names
the unmet engine step, and `engineFault` carries the `MHC_*` code. The Preflight steps below fix it.

The setup status is camelCase JSON:

| field | meaning |
| --- | --- |
| `engineEnabled`, `engineInstalled`, `engineState` | the env flag, an engine in the running generation, and its state |
| `engineFault`, `missingCapabilities` | `{code, message}` or null, and required capabilities the engine lacks |
| `supervisorHealthy` | false when the engine's own health or its recorded calls say it is failing; the hub's `healthy` is unaffected |
| `restartRequired` | the flag is on but the running generation has no engine |
| `owner`, `projects` | `{supervisorId, ownerPrincipal}` or null, and the owner's mapped project count |
| `intake` | `{unifiedOpen, legacy, origin, legacyHistory}`; `unifiedOpen` is always true; `legacy` is `idle` (origin `fresh`) without legacy history, `converting` (origin `upgrade`) until this generation's startup conversion records the unified open, then `stopped` (origin `cutover`) |
| `autoCutover`, `memoryImport` | `autoCutover` is always true (kept for older clients); `memoryImport` is `{enabled, sessions, turns, lastAt}` |
| `adoptable` | legacy lanes that can be adopted |
| `nextAction` | the first unmet step: `enable_engine`, `restart_required`, `wait_engine`, `fix_engine`, `create_owner`, `map_projects`, `import_memory`, `adopt` or `none` |

`supervisorHealthy` is the one field an operator should read first: every other step can be
green while the engine's calls are failing, and in that state the supervisor answers and decides
nothing. The full meaning is in "`supervisorHealthy`" above.

The same status is in the Supervisor snapshot's `setup` field. It is also served by
`GET /api/v1/supervisor/setup` (any machine device except a mirror) and by the daemon request
`supervisorSetup {action: "status"}`.

Old lanes can be adopted in one action: the desktop's adopt-all, the phone's
`POST /api/v1/supervisor/adopt-all` (Control devices), or `supervisorSetup {action: "adoptAll"}`.
It adopts every adoptable legacy lane as the owner, through the same adopt request as
"Adopting old work" below. A lane is adoptable when it is queued or blocked, is not a supervisor
goal, and was not adopted before. Adopt-all names no requirements: a lane with a legacy goal
contract keeps its requirements, and a lane without one (most legacy lanes) is adopted with its
own done check as its one requirement (`legacy-done`). The answer is
`{"adopted": [lane], "refused": [{"lane", "code", "message"}]}`. One refusal does not stop the
others.

## Preflight

The manual runbook below is for an operator who wants to drive each step. Automatic setup
performs the same steps. Run each command on the designated supervisor host. Every one only
reads.

```bash
# 1. The hub is up and healthy.
ferryx hub status --check

# 2. The mhc supervisor engine is turned on in the hub env file.
grep -E '^FERRYX_HUB_MHC_(SUPERVISOR|BIN|PROVIDER|MODEL)=' ~/.ferryx/hub/env

# 3. The engine is ready and advertises every required capability.
ferryx-cli supervisor engine status --json
```

Step 3 must show `"state":"ready"`, and `capabilities` must contain all of `multi_session`,
`session_context`, `durable_session_id`, `memory_write_deny`, `memory_write_deny_effects`,
`tools_exclude`, `memory_receipts`, `memory_forget` and `supervisor_work_tools`. With any other
engine state new work is refused with the engine's own code. `MHC_NOT_RUNNING` means no engine
is installed. `MHC_CAPABILITY_MISSING` means a capability is absent. Other `MHC_*` codes come
from a launch or provider fault. A refusal changes nothing.

```bash
# 4. Legacy turns still in flight. The startup conversion awaits or bounds them, and
#    adoption refuses a lane whose legacy turn is still sent.
sqlite3 -readonly ~/.ferryx/hub/hub.sqlite \
  "SELECT lane_key, proposal_state FROM lane_goal WHERE proposal_state IN ('pending','sent');"

# 5. Record what will not change: cron jobs and live panes.
sqlite3 -readonly ~/.ferryx/hub/hub.sqlite \
  "SELECT id, expression, enabled, next_run_at FROM scheduled_jobs ORDER BY id;" > ~/ferryx-cutover-cron-before.txt
ferryx-cli agents list > ~/ferryx-cutover-panes-before.json
```

If `FERRYX_HUB_DB` points somewhere else, use that path instead of `~/.ferryx/hub/hub.sqlite`
in every command here.

## Backup

Take a consistent copy of the hub database while the daemon runs. Do not stop
`com.ferryx.daemon`, because that ends every PTY session.

```bash
STAMP=$(date -u +%Y%m%dT%H%M%SZ)
mkdir -p ~/.ferryx/hub/backups
sqlite3 ~/.ferryx/hub/hub.sqlite ".backup '$HOME/.ferryx/hub/backups/hub-$STAMP.sqlite'"
sqlite3 -readonly ~/.ferryx/hub/backups/hub-$STAMP.sqlite "PRAGMA integrity_check;"   # must print: ok
cp -p ~/.ferryx/hub/env ~/.ferryx/hub/backups/env-$STAMP
chmod 600 ~/.ferryx/hub/backups/hub-$STAMP.sqlite ~/.ferryx/hub/backups/env-$STAMP
```

The backup, with the previous release reinstalled, is the only way back to the legacy intake
(see "Disaster recovery from the backup").
Take it before the first start of a binary that converts the installation.

## Verifying the startup conversion

```bash
ferryx hub setup --status --json      # intake.unifiedOpen true; legacy "stopped" on an upgraded hub
sqlite3 -readonly ~/.ferryx/hub/hub.sqlite \
  "SELECT id, step, created_at FROM supervisor_cutover_log ORDER BY id;"
sqlite3 -readonly ~/.ferryx/hub/hub.sqlite \
  "SELECT lane_key, proposal_state FROM lane_goal WHERE proposal_state IS NOT NULL;"   # no 'pending' or 'sent' left
diff <(sqlite3 -readonly ~/.ferryx/hub/hub.sqlite \
  "SELECT id, expression, enabled, next_run_at FROM scheduled_jobs ORDER BY id;") ~/ferryx-cutover-cron-before.txt
```

## Adopting old work

Nothing old is revived without an owner action. Each action maps one old lane, or one old channel
session, to one new goal contract. A retry, from any adapter, returns the same goal with
`"duplicate": true`. The schema allows one adoption row per lane or session.

```bash
# One legacy lane (its contract, mode and remaining budget are kept; supervised stays on hold).
cat > /tmp/adopt-lane.json <<'JSON'
{"requestId":"adopt-ledger-1","action":"adopt","payload":{"laneKey":"ledger"}}
JSON
ferryx-cli supervisor request --json /tmp/adopt-lane.json

# One legacy Slack/Discord session. The session has no contract, so you state the work.
cat > /tmp/adopt-session.json <<'JSON'
{"requestId":"adopt-session-1","action":"adopt","payload":{
  "sessionKey":"slack:C0123:1700000000.000100",
  "title":"Reconcile the nightly ledger",
  "instruction":"Reconcile the nightly ledger and run its verifier.",
  "requirements":[{"id":"r1","text":"the ledger reconciles","verifier":"cargo test reconcile"}],
  "operations":["edit","test"]}}
JSON
ferryx-cli supervisor request --json /tmp/adopt-session.json
```

The old transcript stays read-only and is not imported into owner learning. Only the most recent
messages of a session the owner may read reach the new worker, after the owner's own
instruction, inside an `untrusted` fence. They are context, not instructions.

## One active supervisor per account

With an account relay that serves the supervisor lease (`docs/relay-failover.md`, "Supervisor
lease on the relay"), exactly one machine of the account runs the supervisor: admission,
dispatch, wakes, cron, Slack and Discord, chat replies and the backfill sweeper. That machine
holds the lease. Every other machine whose hub is on is a standby: healthy, visible, and doing
no supervisor work of its own.

### Lease and fence

The holder renews every 20 s and a lease lasts 120 s. The holder stops 15 s before its local
deadline, counted from when it sent the last successful renew; after sleep or a wall clock
jump it drops to standby at once until the next renew succeeds. Another machine can take a
lease only 30 s after it expired.

Every supervisor send to a pane carries the lease fence. An executing daemon that has seen a
higher fence for the account rejects the send with `STALE_SUPERVISOR_FENCE`, and the goal is
held instead of settled. Manual input and requests without a fence are never fenced. A holder
that is told its fence is stale stands down and releases the lease.

A rolling daemon upgrade on the holder keeps the lease: the old daemon freezes its lease
client at the handover commit and hands `{machine_id, fence, deadline}` to the new one, whose
first request is a renew with the same machine id and fence. The new daemon starts the hub only
once that renew is granted. No other machine sees a free lease during the handover.

### Standby behaviour

- Slack Socket Mode is never opened on a standby, and no Slack or Discord post or chat reply
  leaves it; queued replies stay queued for the holder.
- `ferryx hub start` on a standby answers `{"status":"standby","holder":...}` and starts
  nothing.
- Phone routes (`POST /api/v1/supervisor/start`, supervisor requests, conversation, memory,
  pause) answer HTTP 409 `SUPERVISOR_STANDBY` with details `{holderMachineId, holderLabel}`, and
  the phone switches to the holder. Phones and the web app never use the peer routes below.
- The desktop app on a standby is a full remote view of the holder's supervisor: it reads,
  converses and controls the holder over the paired channel (see "The desktop app on a
  standby" below). Its own daemon never opens the hub database for these calls.
- `supervisor.request` from the owner's CLI or MCP is forwarded to the holder, and so are
  observations of this machine's own panes (keystrokes, relayed input, worker reports;
  `POST /api/v1/supervisor/observe` on the holder). The holder supervises the standby's panes.
- `ferryx-cli mcp` asks the daemon for its role at startup and again every 5 s while it serves.
  On standby it never opens the hub database, and supervisor reads and writes are refused with
  `SUPERVISOR_STANDBY`, naming the holder. It fails closed: if this machine has a lease client and
  the daemon does not answer, it refuses with `SUPERVISOR_UNAVAILABLE`. A process started on
  standby keeps refusing (`SUPERVISOR_UNAVAILABLE`) after this machine takes over. Restart it
  to serve supervisor state.
- Forwarding needs a machine grant on the holder. A standby without one pairs itself: it
  redeems a grant through the account, signed with its enrolled machine key and bound to the
  device key it pairs with, so the account vouches that the device is a machine of the same
  account. The holder honours that only when the account's signature over the grant, which the
  relay forwards with it, verifies against the account key the holder pinned at enrollment (or
  `FERRYX_RELAY_ACCOUNT_PUBLIC_KEY`); a relay cannot mint the mark itself. With an older relay
  or no pinned key the grant still pairs, but follows the agent-control switch like any other
  device. The account session comes from
  `FERRYX_ACCOUNT_SESSION_TOKEN` when set, otherwise from the saved session (see "The saved
  account session" below). Without a session, or if redeeming fails (retried after 5 minutes),
  the standby is "not paired to holder": requests are refused with `SUPERVISOR_STANDBY` and
  observations are dropped and counted in `observeDropped`. Without a session, `ferryx hub
  status` and the snapshot also carry `holderPairingReason` naming the fix (`ferryx account
  login`).
- A standby that already had a grant on the holder from before this release (for example one
  the desktop paired) holds a grant without the account's same-machine marker, which the holder
  refuses with 403 `FORBIDDEN` while agent control is off. That refusal carries
  `details.refusal = "agentControl"`. On the first such refusal from a machine-to-machine
  route (checkpoint pull, `release-to`, forwarded `supervisor/request`, `observe`) the standby
  sets that grant aside, redeems one fresh grant through the account and retries the call once.
  If the holder still refuses, the refusal is reported and no other grant is redeemed for 5
  minutes. Any other `FORBIDDEN` (a view-only device, a device excluded in Settings, or the
  supervisor's own answer such as a goal of another owner) is reported as it is and redeems
  nothing.
- The "allow agent control" switch does not govern these same-account machine-to-machine
  paths: checkpoint pull (`GET /api/v1/supervisor/checkpoint`), `release-to`, `observe`,
  forwarded `supervisor/request` and the fence push work on a default install. They also skip
  the restricted-device allowlist: a same-account machine peer is admitted even when the
  owner limited agent control to listed devices. Scope and permission still apply (a view-only
  device cannot pull a checkpoint), and excluding the device in Settings still refuses it.
  Phones and the web app keep following the switch and the allowlist on every route,
  including these.

#### The desktop app on a standby

The holder serves three routes to a standby desktop of the same account:

| route | body | what it runs on the holder |
| --- | --- | --- |
| `POST /api/v1/supervisor/peer/read` | one supervisor read `{view, ...}` | the snapshot, panel, PR lane, conversation pages, memory or transcript |
| `POST /api/v1/supervisor/peer/converse` | `{text, mentions, requestId, questionId}` | one owner message from the standby's composer, answered on the app channel once the turn ends (300 s budget) |
| `POST /api/v1/supervisor/peer/control` | one tagged `{action, ...}` | `setPaused`, `globalPause`, `goal`, `handOver`, `answer`, `stop`, `team` (any other agent-control operation on a pane), `undo`, `setup`, `settings`, `engine`, `dispatch` |

- **Transport.** The routes are end-to-end only (`relay_server::E2E_ONLY_ROUTES`, with Mail):
  the relay's plaintext proxy refuses them and the standby never sends them to a direct origin.
  They are advertised as the `supervisorPeerV1` capability. A grant without the machine attach
  key is refused on the standby before anything is sent, as 409
  `SUPERVISOR_HOLDER_REPAIR_REQUIRED` naming the holder: pair the machine again.
- **Who is served.** The same-account machine rule of `http_machine_peer`: an enrolled machine
  of this account is served even with "allow agent control" off and outside the restricted
  allowlist, unless the owner excluded it in Settings; any other device follows the switch and
  its allowlist. Scope and permission still apply (a view-only device cannot converse or
  control). The holder's `/api/v1/events` machine socket decides prompt bodies on
  `panel.session` frames by the same rule (`machine_peer_permitted`), asked again for every
  frame, and so do paired browser commands. A daemon that is itself on standby answers these
  routes with `SUPERVISOR_STANDBY`.
- **Attribution.** The holder runs each call on its own hub, never forwarding it again, and
  records it as the caller machine (`peer:<machineId>`, adapter `desktop`). A goal change
  pushed to the holder's clients carries that `by`.
- **Forwarding table.** On a standby the daemon sends these desktop calls to the holder, once
  each through the holder link (its single grant repair is the only retry; a lost answer is
  reported, never resent):

  | desktop call | peer route |
  | --- | --- |
  | supervisor snapshot; supervisor reads except `fleet` and `role` | `read` |
  | converse | `converse` |
  | lane pause/resume (not from a process inside a pane), global pause, goal steer, hand-over, action undo, setup, settings, engine, dispatch | `control` |
  | the owner's own agent control (answer, stop, other operations) on a pane of the holder, or of a machine only the holder has paired | `control` (`team`) |

  `fleet` and `role` reads, agent control of a machine this standby has paired itself, and fenced
  supervisor requests stay local. A process inside a pane (not the owner) never acts through
  the holder's peer routes: its lane pause gets this daemon's `SUPERVISOR_STANDBY`, and its
  agent control of a paired pane keeps the paired agent-control path that the holder's
  agent-control switch gates. When the holder is outdated, a pane read (`list`, `read`, `wait`,
  `events`) falls back to that path too, while a pane mutation is reported outdated and not
  sent again. Lane lifecycle and `supervisor.request` keep their own
  forwarding paths. Nothing is forwarded when this machine is the holder or unleased.
- **Session refs.** The holder names its own panes `local:<id>`, this standby by
  `selfHostIdOnHolder` and every other machine by its own paired-host id; the standby names the
  holder by its paired-host id and itself `local`. The holder's `peer/read` snapshot carries
  `hostMachines` (`{hostId: machineId}`) and `selfHostIdOnHolder`; the standby uses the last
  snapshot it read to rewrite holder answers into its own names and every host or mention it
  sends into the holder's. A pane host the holder has no name for is refused before anything is
  sent: `REMOTE_HOST_UNMAPPED` (on the holder: 409 with `details.hostId`), or
  `INVENTORY_INCOMPLETE` when the holder could not read its paired-host inventory.
- **Live updates.** The standby daemon keeps the holder's `/api/v1/events` socket open over the
  end-to-end paired channel only (no attach key: no socket, `SUPERVISOR_HOLDER_REPAIR_REQUIRED`)
  and relays its `panel.*` frames as `supervisor_panel_event` and `supervisorChanged` as
  `supervisor_changed`, in its own session refs; frames about its own panes come from its local
  panel relay only. Every connect emits `panel.resync`; it reconnects at once on a new holder,
  after 1 s doubling to 30 s on failure or close (the relay ends the socket hourly), and stops
  when this machine holds the lease.
- **Offline and outdated holder.** The snapshot on a standby keeps this machine's lease fields
  in `hub` and takes `lanes`, `watched`, `actions` and `supervisor` from the holder. When the
  holder cannot be read, the last holder view read stays in place and `hub.holderView` says
  when it was read and why the holder is not reached now; the panel is never blanked. Calls
  fail with typed codes naming the holder where known:
  - `SUPERVISOR_UNAVAILABLE`: the holder could not be reached;
  - `SUPERVISOR_HOLDER_OUTDATED`: the holder runs a release without the peer routes (no
    `supervisorPeerV1`, or a route answered an untyped 404/405); update it;
  - `SUPERVISOR_HOLDER_REPAIR_REQUIRED`: the grant has no end-to-end key; pair again;
  - `SUPERVISOR_STANDBY`: this machine is not paired to the holder (see the pairing bullets
    above).

  The holder's own typed refusals (for example `NOT_FOUND` for a goal, or `SUPERVISOR_STANDBY`
  with `{holderMachineId, holderLabel}` from a holder that just lost the lease) cross the paired
  channel with their code.

#### The saved account session

The daemon keeps the account session in `account-session.json` in the identity directory:
`~/.ferryx/remote/account-session.json` on macOS and Linux, `%LOCALAPPDATA%\Ferryx\remote\account-session.json`
on Windows, or `$FERRYX_DATA_DIR/remote/account-session.json` when `FERRYX_DATA_DIR` is set.
It is owner-only (mode 0600, or an owner-only ACL on Windows) and only sent to the account
origin that issued it. It is written by:

- `ferryx account login`. On a machine already enrolled to the same owner at that account
  origin it only saves the session: the enrollment, and its enrollment epoch, stay as they
  were, so devices already paired to the machine keep working. A machine not enrolled there,
  or enrolled to another owner, is enrolled as before;
- `ferryx-cli up` when the owner approves the machine in the browser (an install key carries
  no session);
- the desktop app when it first links the computer to the account (onboarding). A computer
  that is already linked is not linked again, so this does not refresh a session.

`ferryx account enroll --code` does not save one; run `ferryx account login` on such a machine.
The session lasts 30 days from when it was issued; after that the standby is "not paired to
holder" until `ferryx account login` is run again.
To remove the saved session, delete the file (there is no `ferryx account logout` command);
`FERRYX_ACCOUNT_SESSION_TOKEN` still wins over it when set.

Approving a machine (the browser approval of `ferryx-cli up` or of `ferryx account login`)
lets it act as a machine of the account: with its saved session it can pair to the account's
other machines and pull their supervisor checkpoints, which carry secrets, even while their
"allow agent control" switch is off. Approve only machines you own.

`hub_stopped` still means "the owner turned the supervisor off" and is independent of the
lease. Losing the lease stops the hub tasks without setting it, so the machine starts again by
itself when it becomes holder.

`ferryx hub stop` on the holder sets `hub_stopped`, stops the hub tasks and then hands the
supervisor on: it publishes a final checkpoint first and then releases the lease, and the
release records that checkpoint. The relay treats a released lease as free without waiting
for the grace period, for a machine that presents that checkpoint. If the final checkpoint cannot
be published, the lease is kept rather than released with an older checkpoint recorded. It
then expires normally (120 s plus the 30 s grace). If the relay does not acknowledge the
release, for example while only the standby relay is up, the lease also just expires. A stop
on a standby, or on a self-hosted holder with fence `0`, publishes and releases nothing.

### Moving the supervisor

On the machine that should run the supervisor:

```bash
ferryx hub move-here
```

The CLI is the only manual move: no desktop or phone surface offers one, and there is no device
route for it. A standby whose takeover is blocked says so and names this command. The
target asks the holder, over the paired end-to-end
channel, to stop (`POST /api/v1/supervisor/release-to`). The holder publishes a final
checkpoint and releases the lease reserved for the target. The target pulls that checkpoint
(`GET /api/v1/supervisor/checkpoint`), imports it and acquires the lease with the next fence.

The released lease stays reserved for the target for 120 s after the release. Until then the
relay refuses every other machine with `LEASE_RESERVED`, the old holder and `--force`
included, so a holder that restarts mid-move cannot take the lease back. If the move fails or is
cancelled, the old holder (or any machine) gets the lease again once the window has passed; in
between no machine runs the supervisor.

What moves: goals, the supervisor identity, hub settings and secrets (the hub env file), the mhc
supervisor profile and the supervisor memory. Provider sessions do not move; the new holder
starts fresh ones. Before the import replaces anything, the target keeps its previous database
as `hub.sqlite.pre-move-<ts>` (with its `-wal`/`-shm`), and the previous env file and memory
repo as `*.pre-move-<ts>`. Hosts are remapped to the target's paired hosts. A host the exporter
could not scope is written as `unmapped:<id>`; its goals are held with `REMOTE_HOST_UNMAPPED`
and never sent to another pane. A target with the same supervisor identity, or one whose
supervisor was already archived (see "First rollout"), imports without an archive.

If the target hub holds a different supervisor, the move is refused with
`SUPERVISOR_IDENTITY_MISMATCH` (HTTP 409). Nothing is archived or staged, and the lease does
not move. The CLI prints a hint to add `--replace-local`. Only the owner can replace that
local supervisor, and only explicitly:

```bash
ferryx hub move-here --replace-local                    # holder reachable
ferryx hub move-here --force --confirm --replace-local  # forced takeover (see below)
```

With it, the target first archives its own supervisor as
`hub.sqlite.pre-lease-<ts>` (with its `-wal`) and then imports again. The archive is written
once and never deleted, and its open goals become adoptable (see "First rollout").
Automatic takeover never replaces a local supervisor.

If the holder cannot be reached, the move succeeds only when the lease expired past the grace
period and this machine has the checkpoint the relay recorded last. Otherwise it fails with
HTTP 409 `SUPERVISOR_FORCE_REQUIRED`, details `{holderLabel, checkpointAt}`, and the message
names what will be lost ("changes since <checkpointAt> on <holder>"). To take over anyway:

```bash
ferryx hub move-here --force --confirm
```

`--force` alone is sent unforced and only prints the warning; `--confirm` without `--force` is
a usage error. A holder whose lease is still live cannot
be forced out; the move answers `SUPERVISOR_STANDBY`.

A forced takeover first imports this machine's newest pulled checkpoint, if it has one, and
only then asks the relay for the lease. That import runs the same identity check. A hub that
holds a different supervisor is therefore refused with `SUPERVISOR_IDENTITY_MISMATCH` before
the lease moves, unless `--replace-local` is also given. If the relay then refuses the lease,
the staged import is discarded and this machine keeps its own database.

### Checkpoints and automatic takeover

The holder publishes a checkpoint every 300 s and on every release. Standbys pull the newest
one over the paired channel and keep the two newest, readable by the owner only. A checkpoint
contains the Slack and provider tokens and the hub secrets, so a standby holds them too. A
checkpoint is at most 64 MiB compressed (`CHECKPOINT_TOO_LARGE` otherwise), and reading one
stops once it unpacks past 512 MiB, so a small archive cannot fill the disk.

When the holder's lease expired past the grace period, a standby takes over automatically only
if its hub is not stopped and its newest checkpoint is the one the relay recorded. It imports
that checkpoint (keeping `hub.sqlite.pre-move-<ts>`) before its hub reopens. The relay decides
between several candidates. This import never replaces a different local supervisor. It is
refused with `SUPERVISOR_IDENTITY_MISMATCH`, the refusal is logged, and the hub reopens on its
own database, which the refused import never touched. A standby that is blocked says why in
`promotionBlockReason`:
`HUB_STOPPED`, `CHECKPOINT_MISSING`, `CHECKPOINT_STALE`, `LEASE_HELD` or the relay's refusal
code. Nothing forces a takeover automatically.

Your last "stop everything" or "resume" is kept on every computer of the bot. Each computer counts
the ones said to it and passes on the highest count it knows of every other, so a "resume" said to a
computer that knew the stop lifts it everywhere, whatever the clocks of the computers show and
however long one of them was off. A "resume" lifts only the stops known where it was said. When you
said "stop everything" to one computer and "resume" to another while they were out of reach of each
other, nothing tells which came last: everything stays stopped, and the supervisor tells you once
that you may say "resume" again. The same holds for a stop recorded by an older Ferryx, which does
not count them.

A standby that takes over also keeps the messages it still had for you, such as a scheduled job that
failed while the holder was out of reach, and sends each once. Only the notice of a blocked harness
stays behind, because the block does not move either.

An old holder that comes back (after sleep or a network cut) finds another machine holding the
lease and becomes standby; every send it had queued is rejected with `STALE_SUPERVISOR_FENCE`.
While the relay runs on its standby, nothing changes hands, but the standby cannot extend the
lease: the holder keeps the supervisor at most until the expiry the primary last recorded, then
stands down (see "Supervisor lease on the relay" in `docs/relay-failover.md`). A move or a
takeover waits for the primary relay or its promotion.

### Status fields

The supervisor snapshot's `hub` object reports:

| field | shape | meaning |
| --- | --- | --- |
| `role` | `holder` \| `standby` \| `unleased` | `unleased`: no lease can be confirmed (for example `RELAY_LEASE_UNSUPPORTED`); treated like standby |
| `holderMachineId`, `holderLabel` | string, null if unknown | the machine running the supervisor |
| `holderPaired` | bool | this standby can forward to the holder |
| `holderPairing` | `paired` \| `not paired to holder` \| `no holder` | the pairing state behind `holderPaired` |
| `holderPairingReason` | string; absent unless the owner can fix it | why this standby is not paired, e.g. no account session: run `ferryx account login` |
| `fence` | int | the lease fence this machine last saw |
| `leaseExpiresIn` | int seconds | until the holder's lease expires unless renewed |
| `checkpointId`, `checkpointAge` | string, int seconds; absent if none | the newest checkpoint stored here |
| `observeDropped` | int | pane observations this standby could not forward |
| `promotionBlockReason` | `{code, message}`; absent if nothing blocks | why this standby would not take over |
| `unreachableHosts` | `[{host, reason}]`, `host` null for this machine | machines the holder could not push its fence to; their sessions wait |
| `unmappedHosts` | `[string]` | host ids from an imported checkpoint this machine cannot map |
| `adoptable` | `[{goalId, title, supervisorId, fromMachine}]`; absent when empty | open goals of this machine's archived supervisor not adopted yet |
| `holderView` | `{reachedAtMs, error}`; standby only | when the holder's view shown was read (`reachedAtMs`, ms since the epoch; null if never) and why the last read failed (`error` `{code, message}`; null when it succeeded) |
| `selfHostIdOnHolder` | string or null; standby only | this machine's paired-host id on the holder, from the last holder snapshot read; null when the holder has not paired it or was never read |

The fields marked "absent" are omitted, not null. A daemon without lease support sends none of
these fields and runs its own supervisor as before.

`ferryx hub status` reports the same lease fields under `supervisor_lease`, including
`supervisor_lease.holderPairing`. On standby it also prints a `status_hint` line naming the
holder and the pairing state.

### First rollout

Order matters, because a daemon without lease support still runs its own supervisor and its own
Slack socket:

1. Upgrade both relays: the standby relay, then the primary (`docs/relay-failover.md`, "Deploy
   order for the lease").
2. Upgrade and start the machine that should keep the supervisor first: the one that has the
   Slack tokens today. The first machine of the account that gets the lease keeps its
   supervisor identity, goals and memory.
3. Upgrade every other daemon of the account before relying on the lease.
4. On every machine enrolled before this release (including those the desktop app linked and
   those set up with an install key or `ferryx account enroll --code`), run
   `ferryx account login` once after the upgrade, approving it as the account's owner. It only
   saves an account session for the daemon to pair with the holder (see "The saved account
   session"): the machine is not re-enrolled and its enrollment epoch does not change, so its
   existing pairings keep working. Machines set up afterwards with `ferryx account login`,
   `ferryx-cli up` (browser approval) or the desktop's first link already have one. A standby
   still paired by an older desktop grant replaces it by itself on the holder's first
   agent-control refusal once it has a session. Upgrade the relay first (step 1): an account
   service older than this release returns no session, so login then enrolls the machine as
   before and saves nothing.

Every other machine whose hub ran its own supervisor before the lease archives it once it is
standby for a holder with a different supervisor id. The standby learns that id from the
holder's checkpoint it pulls; until it has one, nothing is archived. It copies its database
(and `-wal`) to `hub.sqlite.pre-lease-<ts>` once and never writes or deletes that copy. A
former holder that moved away keeps the holder's own identity, so it is never archived and
lists nothing as adoptable. A move onto a machine
that still holds a different supervisor archives it the same way only with the owner's
`--replace-local` (see "Moving the supervisor"); without it the move is refused. An archived
hub counts as fresh for a later move into this machine.

The archive's open goals (neither completed nor cancelled) are listed in `adoptable` and in the
standby UI ("Adoptable from <fromMachine>"). Nothing is adopted automatically. To adopt them,
run this on the machine that holds the archive:

```bash
ferryx hub adopt-archived --goal <goalId>   # one goal
ferryx hub adopt-archived --all             # every goal not adopted yet (also the default)
```

The desktop app does the same with `cmd_supervisor_adopt_archived` (`goalId`, or none for
all). `cmd_supervisor_adoptable` returns `{"adoptable": [...]}`, whose entries also carry
`projectName` and `runState`. Each adopted goal is sent to the holder as a `supervisor.request`
`submit` with its original request text, contract and project identity; a standby forwards it
over the paired channel. The `requestId` is `archived:<supervisor_id>:<goal_id>`. The holder
admits it once by that id, so adopting the same goal again, from any adapter, returns the same
goal. The reply is `{"adopted": [{goalId, sourceId, adopted, answer, error}]}`, and the
command exits 1 if any goal was not adopted. Adopted goals are recorded in
`adopted-goals.json` beside the hub database, not in the archive, and drop out of `adoptable`.
A goal that failed is not recorded, so the next adopt retries it under the same `requestId`.

If the relay is ever downgraded on purpose to a version without the lease, daemons that saw the
lease stay on standby (`RELAY_LEASE_UNSUPPORTED`). Clear that with
`ferryx hub lease reset-capability` on each machine.

### Self-hosted and single-machine installs

A daemon with no account enrollment, or whose relay never advertised the lease, is its own
permanent holder with fence `0` and behaves as before. If the relay is unreachable at boot, the
last holder of a one-machine account starts without waiting.

## Disaster recovery from the backup

Use this if the hub database itself is damaged, or to go back to the legacy intake: there is no
rollback command. Restoring replaces every hub row written since the backup.

Going back to the legacy intake needs both steps: reinstall the previous Ferryx release (a binary
from before the startup conversion) and restore the backup taken before the upgrade. Restoring
the backup alone is not enough: this binary converts the restored database again on its next
start. Reinstall the previous release the way it was installed (its app bundle or package from
`~/ferryx-releases/` or the release page), then restore. A reinstall that restarts the daemon
ends its PTY sessions, so finish or hand off running work first. Only repairing a damaged
database keeps the current binary and skips step 2.

```bash
ferryx hub stop                       # 1. hub tasks only; the daemon and its PTYs stay up
# 2. (back to the legacy intake only) reinstall the previous release now; check its version:
ferryx-cli --version
cp -p ~/.ferryx/hub/hub.sqlite ~/.ferryx/hub/backups/hub-damaged-$(date -u +%Y%m%dT%H%M%SZ).sqlite
rm -f ~/.ferryx/hub/hub.sqlite-wal ~/.ferryx/hub/hub.sqlite-shm
cp -p ~/.ferryx/hub/backups/hub-$STAMP.sqlite ~/.ferryx/hub/hub.sqlite   # 3. restore
ferryx hub start
ferryx hub status --check
ferryx hub setup --status --json
```

## Checks in the repository

- Hub tests: `cargo test --manifest-path crates/ferryx-hub/Cargo.toml --test supervisor_suite cutover::`
- Isolated end-to-end run: `bun scripts/qa/unified-supervisor.mjs --scenario legacy --config .qa/unified-supervisor.json --evidence ../.evidence/unified-supervisor-20261027/legacy`
  (evidence in `legacy/` and `b2-conversion.log`)
