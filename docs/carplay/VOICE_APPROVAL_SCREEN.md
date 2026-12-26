# CarPlay live voice & voice-approval screen

The screen a driver meets when opening Ferryx in CarPlay. It is the whole car surface: there is no
second screen, no settings, no session browser. Design constraint first — Apple's
`carplay-voice-based-conversation` category forbids text and imagery in response to a query, so
the screen is a state indicator plus a voice, and everything a driver needs must fit in what is
spoken.

Live Voice V2 extends the original approval-only surface into a **hybrid full-duplex supervisor
conversation + voice approval** experience: drivers can answer pending permission/approval prompts
and hold a continuous voice conversation with their Ferryx supervisor, over either a direct-paired
host or an Account E2EE Noise IK tunnel.

## Screen map

```
launch
  └── CPListTemplate "Ferryx"          root; "Talk to Supervisor" / "수퍼바이저와 대화하기"
        │                              (subtitle: connected host label · pending count)
        │                              plus cached blocked session titles when offline/pending
        └── CPVoiceControlTemplate     presented while voice is active
              ├── speaking             assistant is speaking / reading a request
              ├── listening            microphone is open
              ├── thinking             turn or tool call is in flight
              └── waiting              idle, interrupted, or cannot act
```

Depth is 2, inside the three-template limit. The root list never carries a question, command, or
reply transcript as text: only the restart action, host/count metadata, and (when blocked) session
titles.

Why a voice control template rather than a list of options: option labels would be text in
response to a query, and reading four labels aloud costs more attention than the driver has. The
states carry the affordance ("Listening" / "듣는 중", "Working on it" / "생각하는 중") and the
voice carries the content.

## The four states

| State | Identifier | English indicator | Korean indicator (`ko*`) | Entered when |
| --- | --- | --- | --- | --- |
| Speaking | `speaking` | "Speaking" / "Reading the request" | "말하는 중" | Live assistant audio or TTS prompt is playing |
| Listening | `listening` | "Listening" / "Go ahead" | "듣는 중" / "말씀하세요" | Microphone is streaming or capturing speech |
| Thinking | `thinking` | "Working on it" | "생각하는 중" | Status check, answer, tool call, or chat turn is in flight |
| Waiting | `waiting` | "Waiting" / "Nothing needs you" | "대기 중" | Not signed in, unreachable, audio interrupted, or ending |

`activateVoiceControlState(withIdentifier:)` is only valid after the template is presented —
activation issued before the push completion is dropped by the system, which is why the push
completion handler starts the flow.

## Primary path: Full-duplex Live Voice V2

When `ferryx_car_status()` reports `liveAvailable: true`:

1. Request microphone permission (`AVAudioApplication` / `AVAudioSession`; no speech recognizer
   permission is required because audio streams directly to the host).
2. Start `CarPlayAudioEngine`:
   - `AVAudioSession` category `.playAndRecord`, mode `.voiceChat`, options
     `[.allowBluetoothHFP, .allowBluetoothA2DP]` (paired with `UIBackgroundModes: audio` so lock
     screen does not suspend CarPlay audio).
   - Enables hardware acoustic echo cancellation (`inputNode.setVoiceProcessingEnabled(true)` when
     supported) and resamples mic capture via `AVAudioConverter` into ~40 ms chunks of 16 kHz mono
     signed PCM16 LE.
   - Plays incoming 24 kHz mono signed PCM16 LE chunks via `AVAudioPlayerNode` with a bounded
     pending queue (max 120 buffers / 4 MiB).
   - Handles `AVAudioSession.interruptionNotification`, `routeChangeNotification`, and
     `AVAudioEngineConfigurationChange` cleanly; deactivates with `.notifyOthersOnDeactivation` on
     `stop()`.
3. Call `ferryx_car_live_start` (`provider: "auto"`, `threadTitle: "Car"`,
   `includePendingDecisions: true`) over the Rust FFI bridge (`CarPlayRustBridge.swift`).
4. Stream mic PCM16 uplink (`ferryx_car_live_push_pcm`) and play assistant PCM16 downlink.
5. React to server JSON events:
   - `ready` / `state_changed` → update `CPVoiceControlTemplate` indicator and root pending count.
   - `barge_in_ack` → call `audioEngine.cutAssistantPlayback()` immediately (stops and resets
     `AVAudioPlayerNode` on the serialized audio queue without disrupting mic capture).
   - `decision_resolved` → decrement the root subtitle's pending count.
   - `closed` or 10 minutes of inactivity (reset on any user/assistant activity) → stop engine and
     live session cleanly, then dismiss the voice template back to the root list.
6. If `ferryx_car_live_start` fails with a non-auth, non-network error (e.g. live provider
   unavailable), the surface seamlessly falls back to the turn-based flow below.

## Fallback path: Turn-based approvals + continuous supervisor chat

When `liveAvailable: false` (or live startup falls back):

1. Request speech recognition + microphone permission (`SystemCarPlayVoice.prepare()`).
2. Fetch pending decisions via `ferryx_car_list_decisions()`, ordered by risk (`permission` →
   `approval` → `question`, then session title).
3. If pending decisions exist, resolve each by voice:
   - Speak session title, full command (`Command:` / `명령어:`), and question.
   - Listen with `SFSpeechRecognizer` (up to 8 s, auto-finalizing 1.5 s after partial
     transcription stabilizes).
   - Resolve via `UtteranceGrammar.resolve(_:options:)`; post answers via
     `ferryx_car_answer_decision(...)`, or pass unmatched phrases to `ferryx_car_send_turn(...)`
     mentioning the decision's `sessionRef`.
   - Silence never approves; it leaves the card open on the phone and moves on.
   - After the queue empties, refetch once to catch newly arrived decisions.
4. Whether decisions were answered or **zero pending decisions existed**, enter a continuous
   free-form supervisor loop (`listen` up to 12 s with 1.5 s end-of-speech auto-finalize →
   `ferryx_car_send_turn` in thread `"Car"` → speak capped reply → `listen`) until:
   - the driver says a stop command (`UtteranceGrammar.isStopCommand(_:)`),
   - two consecutive silences occur,
   - an audio interruption / disconnect ends the session, or
   - 10 minutes of inactivity elapse.

## Utterance grammar (English + Korean)

Resolution order matters:

1. **Literal option label.** "Stop" or "취소" chooses an option with that label before acting as a
   control word.
2. **Control words.**
   - Repeat: `again`, `repeat`, `다시`, `반복`, `한번 더`, `한 번 더`
   - Skip: `skip`, `next`, `not now`, `건너뛰기`, `넘어가`, `다음`, `스킵`
   - Stop: `stop`, `never mind`, `nevermind`, `그만`, `종료`, `취소`, `끝`, `멈춰`, `됐어`
3. **Approval families.**
   - Affirmative: `approve`, `allow`, `yes`, `accept`, `confirm`, `proceed`, `승인`, `허용`, `예`,
     `네`, `응`, `진행`, `좋아`, `확인`, `수락`
   - Negative: `deny`, `reject`, `no`, `decline`, `refuse`, `거부`, `거절`, `아니오`, `아니`,
     `거절해`, `안돼`, `중단`
   - Maps to a uniquely labelled option, or index 0 / index 1 for two-option cards. Ambiguous
     multi-option prompts fall back to conversation — never a guessed index.
4. **Anything else is conversation.** Sent to the supervisor (`ferryx_car_send_turn`); spoken
   replies are capped to 2 sentences / 140 chars ending with `"More on your phone."` or
   `"더 자세한 내용은 폰에서 확인하세요."` when truncated.

Normalization preserves Hangul and Unicode alphanumerics while stripping punctuation and
collapsing whitespace.

## Timing budget

| Interval | Value | Why |
| --- | --- | --- |
| End-of-speech silence (fallback STT) | 1.5 s | Finalizes immediately after the driver finishes speaking instead of waiting out the cap |
| Approval listen timeout (fallback) | 8 s | Long enough for a sentence, short enough that silence leaves the card open promptly |
| Free-form listen timeout (fallback) | 12 s | Gives room for longer natural questions before auto-finalizing |
| Free-form silence exit | 2 consecutive silences | Quietly ends the session without speaking an error |
| Whole surface inactivity deadline | 10 min (sliding) | Matches the desktop supervisor's escalation expiry; resets on live or turn activity |

Silence is never consent. No timeout approves, rejects, or escalates anything.

## Failure modes, and what the driver hears

| Condition | English spoken cue | Korean spoken cue (`ko*`) | State |
| --- | --- | --- | --- |
| `notSignedIn` / `mode == "none"` | "Sign in to Ferryx on your phone to use this screen." | "폰에서 Ferryx에 로그인한 뒤 다시 이용해 주세요." | waiting |
| `notPermitted` (401 / 403) | "This phone can no longer act on Ferryx. Open the app to sign in again." | "이 폰은 더 이상 Ferryx에 접근할 수 없습니다. 앱을 열어 다시 로그인해 주세요." | waiting |
| `machineKeyChanged` | "The host security key changed. Open Ferryx on your phone to reconnect." | "호스트 보안 키가 변경되었습니다. 폰에서 Ferryx 앱을 열어 다시 연결해 주세요." | waiting |
| `stale` (409) | "That question already changed." | "이미 변경된 요청입니다." | speaking |
| `unreachable` | "Ferryx is not reachable right now." | "지금은 Ferryx에 연결할 수 없습니다." | waiting |
| Microphone / speech denied | "Microphone access is off. Turn it on in Settings to answer from the car." | "마이크 권한이 꺼져 있습니다. 설정에서 마이크 권한을 켜 주세요." | waiting |
| Invalid option index | "That is not one of the options." | "선택지에 없는 항목입니다." | speaking |

Nothing here shows a red error screen: a driver gets one localized sentence and a state, and the
desktop keeps the work.

## What this surface deliberately cannot do

- Type, read code, or scroll a terminal.
- Display reply text or imagery in response to a voice query.
- Choose an option the prompt does not carry, or invent one.
- Approve on silence, on a timeout, or on an ambiguous phrase.
- Answer more than one prompt per utterance.

## Credential & transport seam

The car never owns a login. `CarPlayRustBridge.swift` calls into the Rust `car_bridge` C FFI
(`mobile/src-tauri/src/car_bridge/ffi_ios.rs`), which reads active host/account credentials from
the iOS Keychain (shared securely by the mobile app) and supports **both**:

- **Direct-paired hosts** (`mode: "direct"`): HTTPS/WSS to the host gateway with its device bearer
  token.
- **Account E2EE tunnels** (`mode: "account"`): Noise IK end-to-end encrypted tunnel to the
  connected host via the account relay, including full-duplex Live Voice V2 audio streaming and
  supervisor approvals.

Blocking FFI calls run off the main actor via `Task.detached`, and live audio/event callbacks use
opaque numeric handles backed by a locked registry (`CarPlayLiveCallbackRegistry`) so late
callbacks after stop or disconnect can never dereference a dangling pointer.

## Acceptance

1. macOS unit tests (`grammar_test.swift`) pass for English + Korean grammar, `isStopCommand`,
   localized capping, Rust FFI DTO codecs, all 9 Live Voice server events, and callback registry
   safety.
2. Live Voice V2 (`liveAvailable: true`): full-duplex 16 kHz uplink + 24 kHz downlink works over
   direct and Account E2EE tunnel; `barge_in_ack` cuts playback immediately; pending decisions
   resolve in-conversation; `AVAudioSession` deactivates on stop/disconnect.
3. Fallback (`liveAvailable: false`): risk-ordered pending decisions are read with full commands
   and resolved without silence ever approving; afterward (and when 0 decisions exist) continuous
   free-form supervisor chat loops until stop command, 2 silences, or 10-min inactivity.
4. Phone calls / navigation prompts (`AVAudioSession.interruptionNotification`) pause or stop audio
   cleanly without crashing or wedging CarPlay state.
