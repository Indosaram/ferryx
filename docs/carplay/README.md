# CarPlay surface for Ferryx mobile

Status: **implemented behind `FERRYX_CARPLAY=1`; blocked on Apple's entitlement grant.**

## Why a flag

`com.apple.developer.carplay-voice-based-conversation` is a managed capability. A build whose
entitlements claim it without the grant fails to sign at all, so the CarPlay patch is opt-in.
Without the flag, `ios:init` produces exactly the project it produced before this surface
existed.

## Pieces

| Piece | Path | Role |
| --- | --- | --- |
| Entitlement + scene manifest + delegate source | `mobile/scripts/ios-patches.mjs` (`patchCarPlayProjectYml`, `patchCarPlayInfoPlist`, `patchCarPlayEntitlements`) | Applied to the XcodeGen output |
| Scene delegate | `mobile/ios-templates/CarPlay/` | Swift, copied into the generated project |
| Scene-configuration hook | `mobile/ios-templates/CarPlay/FerryxCarPlaySceneHook.m` | Keeps tao from replacing the CarPlay delegate (see below) |
| Wiring | `mobile/scripts/init-ios.mjs` | Runs the patches only when `FERRYX_CARPLAY=1` |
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

So the CarPlay screen is: launch → speak the highest-risk pending decision → listen → resolve it
→ next. CarPlay requires a root template at connect and accepts `CPVoiceControlTemplate` only as a
modal (`presentTemplate`), so the root is a one-row `CPListTemplate` that restarts the
conversation, and the voice control template is presented over it while voice is active.

An unanswered decision returns to the desktop after ten minutes, matching the expiry the desktop
supervisor already enforces, so a driver who ignores the car cannot leave an agent blocked.

## Design decisions worth keeping

- **The queue is ordered by risk, not by arrival.** `permission` before `approval` before
  `question`, because a permission prompt is the one that blocks work and carries a command.
- **The spoken prompt names the command and its target.** "Run `rm -rf` on `/tmp/build`" is
  answerable; "approve this command?" is not, and a driver cannot scroll back to check.
- **Answers are a closed vocabulary plus free-form.** "Approve", "reject", "skip", "repeat",
  "stop" are matched first; anything else is passed through to the agent as a spoken
  instruction. Closed words keep the common case to one utterance.
- **Silence is not consent.** No timeout approves anything.
- **The phone app is untouched.** CarPlay is a second scene in the same bundle; the WKWebView
  surface does not run in the car.

## Verification

- `bun run --cwd mobile test` covers every patch transform, including the flag being off.
- CarPlay Simulator (Additional Tools for Xcode) is the only way to exercise the scene before a
  grant; it needs the development entitlement, so it runs after the first Apple approval.
- Before that, the Swift compiles against the iOS 26.4 SDK behind `@available`, and the scene is
  simply never instantiated on older systems.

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
