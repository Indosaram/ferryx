# Ferryx mobile (Android + iOS)

A separate Tauri v2 shell embeds the existing RemoteApp bundle. It does not run
PTYs, the desktop daemon, native GPU terminals, or desktop filesystem commands.
Terminal and agent features control sessions on a Ferryx desktop through a relay
or direct connection. Mail is standalone: the phone runs its own mail engine
(`src-tauri/src/mail/`) and needs no computer. Data flows and store disclosures:
[docs/mail](../docs/mail/README.md).
Production network access is HTTPS/WSS only; remote insecure LAN HTTP hosts are
intentionally not supported yet. The only cleartext traffic permitted is local
loopback `127.0.0.1` for the companion's own dev-server preview proxy
(`src-tauri/src/preview_proxy.rs`), which tunnels over an authenticated Noise IK
stream (`android-templates/network_security_config.xml`,
`ios-templates/Info-local-networking.plist`). On Android a CA the user installed is
trusted for their own mail servers, but not for Ferryx accounts and relays
(`ferryx.dev`) or the Google and Microsoft sign-in and API hosts.

## Native capabilities

- **Opener & base permissions**: `tauri-plugin-opener` (`=2.7.2`, requires tauri
  `^2.12`), scoped in `src-tauri/capabilities/mobile.json` to `opener:allow-open-url`
  for `https://*` and `mailto:*` (privacy policy, support mail), plus `core:default`.
- **Rust modules (`src-tauri/src/`)**:
  - `src-tauri/src/apns.rs` — APNs registration at launch, push permission requests,
    push-seal key provisioning, pending notification deep-link URLs, and iOS
    screen-capture state.
  - `src-tauri/src/android_notify.rs` — Android notification tap deep-link handoff
    into the Tauri webview.
  - `src-tauri/src/push_seal.rs` — Sealed-push key management and payload
    cryptography shared with mobile notification handlers.
  - `src-tauri/src/biometric/` (`mod.rs`, `ios.rs`, `android.rs`, `unsupported.rs`)
    — Biometric-gated secret store that unlocks and seals saved secrets entirely in
    Rust (X25519 + HKDF-SHA256 + XChaCha20-Poly1305) and returns only the sealed
    envelope to the webview.
  - `src-tauri/src/haptics.rs` — Native haptic feedback triggers (`trigger_haptic`)
    for iOS and Android.
  - `src-tauri/src/carplay_credentials.rs` — Stores and clears credentials for the
    optional CarPlay extension.
  - `src-tauri/src/attach_bridge.rs` — Native Noise IK direct-route attach probe
    and machine attach key pinning via `crates/ferryx-attach-core`.
  - `src-tauri/src/preview_proxy.rs` — Companion-only loopback `127.0.0.1:0`
    dev-server preview proxy tunnelled over authenticated Noise IK streams.
  - `src-tauri/src/share.rs` — `share_text_file` supervisor transcript export route
    (the shell has no browser download handler). On iOS it stages text as a file and
    opens the share sheet (Files, AirDrop, Mail); on Android it opens the system
    save dialog (`ACTION_CREATE_DOCUMENT`, via
    `android-templates/TranscriptExportBridge.kt`) and writes where the user chose.
    A dismissed sheet or cancelled dialog reports that nothing was saved.
- **iOS extensions (`ios-templates/`)**:
  - `ios-templates/extensions/activity/AgentActivityAttributes.swift` and
    `ios-templates/extensions/activity/AnswerIntent.swift` — Live Activities and
    interactive prompt-answer App Intent.
  - `ios-templates/extensions/notify/NotificationService.swift` — Notification
    Service Extension for decrypting incoming sealed push notifications.
  - `ios-templates/extensions/shared/SealedPush.swift` — Shared sealed-push
    decryption and decoding helper used across iOS extensions.
  - `ios-templates/extensions/share/ShareViewController.swift` — iOS Share
    Extension for sending shared text/files into Ferryx.
  - `ios-templates/CarPlay/` — Optional CarPlay voice-conversation templates,
    wired only when `FERRYX_CARPLAY=1` is set during `ios:init`.
- **Android native bridges (`android-templates/`)**:
  - `android-templates/FerryxMessagingService.kt` — Firebase Cloud Messaging
    service for receiving push notifications.
  - `android-templates/PushPayloadDecoder.kt` — Sealed push payload decryption and
    decoding on Android.
  - `android-templates/LiveUpdateManager.kt` — Ongoing live-update notifications
    for active agent runs.
  - `android-templates/HapticsBridge.kt` — Native haptic feedback bridge invoked
    from Rust.
  - `android-templates/BiometricSecretBridge.kt` — Android Keystore and
    BiometricPrompt secret storage/unlock bridge.
  - `android-templates/NotificationTapBridge.kt` — Captures notification tap
    deep-link intents for the webview.
  - `android-templates/ShareReceiveActivity.kt` and
    `android-templates/ReceivedShareStore.kt` — Share-target activity and staging
    store for incoming shared content.
  - `android-templates/TranscriptExportBridge.kt` — System
    `ACTION_CREATE_DOCUMENT` save dialog for transcript export.
  - `android-templates/network_security_config.xml` — Release network security
    policy disabling cleartext traffic everywhere except loopback `127.0.0.1` for
    `preview_proxy.rs`, and user-installed CAs for the hosts it lists.

## Identity and versioning

| Field | Value |
| --- | --- |
| Bundle / application id | `com.ferryx.mobile` (permanent once published) |
| Display name | `Ferryx` (`productName`) |
| Store version | `1.4.0` (semver; `versionName` / `CFBundleShortVersionString`) |
| Android `versionCode` | `FERRYX_ANDROID_VERSION_CODE`, else Tauri's value derived from the version (1.4.0 -> 1004000) |
| iOS build number | `--build-number <n>` on `ios:build` |

Desktop releases use calendar versions (`2026.1024.1`); the stores get plain
semver, and the current store package version is `1.4.0`. Every upload must raise
the versionCode / build number, even when the version string is unchanged.

## Prerequisites

Install Bun 1.4+, Rust (>= 1.93; `rust-toolchain.toml` pins the version rustup installs), and the [Tauri prerequisites](https://v2.tauri.app/start/prerequisites/).
From the repository root run `bun install` and `bun install --cwd ui`. Mobile uses
the root Tauri CLI (`@tauri-apps/cli`), run on Bun via `scripts/tauri.mjs`.

Android: JDK 17, SDK platform 36, Build Tools 35+, and **NDK 28.2.13676358**:

```sh
export JAVA_HOME="$(/usr/libexec/java_home -v 17)"   # or /opt/homebrew/opt/openjdk@17
export ANDROID_HOME="$HOME/Library/Android/sdk"
export NDK_HOME="$ANDROID_HOME/ndk/28.2.13676358"
```

iOS: Xcode with iOS Rust targets (`rustup target add aarch64-apple-ios aarch64-apple-ios-sim`),
XcodeGen and CocoaPods as required by Tauri, and the owner's Apple Developer team.

## Generated native projects

`src-tauri/gen/` is gitignored. Every native setting is applied by the init
scripts, never by hand. Rerun them after deleting `gen/`; never run raw
`tauri android init` / `tauri ios init`.

`bun run android:init` (`scripts/init-android.mjs`, transforms in `android-patches.mjs`):

- compileSdk / targetSdk **36**, `ndkVersion = "28.2.13676358"` (r28 links with 16 KB ELF alignment).
- AGP **8.13.2** + Gradle **8.14.3**. AGP 8.11+ supports API 36 and needs Gradle >= 8.13
  ([AGP 8.11 release notes](https://developer.android.com/build/releases/agp-8-11-0-release-notes));
  8.13.2 is the newest 8.x on Google Maven, and Gradle 8.14.3 is the wrapper that
  tauri-cli 2.11.4 itself generates.
- Release signing from `keystore.properties` (see below); without it Gradle logs
  a `WARNING: Ferryx release signing disabled` line and release outputs are unsigned.
- `versionCode` from `FERRYX_ANDROID_VERSION_CODE`.
- Window/splash/system bar background `#0a0a0a`, edge-to-edge `MainActivity` with keyboard padding;
  it registers the transcript export save dialog
  (`TranscriptExportBridge.kt`, copied with its R8 keep rule).
- Committed launcher icons (`src-tauri/icons/android`, incl. adaptive icon on `#0a0a0a`) copied into `res/`.

`bun run ios:init` (`scripts/init-ios.mjs`, transforms in `ios-patches.mjs`) runs
`tauri ios init --ci` only when `gen/apple` is missing (project generation, no compile), then:

- `TARGETED_DEVICE_FAMILY = 1` (iPhone only), `DEVELOPMENT_TEAM` from `APPLE_DEVELOPMENT_TEAM`.
- `ITSAppUsesNonExemptEncryption = false` (only OS-provided HTTPS/WSS).
- Copies `ios-templates/PrivacyInfo.xcprivacy` (no tracking; email address, device ID and
  other data (fast-alert credentials) collected, linked, for app functionality; UserDefaults
  reasons `CA92.1` and `1C8F.1` (App Group), file timestamp `C617.1`) and bundles it.
- LaunchScreen background `#0a0a0a`; committed alpha-free AppIcon set copied into `Assets.xcassets`.
- Regenerates the Xcode project with `xcodegen`.

With `FERRYX_CARPLAY=1` the same script also copies `ios-templates/CarPlay/` into the generated
project and applies the CarPlay transforms (scene directory, `CarPlay.framework`,
`CPTemplateApplicationSceneSessionRoleApplication` in Info.plist, and the
`com.apple.developer.carplay-voice-based-conversation` entitlement). The flag exists because that
entitlement is a managed capability: claiming it without Apple's grant makes signing fail, so a
default init must not touch it. Design and limits: `docs/carplay/`.

`bun run --cwd mobile test` checks every transform against the tauri-cli 2.11.4
templates in `scripts/fixtures/`.

## Icons

```sh
cd mobile && bun run icons
```

Runs `tauri icon icons.json` (source `ui/public/ferryx-icon.png`, background
`#0a0a0a`), then flattens the iOS set with ImageMagick and checks that
`AppIcon-512@2x.png` (the 1024 marketing icon) has no alpha. App Store Connect
rejects marketing icons that have an alpha channel. The output is committed.

## Android back navigation

Android 13+ (predictive back, default at targetSdk 36) is handled by Tauri's
`AppPlugin` `OnBackPressedCallback`: it calls `WebView.goBack()` while history
exists, otherwise it finishes the activity. The UI must `history.pushState` for
in-app screens (session view, settings, dialogs) so Back pops a screen instead of
closing the app.

## Development

```sh
cd mobile
bun run android:init
bun run android:dev        # or: bun run ios:init && bun run ios:dev
```

Frontend-only validation: `bun run --cwd ui build:mobile`.

## Release build (owner machine only)

Releases are local-only, the same as desktop (see
[LOCAL_RELEASE_RUNBOOK](../docs/releases/LOCAL_RELEASE_RUNBOOK.md#mobile-androidios)).
No hosted workflow builds, signs, or uploads mobile binaries.

### Android upload key (once)

```sh
keytool -genkeypair -v -keystore ~/secure/ferryx-upload.jks -alias ferryx-upload \
  -keyalg RSA -keysize 4096 -validity 10000
```

Use Play App Signing: this is the *upload* key, so Google holds the app signing key.
Back up the `.jks` and its passwords offline; never commit them (`*.jks` and
`keystore.properties` are gitignored). Create `mobile/keystore.properties`, or
put it elsewhere and set `FERRYX_ANDROID_KEYSTORE_PROPERTIES=/path/keystore.properties`:

```properties
storeFile=/Users/<you>/secure/ferryx-upload.jks
storePassword=...
keyAlias=ferryx-upload
keyPassword=...
```

A relative `storeFile` resolves against the directory containing `keystore.properties`.

### Mail settings

Export these before a release build; they are compiled into the app. A build without them
succeeds, but `scripts/tauri.mjs` prints a `WARNING:` line for each missing one before and after
the build, and the feature it names is off.

| Variable | Platform | Value | Without it |
| --- | --- | --- | --- |
| `FERRYX_GOOGLE_IOS_CLIENT_ID` | iOS | Google OAuth client of type iOS for `com.ferryx.mobile` (`...apps.googleusercontent.com`) | No Gmail sign-in |
| `FERRYX_MICROSOFT_ANDROID_SIGNATURE_HASH` | Android | Base64 SHA-1 of the certificate that signs the installed app (Google's app signing key under Play App Signing, not the upload key), as in the Entra app's Android redirect URI | No Microsoft sign-in |
| `FERRYX_GOOGLE_SERVER_CLIENT_ID` | Android | Google OAuth client of type Web application | No instant Gmail alerts |
| `FERRYX_MAIL_GMAIL_TOPIC` | both | `projects/<project>/topics/<topic>` that Gmail publishes to ([account service](../docs/account-service.md)) | No instant Gmail alerts |

### Android AAB

```sh
cd mobile
export FERRYX_ANDROID_VERSION_CODE=1004000   # must increase on every upload
bun run android:init                          # only after gen/ was removed
bun run android:build -- --aab --target aarch64 --target armv7 --target x86_64
AAB=src-tauri/gen/android/app/build/outputs/bundle/universalRelease/app-universal-release.aab
jarsigner -verify "$AAB"                       # must report "jar verified"
# 16 KB page alignment of the native libraries:
bundletool build-apks --bundle "$AAB" --output /tmp/ferryx.apks --mode universal
unzip -o /tmp/ferryx.apks universal.apk -d /tmp/ferryx-apk
"$ANDROID_HOME/build-tools/36.0.0/zipalign" -c -P 16 -v 4 /tmp/ferryx-apk/universal.apk
```

`zipalign -c -P 16` must end in `Verification successful`.

### iOS archive / export

```sh
cd mobile
export APPLE_DEVELOPMENT_TEAM=XXXXXXXXXX
bun run ios:init
bun run ios:build -- --export-method app-store-connect --build-number 1
# IPA: src-tauri/gen/apple/build/arm64/Ferryx.ipa
xcrun altool --validate-app -f src-tauri/gen/apple/build/arm64/Ferryx.ipa -t ios --apiKey <KEY> --apiIssuer <ISSUER>
```

Upload with Transporter or `xcrun altool --upload-app`. Use
`--export-method release-testing` for TestFlight-only builds.

### Owner-only steps checklist

- [ ] Create and back up the Android upload keystore; enroll in Play App Signing.
- [ ] Play Console: app `com.ferryx.mobile`, name "Ferryx", store listing (short/full
      description, 512px icon, 1024x500 feature graphic, phone screenshots), category, contact email.
- [ ] Play privacy policy URL `https://ferryx.dev/privacy/`; Data safety form as in
      [store-disclosures](../docs/mail/store-disclosures.md); no tracking/ads.
- [ ] Content rating questionnaire, target audience (not children), ads = none, app access
      instructions with a demo account and relay URL.
- [ ] Closed testing track with >= 12 testers for 14 days (new personal accounts) before production.
- [ ] App Store Connect: app record for bundle id `com.ferryx.mobile`, name "Ferryx",
      privacy policy URL, App Privacy answers matching `PrivacyInfo.xcprivacy`
      and [store-disclosures](../docs/mail/store-disclosures.md), age rating,
      export compliance (exempt, matches `ITSAppUsesNonExemptEncryption=false`).
- [ ] App Review notes: explain that Ferryx Mail works on its own (provide a test mailbox) and
      that terminal features connect to Ferryx on a computer (provide a demo account plus an
      always-on demo desktop/relay); mention in-app account deletion.
- [ ] TestFlight internal test, then submit for review.

## QA status

- Shell configured for store release (SDK 36, signing, icons, privacy manifest);
  config transforms are covered by `bun run --cwd mobile test`.
- 2026-10-19 baseline: an Android ARM64 debug APK built and the remote UI suite passed
  (1,221 tests). No signed release AAB/IPA has been produced since this change, and no
  real-device, emulator, keyboard/IME, background/resume, or iOS/Xcode QA has been done.
