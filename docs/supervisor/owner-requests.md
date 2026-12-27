# Owner requests, answers and delivery

How a message from the owner becomes an answer he actually receives. The rules hold on every
surface (Slack, Telegram, Discord, dashboard, app). Code: `chat` and `supervisor`
in `crates/ferryx-hub-engine/src`, `supervisor_chat` in `crates/ferryx-hub-agent/src`.

## Why it is built this way

Each chat adapter used to decide by itself when a request was answered, and several tables each
held a view of what was delivered. A posted failure notice counted as an answer, a turn cut off
by a restart was lost, and a message to a dead address was retried without end. The state now has
one owner per question:

| Question | Record | Code |
|---|---|---|
| Is this request answered? | `owner_answer_obligations` | `supervisor/obligations/lifecycle.rs` |
| Did this text reach a chat? | `chat_outbox` | `chat/reply.rs` |
| Which model runs a turn, and how did it fail? | mhc's default model; `TurnFault` | `supervisor/core_agent.rs`, `supervisor/fault.rs` |

## Requests

An adapter opens a request, runs the turn and settles it with a `TurnEnd`. It never writes
request state itself.

- `Answer` queues a `chat_outbox` row and links it (`answer_outbox_id`). Database triggers
  (migration 0940) close the request when that row is delivered, whoever posts it and however late.
- `Silence` closes the request: the supervisor chose to say nothing.
- `Nothing` leaves it open; the lead continues it.
- `Failed` tells the owner and leaves it open. The turn runs again after 1, 5, 15, 30 and 60
  minutes, for at most 24 hours. After that he is told once to send it again.
- `Refused` and `Stopped` end it without an answer.

A turn cut off by a crash, a restart or a dropped connection was never settled, so
`resume_forever` runs it again from `resume_json`. It claims nothing while no engine is
installed, so waiting does not use up attempts.

A turn that runs again keeps its source message id and finishes the work once. Admission is keyed
by that id, and a question records the message that answered it (`answered_by`, `answered_body`,
`answered_option`; migration 0946), so a run cut off between the two takes the same answer again.
Any other message's answer to that question is refused as stale. When no tool call of the turn
finishes the answer, the hub does at the end of the turn (`WorkToolHandler::finish_turn`). A
question whose answer still became no work when its message is settled for good is open again. So
is one a supervisor chat turn answered, when that turn ends: a chat turn never runs again. An
answer whose turn sent the owner's words to a running goal (`correct`) supersedes the question.
An older build recorded no source, so `resume_forever` opens again, before it claims anything, a
question such a build marked answered in a turn cut off before its goal.

A source id must name one message for good. Telegram numbers a chat's messages per bot, so every
stored Telegram message id carries the bot's user id. An older build stored the number alone; its
notices still take a reply when the message replied to is the bot's own and has the notice's text
and delivery time.

## Delivery

Every text the hub says in a chat goes through `chat_outbox` (`reply::queue_and_post`, or
`enqueue` and `post_queued`). A row ends delivered, cancelled, uncertain or failed.

- A temporary error waits longer before each try. A row still undelivered at the end of
  its retry window (longer for a goal report sent in parts) fails.
- `HubError::permanent_refusal` types an error the platform will never take back. A refused
  address sends the row once to the owner's own chat (`rerouted_from` keeps the first one). A
  refused text, or a second refused address, ends the row with `failed_at` and `failure`.
- The owner's address is read when the row is sent, not when it is written.
- `direct` marks a line of a conversation: the outbound rate cap never holds it.

## Which question a message answers

`chat_posts` (migration 0956) holds every message the hub put in a messenger, whoever wrote it:
turn replies, notices, reports, cron output, files. The function that calls the messenger's API
records it (`chat/posts.rs`), so a new sender needs no code of its own. A deleted message is taken
out again; an edit or a message only one person sees is no post.

- `asks_json` lists the questions a post shows. It is written when the post is queued or sent, and
  nothing compares texts later. A question shown again has a second post, and a reply to either
  answers it. A list of the same projects without the question's id is no question.
- A bare number or name is for the question the newest post shows, if it shows one.
- A reply answers only a question its target shows. While the question an answer led to (the host
  of a project) is open, a reply to the answered one is an ordinary message.
- `owner_answer_obligations.answers_question` notes what a message was for before its turn runs. A
  notice that asks the owner to send the message again shows that question again, so the number he
  sends next answers it. So do the replies to "stop everything" and "resume" and every answer the
  hub gives itself while a stop is in force.
- A question that a stopped turn gives back behind a newer post, such as the reply to "resume", is
  posted there once more (`obligations::show_reopened`), however late the turn settles.
- A supervisor chat turn stopped after it listed a question's options keeps its partial reply, and
  the hub adds the question with its id.
- A turn's status line is no post. A message whose send had no known outcome counts from when it was
  sent, also when it is found in the chat later.
- Posts that show a question are kept; the others go with the other ledgers (`retention.rs`), but
  not while a question asked before them in that chat is open.

## Model calls

A supervisor session follows mhc's default model: a session left on another model is switched
before its next turn. A missed deadline is `TurnFault::TimedOut`, not a cancellation.

## Adding a surface

Add a `Resume` variant carrying what the adapter needs to run the turn again, open requests with
`OpenRequest`, end them with `settle`, and post through `chat/reply.rs`.

The full path, from a failed first turn to the owner's completion report, is tested by
`s21_an_owner_message_ends_in_a_report_though_its_first_turn_died` in `supervisor/tests/behaviour.rs`.
