# Talking to your supervisor

The supervisor is one long-lived coding agent running in a Ferryx terminal pane. Its pane, and every
pane it starts (channels, people, webhooks, workers, jobs), belongs to the supervisor, not to your
projects: no tab, sidebar row, phone list or `ferryx-cli session list` shows them, and a saved layout
that still names one drops that tab without stopping the process. You follow their work in the
supervisor chat, where progress, questions, results and problems appear. **Open terminal** on the
supervisor screen shows its pane in a view of its own; closing that view leaves the pane running.
The header's Stop and Start stop and start the supervisor's own session. A worktree where the
supervisor's work still runs cannot be deleted until that work ends. Panes you opened yourself stay
yours, also while the supervisor writes to them. This page explains which conversation a message joins,
what happens to it while the agent is busy, what keeps working when the machine running the
supervisor is unreachable, and how to move the supervisor yourself.

## Which session a message joins

| Sent from | Session | The reply appears |
|-----------|---------|-------------------|
| App, phone, live voice, your Discord voice, your direct messages | the default session, shared by all of them | where you sent it |
| A shared Slack or Discord channel | one session per channel, shared by everyone in it (you included) | in that channel or thread |
| A direct message from another admitted person | a session of their own | in that conversation |
| A webhook | a read-only session without tools | at the webhook's destination |

Nothing of your own conversation, memory or vault reaches a channel or another person. Only you
can approve an irreversible action; a channel waiting for that approval is told so once.

Known limit: a channel, another person's direct message or a webhook gets its own session, and your private data is kept out of its prompt. It is **not a sandbox**: that session's agent runs as your operating-system user, so if it has a shell it can still open your files. Open a channel only to people you would let do that. The same applies to worker panes started by someone else's request. Your global agent
instruction files (such as `~/.claude/CLAUDE.md`, `~/.codex/AGENTS.md` or your own `mhc` rules)
**are still read by these sessions**, because no agent can be told at launch to skip them. Do not
put anything private in those files.

## While the agent is working

- A new message is queued and answered after the running turn.
- "Send now", and anything you say in a voice call, is steered into the running turn. Messages
  that share a turn get one reply.
- Stopping ends the turn of that session only. Interrupting a voice call stops the speech, not the
  work; the reply is in the app transcript.
- Every message has a request id. A retry with the same id returns the stored result, so a message
  runs at most once. If a restart makes it impossible to know whether a message ran, you are told
  so and it is not run again.
- If the pane is closed or the agent exits, the next message starts it again and continues the
  conversation where the agent supports resuming it.

In a Discord voice channel only the speech of the person who ran `/voice join` (you) is taken. The
reply is spoken there and is not posted to a text channel. While you are alone in that voice
channel it is your default session; while anyone else is in it, it is that voice channel's own
session, so nothing of your private conversation is spoken to them.

## Work without a message from you

After the supervisor is set up, events from the work it runs (a worker stopped, a check failed, a
delivery finished) reach the default session as internal messages, never ahead of one of yours. The
agent acts through its tools and writes to you only when a decision is yours, with a
recommendation. A goal is `supervised` unless you choose `off` or `full` for it. At the daily
token limit internal work is held and you are told.

## Where it runs

Exactly one machine holds the supervisor lease at a time, the **holder**; the supervisor panes run
there. Every other machine signed in to the same account is a **standby** that forwards your
messages to the holder over the paired end-to-end encrypted channel and never starts an agent for
them.

## When the holder is unreachable

The holder can be asleep, offline or out of reach of the relay. While it is:

| What | Works? | Notes |
|------|--------|-------|
| Send a message | Yes, held | The app or phone you typed it on keeps the message and shows it as held. While that app runs it offers held messages to the holder again every 15 seconds, also with the chat closed, and sends them in the order you typed them. A message the holder accepted once is never stored twice: it keeps its request id. |
| Read and edit synced memory | Yes | Every machine has its own memory store (see below). |
| Open a session, read its history | No | Sessions live on the holder. |
| Change harnesses | No | Harnesses are set up on the holder, and only there. |

Held messages live on the device that holds them, not on a standby daemon: a message typed on a
phone waits on that phone, and is sent once the phone can reach the holder again. Closing the app
pauses the retries until it is opened again; nothing is lost.

### Messages queued by an earlier version

Before the supervisor moved to panes, a standby kept unsent app messages in its **offline
outbox** (`<data>/supervisor-chat/chat-outbox.json`). After the update, each daemon hands every
message still queued there to the holder once, in order, as your message in the default session
and under its original request id, so a message that already arrived is not run twice. It keeps
trying every 30 seconds while the holder cannot be reached. A message the holder refuses for good
stays in that file marked as failed with the reason; the file is removed once all its messages
were delivered.

## Memory

Synced memory is not stored in the supervisor hub. Each machine keeps its own memory store in a
separate database next to its daemon data. Stores exchange changes with each other over the same
paired encrypted channel, and the exchange is convergent: every machine ends up with the same set
of memories, whichever order the changes arrive in. Because of this:

- you can read, add, edit and forget memories on any machine, holder or standby, online or not;
- a memory written while machines were apart reaches the others when they reconnect;
- a takeover does not touch the memory store, so the new holder's next turn recalls memories
  written on it while it was a standby.

## Takeover and the 300 second window

The holder writes a checkpoint of its hub every 300 seconds and when it releases the lease. When
the holder is lost and a standby takes over automatically, the new holder starts from the latest
checkpoint it has. Messages the old holder handled after that checkpoint are not in it, so
**up to 300 seconds of the most recent exchange can be missing** after an automatic takeover.
Every other supervisor table has the same window. Synced memory and messages still held on your
devices are not affected.

Nothing forces an automatic takeover; it happens only when the lease rules allow it. A planned
move through `ferryx hub move-here` releases the lease with a fresh checkpoint, so nothing is lost.

## Each machine needs its own agent sign-in

The supervisor runs on whichever machine holds the lease, with the agent installed and signed in
there. Install and sign in the agent on every machine you want to be able to hold it. An agent that
gives no end-of-turn signal is refused with the reason.

A move stops the supervisor and channel panes on the old machine. The new one starts fresh sessions
from the task records, the recent exchange and the messages not yet delivered; the agent's own
transcript is not copied.

## Moving the supervisor yourself

There is no move button in the desktop or phone apps. The only manual way to move the supervisor
to a machine is to run this on the machine that should take over:

```bash
ferryx hub move-here
```

It is also the recovery path when an automatic takeover is blocked; the holder banner shows the
reason and points to this command. See `ferryx hub move-here --help` for `--force --confirm` and
`--replace-local`.
