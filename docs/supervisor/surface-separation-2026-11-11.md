# Decision on Separating the Supervisor / App / Cron Surfaces (2026-11-11)

## Premise

**The supervisor is a separate product from Ferryx.** Ferryx is one of the client/daemon runtimes that product uses,
and `/api/v1/supervisor/*` is the way the app exposes that product's remote surface. The supervisor's reason for existing
is not explained as a feature of the Ferryx app.

This document only settles "what attaches where." Implementation is a separate task.

## Layer separation

| Layer | What it is | Surface | Verdict |
|---|---|---|---|
| Supervisor | A separate product. Decides on goals, requests and dispatch | Ferryx app remote API (`/api/v1/supervisor/*`) | Product boundary: it goes here |
| 3 apps | instinct / vooy / pickle | Each in its own app | Detach from Slack |
| Hub cron | 19 scheduled reports | 4 Slack channels | Stay on Slack |

Transport (where you talk to it) is separate; storage (the record) is shared. All three go through `sessions` (308 rows) /
`messages` (7030 rows) in `~/.ferryx/hub/hub.sqlite`, so memory is already in one place.

## Measured evidence

- `supervisor_channel_bindings` has **0 rows**: the supervisor is not bound to any Slack channel.
  `chat/slack_supervisor.rs` is a dormant path that only runs when a binding exists. So the separation is already a fact.
- `chat_outbox`: **all 496 rows are platform=slack**.
- 19 of the 31 `scheduled_jobs` deliver to Slack: `#work` (C0CATRWNX3J) 12, DM (D0C9HNVUK5M) 4,
  `#omo-home` (C0C9XG5FP8W) 2, `#aside-ideas` (C0CA1C16N49) 1.
- The transport branch in `deliver_run_output` in `schedule.rs` has only `slack` / `discord`; anything else is an error.
  There is no web or app delivery path.
- The Ferryx app's push `PushKind` has **only two kinds**, `NeedsInput` / `Finished(Duration)`.
  It is not a channel for carrying cron reports, so the idea of moving reports to app push does not work at all.
- **156** of the 13,713 rows in `inbox_items` have `source='cron'`: cron reports are already stored in the inbox.
- `supervisor_pending_wakes` has **0 rows**: supervisor wakes come only from goal events, and cron does not trigger them.

## Handling the 3 apps

| App | Current wiring | How to disconnect |
|---|---|---|
| vooy | launchd `cc.ferryx.vooy-bridge` → Slack DM `D0CFK3E6S3V` | `launchctl bootout`, rename plist to `.disabled` |
| pickle | launchd `cc.ferryx.pickle-bridge` → Slack DM `D0CFL1E3WKX` | Same |
| instinct | No bridge. Third-party Slack app `A0AB2JKV29L` (bot `U0C9XFB2G9H`) posts directly to DM `D0CAY3MBTCY` | Remove the app from the workspace |

instinct is primarily iMessage, SMS and WhatsApp, and has no app of its own. Slack is only an extra channel,
so nothing is lost by removing it. The recent DM history is mostly automatic `New Assistant Thread` messages.

## hark removal (done)

At the user's instruction, `hark는 브릿지에서 버려` ("drop hark from the bridge"), `harkAdapter` was removed along with its code.
Cleaned up 68 lines of `bridge.ts`; the import, env description and `harkSlots` loop in `main.ts`; and the 3 hark tests
and fixture names in `bridge.test.ts`. The remaining apps are **vooy and pickle**. `bun test` 60 pass / 0 fail, `tsc --noEmit` no errors.
`hark-login.ts`, `hark-bootstrap.ts` and `lane-hark/` are kept with nothing referencing them, and hark will not be reintroduced.

## Do cron reports reach the supervisor?

**Not at present.** Cron only puts them into `inbox_items` with `report_gate::queue` and delivers them to Slack;
it does not issue a supervisor wake. There are two options for connecting them.

| Method | Description | Verdict |
|---|---|---|
| A. Inbox query | At the start of a supervisor turn, read `inbox_items where source='cron'` and include it in the context | **Adopted** |
| B. Issue a wake | On cron completion, `enqueue_wake(cause='cron_result')` | Rejected: it would wake the supervisor 19 times a day, mostly just spending tokens to conclude "nothing to note" |

## Review of Slack alternatives (rejected)

| Candidate | Reason for rejection |
|---|---|
| Buzz | Early stage, Nostr-based. No KakaoTalk, Slack or LINE integration |
| Mattermost | Heavy to self-host and no messenger integration. Agents need a separate bot API |
| Zulip | Good thread model, but no messenger integration |

All three are "team chat that replaces Slack," not "a hub that gathers several messengers on one screen."
The latter is what PirateTalk already does.

## Direction: PirateTalk agent view

PirateTalk web already has an agent view. The `slackView.mode === 'agent'` branch,
`slack/AgentParts.tsx`, `AgentPromptBar.tsx`, `AgentTaskPanel.tsx`, and even grouping by status based on
`AGENT_STATUS_ORDER` all work. However, it is tied to Slack, at `ChatInput.tsx:159`:

```ts
const agentComposer = Boolean(chatId?.startsWith('slack:')) && slackView.mode === 'agent'
```

If the `slack:` condition is made platform-independent and an `agent` platform room type is added to `piratetalk-rs`,
agent conversations work without Slack. Cron delivery can also be moved to that room.

## Wakes from adopted and handed-over panes

The wake scheduler no longer fires only for goals the supervisor dispatched. A pane the owner
already runs can become a goal in two ways, and both feed the same wake path:

- **Adoption.** A legacy lane that the owner adopts is bound to a goal, and every lane event of
  a supervisor-owned lane goes to `wakes::report` keyed by the lane event id, so a re-run after a
  crash is the same wake (`lanes/dispatch.rs`, `hand_to_supervisor`).
- **Handover.** The owner hands a running pane over instead of asking for a new one. In the app
  chat that is one message containing `이 세션 맡아` ("take charge of this session") or "take this session" and exactly one
  `@mention` of the pane (`supervisor/app_work.rs`); zero or several addressed panes ask the owner
  which one instead of guessing. The panel has the same action as `hand_to_supervisor`
  (`src-tauri/src/hub_runtime/panel_autonomy.rs`). The goal is admitted as observed
  (`supervisor/handover.rs`): it commits as running, is bound to the handed-over pane, and its
  initial dispatch intent is superseded in the same transaction, so nothing is typed into the
  pane. Handing the same session over twice is the same goal, and a handover the owner cancelled
  is never recreated. Both handover paths give the goal the same small turn budget of 5.

This is why the panel can show a pane the supervisor never started: the goal observes the pane,
it does not own its transport.

## Who decides nudge, stall and turn limit

Silence of an owned session is watched by one system only: lane oversight
(`lanes/oversight.rs`). It measures quiet from the run's last new evidence, never from a pane's
state changes or screen, and has no environment variable: an idle worker is reminded at 10 and
20 quiet minutes (at most two reminders, `REMINDER_MINUTES`), the lead gets one stall alert at
40 (`STALL_MINUTES`), and the stuck rule and per-run ceilings apply. Exhausted quota silences
all of it. `supervisor/ownership.rs` keeps only the owner's per-goal pause, which oversight reads
before reminding or alerting, and the legacy keys of the retired nudge loop. The turn budget is
the goal's own.

## Every settled goal reports back where it was asked

`supervisor/goal_report.rs` closes the loop. A goal that reaches a settled run state —
completed, degraded (the failure) or awaiting owner (the question) — is reported in the
conversation the request came from. Desktop, phone, CLI and MCP origins get the report in the app
transcript; Slack and Discord origins with a channel binding get it queued into the same channel
and thread, through the ordinary origin reply path. The key `goal-report:<goalId>:<state>` makes
a goal settling one way report exactly once, so a replay writes nothing. The body is the
outcome, the goal title and the state detail with every credential-shaped line removed.

## Conclusions

1. The supervisor stays separated as its own product and goes to the Ferryx app surface. (`supervisor_channel_bindings` already has 0 rows)
2. instinct, vooy and pickle are detached from Slack.
3. The 19 hub cron reports **stay on Slack as they are.** App push is a "look at this now" signal, not a way to carry reports.
4. If the supervisor needs to see cron results, connect them with method A (inbox query).
5. In the long term, the PirateTalk agent view absorbs the conversation surface.
