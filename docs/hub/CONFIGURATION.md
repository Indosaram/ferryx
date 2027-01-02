# Hub configuration

The hub (`crates/ferryx-hub`, started by the Ferryx daemon) has no built-in owner, language, time
zone, model or personal URL. This page lists what a new owner sets, the default for each setting,
and what happens when it is unset. How the hub moves work, and how to upgrade and roll back its
database, is in [WORK_CORE.md](WORK_CORE.md).

## Where settings come from

Every setting is read through `hub_env::var`, in this order:

1. The daemon's own environment.
2. The hub env file `~/.ferryx/hub/env` (or the file `FERRYX_HUB_ENV_FILE` names): `KEY=VALUE`
   lines, mode 0600. `ferryx hub env import --from-plist <plist>` fills it from an omo-gateway
   launchd plist.
3. For the few settings that have one, the JSON config file at `FERRYX_HUB_CONFIG` (camelCase
   keys). The environment and the env file win over the file.

Secrets (`SLACK_BOT_TOKEN`, `SLACK_APP_TOKEN`, `OPENAI_API_KEY`) are also read from `NAME_FILE`
(a path; it wins over `NAME`) and then from `~/.ferryx/hub/secrets/<name>`.

## Minimal setup

```sh
# ~/.ferryx/hub/env
SLACK_BOT_TOKEN=xoxb-...
SLACK_APP_TOKEN=xapp-...
FERRYX_HUB_SLACK_OWNER=U0123456789
SLACK_HOME_CHANNEL=C0123456789
FERRYX_HUB_OWNER_LANGUAGE=en
FERRYX_HUB_OWNER_TIMEZONE=America/New_York
```

## Owner

| Setting | Config file key | Default | When unset |
|---|---|---|---|
| `FERRYX_HUB_SLACK_OWNER` | `ownerSlackId` | none | The owner: the one person who approves held actions and changes owner settings. Only when it is unset does the first `SLACK_ALLOWED_USERS` entry count as the owner; another listed person never does. With neither set, the hub runs with **no owner**. At load it logs the error `no hub owner is configured`. There is no owner DM, so the lead is `OMON_LANE_DEFAULT_LEAD` or the meta session. People may still talk and order work, but nobody can approve a held action. The hub never falls back to a hardcoded person. |
| `FERRYX_HUB_DISCORD_OWNER` | `ownerDiscordId` | none | The owner's Discord user id. It is the owner DM when `OMON_HOME_PLATFORM` is `discord`; on a Slack hub it is unused. With it unset on a Discord hub, the hub logs `no hub owner is configured` and has no owner DM. |
| `SLACK_ALLOW_ALL_USERS` | - | on | Everyone in a Slack channel the app is in, and everyone who can send it a direct message, may talk to the bot, order work and press its buttons. The mention, thread, `SLACK_ALLOWED_CHANNELS`, `SLACK_IGNORED_CHANNELS` and `SLACK_ALLOW_BOTS` rules still apply. `0`/`false`/`no`/`off` limits it to `SLACK_ALLOWED_USERS` and the owner. Approvals of held actions and owner settings stay with the owner whatever this says; with no owner set nobody can approve, and the refusal says how to set one. Each bot reads its own value. |
| `SLACK_ALLOWED_USERS` | - | empty | Comma or space separated Slack user ids. With `SLACK_ALLOW_ALL_USERS` unset, a non-empty list limits who may talk to the bot, order work and press buttons to these people and the owner. With the flag on it limits nothing. Its first entry is the owner only when `FERRYX_HUB_SLACK_OWNER` and `ownerSlackId` are both unset. |
| `SLACK_HOME_CHANNEL` | `slackHomeChannel` | none | Informational notices (results, recovered cron jobs) go to the owner DM. The first id in a comma list is used. A leading `#` is dropped. The env value wins over the file. |
| `DISCORD_HOME_CHANNEL` | `discordHomeChannel` | none | Discord channel id for informational notices when `OMON_HOME_PLATFORM` is `discord`. Unset (or blank) sends them to the owner DM. A leading `#` is dropped, the way a copied channel link arrives. |
| `OMON_HOME_PLATFORM` | `homePlatform` | `slack` | Which platform carries owner traffic: the owner DM, informational notices, approval cards and the lead session. `discord` uses the Discord owner id and home channel. Anything else, and an unset value, keeps Slack, so a typo never moves the owner's alerts. The environment wins over the file, but an unset environment variable leaves the file's value in place. |
| `SLACK_FREE_RESPONSE_CHANNELS` | - | empty | Channels where the bot answers without a mention, in addition to the home channel. |
| `OMON_LANE_DEFAULT_LEAD` | - | the owner DM session | Overrides the lead session key that lane events, the action loop and owner alerts address. |
| `OMON_SLACK_PERSONA_FROM` | - | none | The omo Slack persona that the owner-DM lead runs as. Its memory repo is `bot-<persona>`. Unset, owner directives are read from the only `bot-*` memory repo, if there is exactly one. There is no built-in persona. |
| `OMON_OWNER_MEMORY_ROOT` | - | the lead bot's omo memory repo | Owner directives (standing preferences) are read from here. Without it the hub looks for `bot-<OMON_SLACK_PERSONA_FROM>` and then for the only `bot-*` repo under `~/.omo/memory/agents`. If neither is found, prompts carry no owner directives and a warning is logged. |

**Before you open the bot to others** (`SLACK_ALLOWED_USERS`, shared channels, webhooks): Known limit: a channel, another person's direct message or a webhook gets its own session, and your private data is kept out of its prompt. It is **not a sandbox**: that session's agent runs as your operating-system user, so if it has a shell it can still open your files. It also still reads your global agent instruction files (such as `~/.claude/CLAUDE.md` or `~/.codex/AGENTS.md`). Open a channel only to people you would let do that.

## Language and time zone

| Setting | Config file key | Default | When unset |
|---|---|---|---|
| `FERRYX_HUB_OWNER_LANGUAGE` | `ownerLanguage` | `LC_ALL`/`LANG`, then `en` | A BCP 47 tag (`ko`, `en-US`, `ja`). Built-in owner-facing texts exist in Korean and English. Any other language gets the English text. Model-written text (kibitzer nudges, briefs) is requested in the owner's language by name. |
| `FERRYX_HUB_OWNER_TIMEZONE` | `ownerTimezone` | `TZ`, then `/etc/localtime`, then UTC | An IANA zone name. Day boundaries follow it: daily judge caps, the usage digest's "yesterday", kibitzer wake caps, inbox filter stats and the breaker's one-alert-per-day rule. Quiet hours follow it too. Time labels (`14:02 KST`, `2026-10-21 19:00 CET`) use the zone's abbreviation. |
| `FERRYX_HUB_QUIET_HOURS` (or `OMON_SESSION_QUIET_HOURS`) | - | `0-8` | Owner-local hours during which session notices are held until the end hour. `off` disables them. The kibitzer uses the same 00:00-08:00 owner-local window. |

The locale is resolved once, the first time it is used. `HubConfig::load` runs at daemon
startup, before any owner-facing text is built. It copies `ownerLanguage`/`ownerTimezone` from the
config file into `FERRYX_HUB_OWNER_LANGUAGE`/`FERRYX_HUB_OWNER_TIMEZONE`, but only when neither the
environment nor the env file sets them. Edit a setting and restart the daemon to apply it.

## Models

The hub chooses no model. The supervisor's conversation runs on the agent and model picked for its session. Every engine
judgment and cron turn runs on mhc's configuration: its default model, its retry
model fallback (`retry.modelFallback` and `fallbackChains` in `~/.omo/agent/settings.json`), and
`--model` only for a cron job with an explicit `model_override` (also exported to its scripts as
`FERRYX_CRON_MODEL`, which is unset otherwise). Change models with mhc (`/model`, or its
settings file). `ferryx hub setup` asks mhc which default model it resolves and shows it with the
fallback chain. The retired keys `OMON_DEFAULT_MODEL`, `OMON_BACKGROUND_MODEL`,
`OMON_MODEL_SMALL`, `OMON_OMO_FALLBACK_MODEL` and `FERRYX_HUB_MHC_[BACKGROUND_]PROVIDER`/`MODEL`
are ignored; setup lists any still in the env file, and `ferryx hub env import` skips them.

| Setting | Default | When unset |
|---|---|---|
| `FERRYX_HUB_OWNER_MEMORY_DIGEST_HOURS` | 6 | Least hours (1-168) between two owner-memory digests: the one engine turn that learns the queued owner messages ([owner-memory digest](../supervisor/unified-cutover.md#owner-messages-and-the-owner-memory-digest)). |
| `FERRYX_HUB_OWNER_MEMORY_DIGESTS_PER_DAY` | 4 | Most owner-memory digests per UTC day (0-24); 0 turns them off. Nothing queued means no digest and no engine call. |
| `FERRYX_HUB_MHC_DAILY_TURN_BUDGET` | none | An optional positive daily budget for supervisor engine turns. Unset means no budget. |

## Judge (typesafe-judge / jev)

| Setting | Default | When unset |
|---|---|---|
| `TYPESAFE_API_KEY`, `TYPESAFE_URL`, `TYPESAFE_MODEL` | none | Passed to the `typesafe-judge` binary (on `PATH` or `~/.cargo/bin`). Without them the judge fails and the hub falls back to one small-model JSON turn, up to `OMON_JUDGE_FALLBACK_DAILY_CAP` per day. After that it gives the conservative answer. The values come from the environment or env file, never from `~/.zshenv`. |
| `OMON_JEV_ENABLED` | on | Only `0`/`false`/`no` turn the judge off. |
| `FERRYX_HUB_JUDGE_OWNER_DAILY` | `OMON_JEV_DAILY_CAP`, else `300` | Judge calls per owner-local day for owner triage: inbox, KakaoTalk and mail classification and reading owner messages. When it is spent those items get conservative answers until midnight and the owner gets one Action alert that day. |
| `FERRYX_HUB_JUDGE_INTERNAL_DAILY` | `150` | Judge calls per owner-local day for the hub's internal checks (directive delivery, commitments, lessons, goal and cron checks). Spending it never stops owner triage; cron remediation keeps a reserved slice past it. |
| `OMON_JEV_DAILY_CAP` | `300` | Legacy owner triage cap, read only when `FERRYX_HUB_JUDGE_OWNER_DAILY` is unset. |
| `OMON_JUDGE_FALLBACK_DAILY_CAP` | `50` | Fallback model turns per owner-local day. |

## Inbox and integrations

| Setting | Default | When unset |
|---|---|---|
| `OMON_INBOX_ENABLED` | on | `0`/`false`/`no` stops the inbox watchers. |
| `OMON_PIRATETALK_URL` | optional | Base URL of a PirateTalk (KakaoTalk bridge) server for the Kakao inbox source. Set it only if you run one. **Known gap:** `inbox_watch::fetch_kakao` still falls back to the original owner's server when this is unset. Until that fallback is removed, set the URL explicitly or disable the Kakao source. |
| `OMON_INBOX_KAKAO_ROOMS` | all rooms | Restricts the Kakao source to these rooms. |
| `FERRYX_HUB_QUOTA_URL` | `http://127.0.0.1:18801` (planned) | The model gateway's quota endpoint. Cron remediation checks it directly before it claims a quota problem. **Known gap:** `cron_remediate::HubRuntime` still hardcodes `http://127.0.0.1:18801` and does not read this variable yet. |
| `TRACKER_REQUESTERS` | none | Comma separated inbox author names whose `bot`-classed requests `/api/agent/requests` lists for openlinear to mirror. Unset lists none. |

## Notices and cron

| Setting | Default | When unset |
|---|---|---|
| `FERRYX_HUB_NOTIFY` (or `OMON_SESSION_NOTIFY`) | `actionable` | `all` also posts plain turn-complete and progress notices. |
| `FERRYX_HUB_NOTIFY_AFTER_SECS` (or `OMON_SESSION_NOTIFY_AFTER_SECS`) | `1800` | How long a session notice waits before it is posted. |
| `FERRYX_CRON_RUN_ID` | set by the hub | Not a setting. The hub exports it to every cron job script. A script that reports a failure to the hub should pass it as the report's `incident`. The hub's own remediation of that run is then recognised as the same incident and reported once. |

## Debug builds only

For the end-to-end restart script (`scripts/qa/supervisor-delivery-e2e.sh`). Release builds do not read them.

| Setting | Effect |
|---|---|
| `FERRYX_WORK_LIMITS_MS` | A positive number of milliseconds that replaces the `host_unreachable`, `child_goal`, `external_event` and `capacity` block limits and the 24 h reminder delay. |
| `FERRYX_WORK_CRASH_AT` | `<command>:committed` or `<command>:before-effect` (for example `claim:committed`): the hub aborts at that point. |
| `FERRYX_WORK_CRASH_ONCE` | A marker file path. The hub creates it at the first abort and does not abort again while it exists. |

## Storage

| Setting | Config file key | Default |
|---|---|---|
| `FERRYX_HUB_DB` | `databasePath` | `~/.ferryx/hub/hub.sqlite` |
| `FERRYX_HUB_CONFIG` | - | none: the config file is optional |
| `FERRYX_HUB_ENV_FILE` | - | `~/.ferryx/hub/env` |
