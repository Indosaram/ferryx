# CarPlay voice-approval screen

The screen a driver meets when Ferryx asks them to approve something. It is the whole car
surface: there is no second screen, no settings, no session browser. Design constraint first —
Apple's `carplay-voice-based-conversation` category forbids text and imagery in response to a
query, so the screen is a state indicator plus a voice, and everything a driver needs must fit in
what is spoken.

Reference point: Steer and similar approval-only car surfaces. They work because the car asks one
question at a time, reads it completely, and never lets a timeout decide.

## Screen map

```
launch
  └── CPListTemplate "Ferryx"        root; session titles of everything blocked
        └── CPVoiceControlTemplate   pushed only while there is something to answer
              ├── speaking          reading the request aloud
              ├── listening         the microphone is open
              ├── thinking          the answer is in flight
              └── waiting           nothing needs you / cannot act
```

Depth is 2, inside the three-template limit. The root list never carries a question or a command
as text: a title is a session name, and a session name is not an answer to a voice query.

Why a voice control template rather than a list of options: option labels would be text in
response to a query, and reading four labels aloud costs more attention than the driver has. The
states carry the affordance ("Listening", "Working on it") and the voice carries the content.

## The four states

| State | Identifier | Indicator | Entered when |
| --- | --- | --- | --- |
| Speaking | `speaking` | "Reading the request" | a prompt is being read |
| Listening | `listening` | "Listening" / "Go ahead" | the microphone opens |
| Thinking | `thinking` | "Working on it" | an answer or a spoken message is in flight |
| Waiting | `waiting` | "Nothing needs you" | queue empty, unreachable, or not signed in |

`activateVoiceControlState(withIdentifier:)` is only valid after the template is presented —
activation issued before the push completion is dropped by the system, which is why the push
completion handler is what starts the first listen. States repeat their indicator animation; the
system rate-limits switching, so the surface changes state at most once per utterance.

## One prompt, start to finish

1. Fetch `GET /api/v1/supervisor/panel` with the stored bearer token.
2. Order every open decision by risk: `permission` → `approval` → `question`, then by session
   title. A permission prompt can destroy work; a question only asks.
3. Speak the session title, the question, and — when the prompt carries one — the command in
   full: "Deploy. Run `cargo publish --dry-run` in ferryx. Approve or reject?" A driver who
   cannot scroll back must hear exactly what would run.
4. Listen for up to 8 seconds.
5. Resolve the utterance against the prompt's own option list (below), post
   `POST /api/v1/supervisor/decisions/{sessionRef}/answer` with `{promptId, screenRevision,
   optionIndex}`, say "Done.", and move to the next prompt.
6. When the queue empties, pop the voice template and go back to the root list. If anything
   arrived while speaking, fetch once more; otherwise stop — the surface does not poll.

## Utterance grammar

Resolution order matters, and it is the difference between a car surface that works and one that
guesses:

1. **A literal option label.** "Stop" chooses an option called *Stop* before it means "stop
   listening". Without this, an option named after a control word is unreachable.
2. **Control words.** `again` / `repeat` → say it once more. `skip` / `next` / `not now` →
   leave the card open, move on. `stop` / `never mind` → end the surface.
3. **Approval families.** approve/allow/yes/accept/confirm/proceed and
   deny/reject/no/decline/refuse. These map to a labelled option when one matches; when the prompt
   has exactly two options they map to index 0 and index 1, because a two-option permission card
   is affirmative-first by construction.
4. **Anything else is conversation.** The words go to `POST /api/v1/supervisor/converse` with the
   session as the mention, and the reply is spoken. An unmatched phrase never becomes a guessed
   option index — the one thing a driver cannot recover from.

Normalization strips punctuation and case before matching, so "Approve." and "approve" are the
same utterance.

## Timing budget

| Interval | Value | Why |
| --- | --- | --- |
| One listen | 8 s | Long enough for a sentence, short enough that silence is noticed |
| Whole surface | 10 min | Matches the desktop supervisor's escalation expiry; after that the card is the desktop's |
| Between prompts | none | The next prompt is read as soon as the previous answer lands |

Silence is never consent. A listen that hears nothing returns the prompt untouched — the driver
who says nothing leaves the card exactly where the desktop can still answer it. No timeout
approves, rejects, or escalates anything.

## Failure modes, and what the driver hears

| Condition | Spoken | State |
| --- | --- | --- |
| No stored credentials | "Sign in to Ferryx on your phone to use this screen." | waiting |
| 401 / 403 | "This phone can no longer act on Ferryx. Open the app to sign in again." | waiting |
| 409 stale | "That question already changed." — the card is dropped | speaking |
| Network failure, cache present | "Ferryx is not reachable right now." — cached session titles stay on the root | waiting |
| Microphone or speech denied | "Microphone access is off. Turn it on in Settings to answer from the car." | waiting |
| Unmatched option index | "That is not one of the options." — listen again | listening |

Nothing here shows a red error screen: a driver gets one sentence and a state, and the desktop
keeps the work.

## What this surface deliberately cannot do

- Type, read code, or scroll a terminal.
- Choose an option the prompt does not carry, or invent one.
- Approve on silence, on a timeout, or on an ambiguous phrase.
- Answer more than one prompt per utterance.
- Start, stop, or restart a session. Stopping work is a destructive action and stays on the phone
  and the desktop.

## Credential seam

The car never owns a login. `CarPlayCredentials` reads
`Application Support/Ferryx/carplay-credentials.json` — `{"baseURL": "...", "token": "..."}` —
where `baseURL` is the connected supervisor host's gateway base URL and `token` is that host's
device bearer token (never the account server session token, which host gateways reject). The
mobile Rust crate exposes `write_carplay_credentials(baseUrl, token)` (atomic `0600` write on
iOS, no-op stub on non-iOS targets) and `clear_carplay_credentials()` in
`mobile/src-tauri/src/carplay_credentials.rs`, invoked through guarded helpers in
`ui/src/remote/accountSession.ts`. Direct-host credential sync is implemented in
`ui/src/remote/RemoteApp.tsx` (via the `carPlayBaseUrl` effect): when connected to a direct-paired
host (`accountHostBaseUrl === null && activeHost`) with a device bearer token, it writes
`{"baseURL", "token"}`; otherwise (including host disconnect/forget or an active account tunnel) it
clears the file, and `clearStoredAccountSessionToken()` also clears it on sign-out. Account tunnels
are Noise IK end to end rather than plain HTTPS to `/api/v1/supervisor/*`, so they give CarPlay no
credentials and the car says "Sign in to Ferryx on your phone to use this screen." until a
direct-paired host is connected (or E2E tunnel transport is added to CarPlay).

## Acceptance, once Apple grants the entitlement

1. Simulator: one open decision → heard in full, answered by voice, card leaves the panel.
2. Two decisions of different kinds → the `permission` one is read first.
3. Silence for the full listen window → the card is still open on the desktop.
4. "Skip" → the card is still open, the next prompt is read.
5. Unmatched sentence → goes to converse, the supervisor's reply is spoken.
6. Airplane mode → "not reachable", no crash, cached titles still listed.
7. Answer taken on the desktop first → the car's answer gets 409 and says so.
8. Ten minutes with no answer → the surface returns to the root list.
