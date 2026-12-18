# Supervisor chat

Supervisor chat lets you talk to your supervisor from any of your machines and from a paired
phone. This page explains where a chat turn runs, what keeps working when the machine running the
supervisor is unreachable, and how to move the supervisor yourself.

## Where a turn runs

Exactly one machine holds the supervisor lease at a time. That machine is the **holder**. Every
other machine signed in to the same account is a **standby**.

- **The holder executes.** Every chat turn runs on the holder: its hub stores the thread and the
  turns, and its harness CLI (Claude Code, Codex, OpenCode, the Cursor CLI or `mhc`) produces the
  reply. A standby never runs a hub and never starts a harness for chat.
- **A standby proxies.** When you chat on a standby, its daemon forwards the request to the
  holder over the paired end-to-end encrypted channel and shows the holder's answer. A phone
  does the same through the paired device routes. If the holder answers that the lease has moved,
  the request follows the new holder once.
- **Each turn is idempotent.** Every send carries a `requestId`. If an answer is lost and the send
  is retried with the same id, the holder replays the stored answer and the harness does not run
  again.
- **Every reply is stamped.** The runtime stamp under a reply names the machine that executed it,
  the harness and model, the API key variable it used and how long the turn took.

A chat reply that was started from another device sends a push notification. Tapping it opens
`/?panel=chat&thread=<id>` on the phone, which opens that thread. Only the holder sends these, so
one reply never notifies twice.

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
checkpoint it has. Chat turns the old holder completed after that checkpoint are not in it, so
**up to 300 seconds of the most recent chat turns can be missing** after an automatic takeover.
Every other supervisor table has the same window. Synced memory and messages still queued in an
outbox are not affected.

Nothing forces an automatic takeover; it happens only when the lease rules allow it. A planned
move through `ferryx hub move-here` releases the lease with a fresh checkpoint, so nothing is lost.

## Each machine needs its own harness and key

A turn runs on whichever machine holds the lease, with that machine's harness CLI and that
machine's environment. API keys are never stored, synced or sent: Ferryx only records the name of
the environment variable a harness reads (for example `ANTHROPIC_API_KEY`) and whether it is set
on that machine.

So that any machine can take over, install the harness CLI and set its key on every machine you
want to be able to hold the lease. Onboarding shows, per machine, whether a harness is installed
and whether its key variable is configured, and a standby shows whether it could take over. A
machine without them can still chat as a standby, because the holder runs the turns.

## Moving the supervisor yourself

There is no move button in the desktop or phone apps. The only manual way to move the supervisor
to a machine is to run this on the machine that should take over:

```bash
ferryx hub move-here
```

It is also the recovery path when an automatic takeover is blocked; the holder banner shows the
reason and points to this command. See `ferryx hub move-here --help` for `--force --confirm` and
`--replace-local`.
