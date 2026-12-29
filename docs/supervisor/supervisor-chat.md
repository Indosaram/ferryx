# Talking to your supervisor

The supervisor is one long-lived coding agent running in an ordinary Ferryx terminal pane. You can
open that pane as a terminal or as a chat. This page explains which conversation a message joins,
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
reply is spoken there and is not posted to a text channel.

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
| Send a message in an existing thread | Yes, queued | The machine you are on stores it in its **offline outbox** and shows it as "Queued, will be delivered automatically". On a phone, the first reachable standby keeps the queue, and the chat pill reads `<holder> unreachable · N queued on <standby>`. The holder banner on a desktop standby counts the queued messages. |
| Discard a failed message | Yes | A message the holder refused stays in the outbox, marked failed with the reason, until you discard it from its row. |
| Read and edit synced memory | Yes | Every machine has its own memory store (see below). |
| Start a new thread, read a thread's history | No | Threads live on the holder. Thread creation is disabled with a reason until the holder answers. |
| Change harnesses | No | Harnesses are set up on the holder, and only there. |

The outbox lives in the standby daemon's data directory, outside the hub directory, so it
survives restarts and a takeover. It holds up to 200 messages or 1 MiB, failed messages
included. When it is full, new sends are refused until a message is delivered or discarded.

Queued messages are delivered one at a time, in the order you sent them; a message that cannot
be delivered yet holds back the ones after it:

- **The holder comes back.** The standby forwards each queued message to it. If the connection
  drops before the answer arrives, the standby sends the message again; the holder runs each
  `requestId` at most once and answers a repeat with the result it already has, so a message
  never runs twice.
- **This machine takes over.** If the standby becomes the holder, it runs the queued messages
  itself after it has imported the old holder's checkpoint.

A message the holder refuses for good (for example, its thread no longer exists) stays in the
outbox marked as failed, with the reason, until you discard it.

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
Every other supervisor table has the same window. Synced memory and messages still queued in an
outbox are not affected.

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
