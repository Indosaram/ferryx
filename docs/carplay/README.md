# CarPlay surface for Ferryx mobile

Status: **implemented behind `FERRYX_CARPLAY=1`; Live Voice V2 full-duplex + hybrid voice approvals.**

## Why a flag

`com.apple.developer.carplay-voice-based-conversation` is a managed capability. A build whose
entitlements claim it without the grant fails to sign at all, so the CarPlay patch is opt-in.
Without the flag, `ios:init` produces exactly the project it produced before this surface
existed.

## Pieces

| Piece | Path | Role |
| --- | --- | --- |
| Entitlement + scene manifest + delegate source | `mobile/scripts/ios-patches.mjs` (`patchCarPlayProjectYml`, `patchCarPlayFrameworks`, `patchCarPlayInfoPlist`, `patchCarPlayEntitlements`, plus `audio` + `remote-notification` in `patchInfoPlist`) | Applied to the XcodeGen output |
| Scene delegate & conversation controller | `mobile/ios-templates/CarPlay/FerryxCarPlaySceneDelegate.swift`, `CarPlayConversation.swift` | Swift, copied into the generated project |
| Rust FFI transport | `mobile/ios-templates/CarPlay/CarPlayRustBridge.swift` | Calls `ferryx_car_*` (`mobile/src-tauri/src/car_bridge/ffi_ios.rs`) for Keychain credentials, direct hosts, and Account E2EE Noise IK tunnels |
| Full-duplex Live Voice audio engine | `mobile/ios-templates/CarPlay/CarPlayAudioEngine.swift` | `AVAudioEngine` with hardware AEC (`setVoiceProcessingEnabled(true)`), 16 kHz PCM16 uplink, 24 kHz PCM16 playback with bounded queue and instant barge-in cutoff |
| Turn-based speech fallback & grammar | `mobile/ios-templates/CarPlay/SystemCarPlayVoice.swift`, `UtteranceGrammar.swift`, `CarPlayChat.swift` | On-device `SFSpeechRecognizer` (1.5 s end-of-speech auto-finalization, max 12 s) + `AVSpeechSynthesizer` with English & Korean grammar/localization |
| Scene-configuration hook | `mobile/ios-templates/CarPlay/FerryxCarPlaySceneHook.m` | Keeps tao from replacing the CarPlay delegate (see below) |
| Wiring | `mobile/scripts/init-ios.mjs` | Runs the CarPlay patches only when `FERRYX_CARPLAY=1` |
| Request text | `docs/carplay/ENTITLEMENT_REQUEST.md` | What to send Apple |

The scene delegate is Swift rather than objc2 because there are no Rust bindings for the CarPlay
framework, and the surface is small enough that adding them would cost more than it saves.

## Why the ObjC hook exists

`tao` 0.37.1 answers `application:configurationForConnectingSceneSession:options:` itself and
calls `config.setDelegateClass(TaoSceneDelegate::class())` on whatever configuration comes back
(`platform_impl/ios/view.rs:626-647`). Its own comment says the `None` name should pick the app
configuration for the role — but it then overwrites the delegate, so the CarPlay scene declared in
Info.plist would connect to a delegate with no CarPlay code in it. Nothing in tauri 2.12.4 or tao
0.37.2 fixes this, and tauri offers no app-delegate hook to override it.

`FerryxCarPlaySceneHook.m` swizzles that one method after launch: for
`CPTemplateApplicationSceneSessionRoleApplication` it returns `session.configuration`, which UIKit
has already filled from the Info.plist entry, and for every other role it calls the original
implementation. A configuration built with a `nil` name matches no `UISceneConfigurationName`
and carries no delegate class, so the first version of the hook always fell through to tao and
the car scene connected to `TaoSceneDelegate`. It names no class, so a
product rename cannot break it. Remove the hook if a future tao stops overwriting the delegate.

## What the surface does

Voice only, in Apple's templates. The constraints are not stylistic:

- **No text or imagery in response to a query.** A spoken answer, plus Apple's own voice
  control indicator.
- **Three templates deep, maximum** including the root. Exceeding it throws at runtime.
- **No wake word, no vehicle control, no iPhone control, no navigation.**

CarPlay requires a root template at connect and accepts `CPVoiceControlTemplate` only as a
modal (`presentTemplate`). The root is a `CPListTemplate` ("Ferryx") whose primary row restarts
the voice session ("Talk to Supervisor" / "수퍼바이저와 대화하기", with connected host label and
pending count in the subtitle), and `CPVoiceControlTemplate` is presented over it while voice is
active.

On connect (or restart tap), the controller queries `ferryx_car_status()`:

1. **Primary path — Live Voice V2 (`liveAvailable == true`)**: starts `CarPlayAudioEngine` and
   `ferryx_car_live_start(...)`. Microphone audio is resampled to 16 kHz mono signed PCM16 LE
   (~40 ms chunks) with hardware echo cancellation and streamed to the host over direct HTTPS/WSS
   or the Account E2EE Noise IK tunnel; 24 kHz PCM16 assistant audio plays through
   `AVAudioPlayerNode` with instant playback cut on `barge_in_ack`. Pending approval prompts are
   injected into the Live Voice session context on the host, so voice approvals and free-form
   supervisor conversation happen seamlessly in one continuous session.
2. **Fallback path (`liveAvailable == false`)**: resolves pending decisions by voice first
   (ordered by risk, reading the full command, never approving on silence), and then — including
   when there are zero pending decisions — enters a continuous free-form supervisor conversation
   loop (`listen → ferryx_car_send_turn → speak → listen`) until the driver says a stop word,
   two consecutive silences occur, or the 10-minute inactivity deadline elapses.

## Credentials & transport

CarPlay no longer depends on a plaintext file or direct-only hosts. `CarPlayRustBridge.swift`
bridges directly into the shared mobile Rust `car_bridge` (`ferryx_car_*` C ABI), which loads
credentials from the iOS Keychain and transparently routes requests over either a direct-paired
host connection or an Account E2EE Noise IK tunnel.

`patchInfoPlist` ensures `UIBackgroundModes` contains both `remote-notification` and `audio` so
full-duplex CarPlay audio stays alive when the iPhone screen locks.

## Design decisions worth keeping

- **The queue is ordered by risk, not by arrival.** `permission` before `approval` before
  `question`, because a permission prompt is the one that blocks work and carries a command.
- **The spoken prompt names the command and its target.** "Run `rm -rf` on `/tmp/build`" is
  answerable; "approve this command?" is not, and a driver cannot scroll back to check.
- **Answers are a closed bilingual vocabulary (English + Korean) plus free-form.** Literal
  option labels beat control words ("repeat"/"다시", "skip"/"건너뛰기", "stop"/"그만"), which beat
  approval/denial families ("approve"/"승인", "reject"/"거절"); anything else goes to the
  supervisor as a spoken turn.
- **Silence is not consent.** No timeout approves anything.
- **The phone app is untouched.** CarPlay is a second scene in the same bundle; the WKWebView
  surface does not run in the car.

## Verification

- macOS Swift unit tests (grammar, Korean + English localization, chat helpers, and Rust FFI DTO /
  Live Voice event codecs):
  ```sh
  (cd mobile/ios-templates/CarPlay && swiftc UtteranceGrammar.swift CarPlayChat.swift CarPlayRustBridge.swift tests/grammar_test.swift -o /tmp/carplay-tests && /tmp/carplay-tests)
  ```
- `bun run --cwd mobile test` covers every patch transform, including the flag being off.
- CarPlay Simulator (Additional Tools for Xcode) exercises the scene with the development
  entitlement.

## Grant and profile state (2026-11-28)

Apple assigned the CarPlay Voice Based Conversation entitlement to team `5DUM8WPB4C`, and the
capability is enabled on the `com.ferryx.mobile` App ID (`7V22QM352Q`). Enabling it invalidated
all three existing profiles, so a new App Store distribution profile
(`Ferryx Mobile AppStore Distribution Profile 2026-11-28`, id `93TQ4BKY42`) was generated and
verified to carry `com.apple.developer.carplay-voice-based-conversation = true` alongside
`aps-environment = production` and `beta-reports-active`.

Turning the capability on is not enough on its own: the portal only persists it after the
`Modify App Capabilities` confirmation dialog, and it invalidates every profile for the App ID,
so the distribution profile has to be regenerated before the next archive.

## tao scene-delegate override

`tao 0.37.1` answers every scene-configuration request itself and overwrites the delegate class
with `TaoSceneDelegate` (`platform_impl/ios/view.rs:626-647`), which silently replaces the
CarPlay delegate declared in `Info.plist`. `FerryxCarPlaySceneHook.m` re-answers only the
`CPTemplateApplicationSceneSessionRoleApplication` request and lets every other role fall
through, so the fix survives a product rename because UIKit already parsed the plist.

## What still blocks shipping

1. An App Store Connect app record and a TestFlight build carrying the entitlement.

The grant and the profile are in place; what remains is the release channel, not the code.
