# Native files, settings and background jobs

Every file in mobile/ (NF), every Android and iOS manifest, entitlement, permission and build setting (ME), and every background job (BG). Lines are those of commit 6f9001e6a.

| ID | Screen | Behavior | Source | Platform | Reachability |
|---|---|---|---|---|---|
| NF-001 | Native file | Selects iOS for the box command line tool | mobile/.box.toml:1 | iOS+Android | unmounted (gate mobile/src-tauri/tauri.conf.json:10) |
| NF-002 | Native file | Ignores box job results | mobile/.gitignore:1 | iOS+Android | unmounted (gate mobile/src-tauri/tauri.conf.json:10) |
| NF-003 | Native file | Repository notes on building with box | mobile/CLAUDE.md:1 | iOS+Android | unmounted (gate mobile/src-tauri/tauri.conf.json:10) |
| NF-004 | Native file | Repository documentation of the Tauri phone app | mobile/README.md:1 | iOS+Android | unmounted (gate mobile/src-tauri/tauri.conf.json:10) |
| NF-005 | Native file | Android stores each secret as a Keystore-encrypted blob that opens only after a strong biometric prompt, and refuses with a typed code | mobile/android-templates/BiometricSecretBridge.kt:1 | Android | reachable |
| NF-006 | Native file | FCM push receiver for Ferryx Android | mobile/android-templates/FerryxMessagingService.kt:1 | Android | reachable |
| NF-007 | Native file | Native Android haptic feedback bridge invoked from Rust (`mobile/src-tauri/src/haptics.rs`) | mobile/android-templates/HapticsBridge.kt:1 | Android | reachable |
| NF-008 | Native file | Pure-JVM state machine for Ferryx Android 16 Live Updates / ongoing session notifications | mobile/android-templates/LiveUpdateManager.kt:1 | Android | unmounted |
| NF-009 | Native file | Hands a cached mail attachment to Android, called over JNI from `mobile/src-tauri/src/mail/attachments.rs` | mobile/android-templates/MailAttachmentBridge.kt:1 | Android | reachable |
| NF-010 | Native file | Mail sign-in, called over JNI from `mobile/src-tauri/src/mail/oauth_android.rs` | mobile/android-templates/MailAuthBridge.kt:1 | Android | reachable |
| NF-011 | Native file | Receives the Microsoft redirect (`msauth://com.ferryx.mobile/<signature hash>`) from the system browser, leaves it in no-backup storage and brings the app forward | mobile/android-templates/MailAuthRedirectActivity.kt:1 | Android | reachable |
| NF-012 | Native file | Android wraps the mail store key and mail secrets with a non-exportable Keystore key in no-backup storage; a blob that cannot be unwrapped is reported, not replaced | mobile/android-templates/MailKeystoreBridge.kt:1 | Android | reachable |
| NF-013 | Native file | Local mail notifications, called by `mobile/src-tauri/src/mail/notices_android.rs` | mobile/android-templates/MailNoticeBridge.kt:1 | Android | reachable |
| NF-014 | Native file | The 15-minute mail sync, installed with or without Firebase | mobile/android-templates/MailPeriodicWork.kt:1 | Android | reachable |
| NF-015 | Native file | The decisions of the Android mail alert path, free of Android classes so they are tested on the JVM | mobile/android-templates/MailPolicy.kt:1 | Android | reachable |
| NF-016 | Native file | The sync behind one mail signal, as unique expedited work so it survives the process | mobile/android-templates/MailSyncWork.kt:1 | Android | reachable |
| NF-017 | Native file | Forwards a tapped Ferryx notification's deep link to Rust (`mobile/src-tauri/src/android_notify.rs`) | mobile/android-templates/NotificationTapBridge.kt:1 | Android | reachable |
| NF-018 | Native file | The one way from Android into the native push hooks (`mobile/src-tauri/src/push/android.rs`), also in a process started without the activity, plus the notification permission prompt | mobile/android-templates/PushBridge.kt:1 | Android | reachable |
| NF-019 | Native file | Pure-JVM mirror of `src-tauri/src/remote/push_seal.rs` | mobile/android-templates/PushPayloadDecoder.kt:1 | Android | reachable |
| NF-020 | Native file | Tells a relay mail signal from an agent push | mobile/android-templates/PushRouting.kt:1 | Android | reachable |
| NF-021 | Native file | Pure-JVM store for inbound Android share payloads (`ACTION_SEND` / `ACTION_SEND_MULTIPLE`) | mobile/android-templates/ReceivedShareStore.kt:1 | Android | reachable |
| NF-022 | Native file | Handles inbound `ACTION_SEND` and `ACTION_SEND_MULTIPLE` intents, persists sanitized payloads (and `mailto:` links) into the app-private share inbox via [ReceivedShareStore], prunes expired shares (skipping the active share UUID), and forwards a `ferryx://share?id=<uuid>` deep link to [MainActivity] | mobile/android-templates/ShareReceiveActivity.kt:1 | Android | reachable |
| NF-023 | Native file | Android transcript export, called over JNI from `mobile/src-tauri/src/share.rs` | mobile/android-templates/TranscriptExportBridge.kt:1 | Android | reachable |
| NF-024 | Native file | Full-duplex PCM audio engine for Ferryx Live Voice V2 over Android / car Bluetooth | mobile/android-templates/auto/AndroidLiveVoiceAudioEngine.kt:1 | Android Auto | reachable |
| NF-025 | Native file | Routes live voice call audio over car Bluetooth HFP/SCO or headset communication paths | mobile/android-templates/auto/AndroidLiveVoiceAudioRouter.kt:1 | Android Auto | reachable |
| NF-026 | Native file | Handles Android Auto inline voice replies (`RemoteInput`) and mark-as-read actions from Ferryx supervisor & decision [NotificationCompat.MessagingStyle] notifications | mobile/android-templates/auto/AutoReplyReceiver.kt:1 | Android Auto | reachable |
| NF-027 | Native file | Pure-JVM models, JSON codec, Korean + English utterance resolver, and Android Auto conversation policy shared by [CarRustBridge], [SupervisorConversationScreen], [AutoReplyReceiver], and [LiveVoiceForegroundService] | mobile/android-templates/auto/CarAutoLogic.kt:1 | Android Auto | reachable |
| NF-028 | Native file | Android Keystore AES-256-GCM store for Android Auto credentials and device tokens, invoked over JNI by `mobile/src-tauri/src/car_bridge/jni_android.rs` | mobile/android-templates/auto/CarCredentialsStore.kt:1 | Android Auto | reachable |
| NF-029 | Native file | Callback interface invoked from Rust (`mobile/src-tauri/src/car_bridge/jni_android.rs`) while a live voice session is active | mobile/android-templates/auto/CarRustBridge.kt:1 | Android Auto | reachable |
| NF-030 | Native file | Android Auto entry point for Ferryx supervisor messaging and decision approvals | mobile/android-templates/auto/FerryxCarAppService.kt:1 | Android Auto | reachable |
| NF-031 | Native file | Foreground microphone service (`foregroundServiceType="microphone"`) that owns an active Ferryx Live Voice V2 session (`CarRustBridge.nativeLiveStart` + [AndroidLiveVoiceAudioEngine] + [AndroidLiveVoiceAudioRouter]) | mobile/android-templates/auto/LiveVoiceForegroundService.kt:1 | Android Auto | reachable |
| NF-032 | Native file | Primary Android Auto messaging screen for Ferryx | mobile/android-templates/auto/SupervisorConversationScreen.kt:1 | Android Auto | reachable |
| NF-033 | Native file | Declares the messaging (template and notification) capabilities to Android Auto | mobile/android-templates/auto/automotive_app_desc.xml:1 | Android Auto | reachable |
| NF-034 | Native file | Android allows cleartext only to 127.0.0.1, trusts user CAs for mail servers, and only system CAs for Ferryx, Google and Microsoft hosts | mobile/android-templates/network_security_config.xml:1 | Android | reachable |
| NF-035 | Native file | Android strings of mail alerts posted without the app running | mobile/android-templates/res/values/mail_strings.xml:1 | Android | reachable |
| NF-036 | Native file | JVM test of the Android Auto conversation policy and spoken replies | mobile/android-templates/tests/CarAutoTest.kt:1 | Android Auto | build-only |
| NF-037 | Native file | JVM test of the Android ongoing status state machine | mobile/android-templates/tests/LiveUpdateStateTest.kt:1 | Android | build-only |
| NF-038 | Native file | JVM test of the Android mail alert decisions | mobile/android-templates/tests/MailPolicyTest.kt:1 | Android | build-only |
| NF-039 | Native file | JVM test of sealed push decryption and replay rejection | mobile/android-templates/tests/PushPayloadTest.kt:1 | Android | build-only |
| NF-040 | Native file | JVM test that tells mail signals from agent pushes with the shared fixtures | mobile/android-templates/tests/PushRoutingTest.kt:1 | Android | build-only |
| NF-041 | Native file | JVM test of share file naming and expiry | mobile/android-templates/tests/ReceivedShareTest.kt:1 | Android | build-only |
| NF-042 | Native file | Icon source image and background color | mobile/icons.json:1 | iOS+Android | build-only |
| NF-043 | Native file | Full-duplex CarPlay audio: records 16 kHz speech with echo cancellation, plays replies, and releases the audio session on stop | mobile/ios-templates/CarPlay/CarPlayAudioEngine.swift:1 | iOS CarPlay | reachable |
| NF-044 | Native file | Turns a supervisor chat answer into what CarPlay speaks | mobile/ios-templates/CarPlay/CarPlayChat.swift:1 | iOS CarPlay | reachable |
| NF-045 | Native file | Runs the CarPlay conversation: live voice, turn-based fallback, spoken decisions and error states | mobile/ios-templates/CarPlay/CarPlayConversation.swift:1 | iOS CarPlay | reachable |
| NF-046 | Native file | Reads supervisor status and pending decisions for CarPlay and sends the answers | mobile/ios-templates/CarPlay/CarPlayPanel.swift:1 | iOS CarPlay | reachable |
| NF-047 | Native file | Calls the Rust car core from Swift and reports how the phone is connected to the supervisor host | mobile/ios-templates/CarPlay/CarPlayRustBridge.swift:1 | iOS CarPlay | reachable |
| NF-048 | Native file | The CarPlay scene for Ferryx | mobile/ios-templates/CarPlay/FerryxCarPlaySceneDelegate.swift:1 | iOS CarPlay | reachable |
| NF-049 | Native file | tao 0.37.1 answers every scene-configuration request itself and overwrites the delegate class with its own `TaoSceneDelegate` (`configuration_for_connecting_scene_session` in `platform_impl/ios/view.rs`) | mobile/ios-templates/CarPlay/FerryxCarPlaySceneHook.m:1 | iOS CarPlay | reachable |
| NF-050 | Native file | Recognizes and speaks with the iOS system voice when live voice is unavailable | mobile/ios-templates/CarPlay/SystemCarPlayVoice.swift:1 | iOS CarPlay | reachable |
| NF-051 | Native file | Locale-aware prompts and CarPlay template labels (Korean for `ko*`, English otherwise) | mobile/ios-templates/CarPlay/UtteranceGrammar.swift:1 | iOS CarPlay | reachable |
| NF-052 | Native file | Swift test of the CarPlay grammar, chat and bridge logic | mobile/ios-templates/CarPlay/tests/grammar_test.swift:1 | iOS CarPlay | build-only |
| NF-053 | Native file | iOS may reach computers on the local network without TLS (NSAllowsLocalNetworking) | mobile/ios-templates/Info-local-networking.plist:1 | iOS | reachable |
| NF-054 | Native file | iOS strings of mail alerts the app posts itself | mobile/ios-templates/MailStrings/en.lproj/Localizable.strings:1 | iOS | reachable |
| NF-055 | Native file | Privacy manifest: no tracking; email address, device id and other data for app functionality; UserDefaults and file timestamp reasons | mobile/ios-templates/PrivacyInfo.xcprivacy:1 | iOS | reachable |
| NF-056 | Native file | Live Activity attributes and layout of a running agent session | mobile/ios-templates/extensions/activity/AgentActivityAttributes.swift:1 | iOS | unmounted |
| NF-057 | Native file | Live Activity Allow and Deny buttons; Allow requires device authentication | mobile/ios-templates/extensions/activity/AnswerIntent.swift:1 | iOS | unmounted |
| NF-058 | Native file | Activity extension shares the App Group and the app Keychain group | mobile/ios-templates/extensions/activity/FerryxActivity.entitlements:1 | iOS | reachable |
| NF-059 | Native file | Declares the Live Activity widget extension com.ferryx.mobile.activity | mobile/ios-templates/extensions/activity/Info.plist:1 | iOS | reachable |
| NF-060 | Native file | Notification extension shares the App Group and the push seal Keychain group | mobile/ios-templates/extensions/notify/FerryxNotify.entitlements:1 | iOS | reachable |
| NF-061 | Native file | Declares the notification service extension com.ferryx.mobile.notify | mobile/ios-templates/extensions/notify/Info.plist:1 | iOS | reachable |
| NF-062 | Native file | Notification extension: unseals pushes, rejects replays, withdraws cleared alerts and shows a generic alert on any failure | mobile/ios-templates/extensions/notify/NotificationService.swift:1 | iOS | reachable |
| NF-063 | Native file | iOS strings of alerts the notification extension shows | mobile/ios-templates/extensions/notify/en.lproj/Localizable.strings:1 | iOS | reachable |
| NF-064 | Native file | Share extension shares the App Group and the app Keychain group | mobile/ios-templates/extensions/share/FerryxShare.entitlements:1 | iOS | reachable |
| NF-065 | Native file | Share sheet entry "Send to Ferryx": up to 10 files, 5 images, text and 5 links | mobile/ios-templates/extensions/share/Info.plist:1 | iOS | reachable |
| NF-066 | Native file | Share extension: stores text, links, images (HEIC as JPEG) and files in the App Group inbox and opens the app | mobile/ios-templates/extensions/share/ShareViewController.swift:1 | iOS | reachable |
| NF-067 | Native file | Notification extension reads the metadata of a mail behind a signal without the Rust engine and applies the alert settings | mobile/ios-templates/extensions/shared/MailAlert.swift:1 | iOS | reachable |
| NF-068 | Native file | Unseals encrypted pushes on iOS and keeps the App Group replay ledger | mobile/ios-templates/extensions/shared/SealedPush.swift:1 | iOS | reachable |
| NF-069 | Native file | Naming and copying rules of the share extension's inbox entry, the same as Android's `ReceivedShareStore`; `src-tauri/src/mail/inbound.rs` reads the entry and applies the limits | mobile/ios-templates/extensions/shared/ShareFiles.swift:1 | iOS | reachable |
| NF-070 | Native file | Swift test of the mail alert decisions in the notification extension | mobile/ios-templates/extensions/tests/mail_alert_test.swift:1 | iOS | build-only |
| NF-071 | Native file | Swift test of sealed push decryption with the shared wire vectors | mobile/ios-templates/extensions/tests/sealed_push_test.swift:1 | iOS | build-only |
| NF-072 | Native file | Swift test of share inbox naming and copying | mobile/ios-templates/extensions/tests/share_files_test.swift:1 | iOS | build-only |
| NF-073 | Native file | List of the Swift and Kotlin tests that must run | mobile/native-test-files.txt:1 | iOS+Android | build-only |
| NF-074 | Native file | Commands that initialize and build the Tauri phone projects | mobile/package.json:1 | iOS+Android | build-only |
| NF-075 | Native file | Scheduled-mail notifications: installs android-templates/MailNoticeBridge.kt beside MainActivity and declares its receiver | mobile/scripts/android-mail-notice.mjs:1 | Android | build-only |
| NF-076 | Native file | Test that the mail notice receiver and its boot permission are declared | mobile/scripts/android-mail-notice.test.mjs:1 | Android | build-only |
| NF-077 | Native file | Applies the Android build, manifest, signing and bridge settings to the generated project | mobile/scripts/android-patches.mjs:1 | Android | build-only |
| NF-078 | Native file | The app size change against the base revision, as a Markdown table | mobile/scripts/app-size-change.mjs:1 | iOS+Android | build-only |
| NF-079 | Native file | Test of the app size report | mobile/scripts/app-size-change.test.mjs:1 | iOS+Android | build-only |
| NF-080 | Native file | Builds the iOS app on a box Mac | mobile/scripts/box-build.sh:1 | iOS | build-only |
| NF-081 | Native file | Builds a development-signed iOS app for a physical iPhone | mobile/scripts/box-device.sh:1 | iOS | build-only |
| NF-082 | Native file | Builds the signed App Store archive and scans it for desktop client secrets | mobile/scripts/box-release.sh:1 | iOS | build-only |
| NF-083 | Native file | Archives an unsigned iOS device build on a box Mac | mobile/scripts/box-unsigned.sh:1 | iOS | build-only |
| NF-084 | Native file | Uploads the signed iOS app to App Store Connect | mobile/scripts/box-upload.sh:1 | iOS | build-only |
| NF-085 | Native file | Fails when a built phone artifact carries a Google desktop client secret | mobile/scripts/check-release-secrets.mjs:1 | iOS+Android | build-only |
| NF-086 | Native file | Test of the release secret scan | mobile/scripts/check-release-secrets.test.mjs:1 | iOS+Android | build-only |
| NF-087 | Native file | Raw Tauri launch screen template used by the patch tests | mobile/scripts/fixtures/LaunchScreen.storyboard:1 | iOS+Android | unmounted (gate mobile/scripts/patches.test.mjs:40) |
| NF-088 | Native file | Raw Tauri Gradle template used by the patch tests | mobile/scripts/fixtures/app.build.gradle.kts:1 | iOS+Android | unmounted (gate mobile/scripts/patches.test.mjs:40) |
| NF-089 | Native file | Raw Tauri XcodeGen template used by the patch tests | mobile/scripts/fixtures/project.yml:1 | iOS+Android | unmounted (gate mobile/scripts/patches.test.mjs:40) |
| NF-090 | Native file | Raw Tauri theme template used by the patch tests | mobile/scripts/fixtures/themes.xml:1 | iOS+Android | unmounted (gate mobile/scripts/patches.test.mjs:40) |
| NF-091 | Native file | Regenerates every committed shell icon from the 1024px source, then flattens the iOS set: App Store Connect rejects an AppIcon (notably the 1024 marketing icon) that carries an alpha channel, even when every pixel is opaque | mobile/scripts/icons.mjs:1 | iOS+Android | build-only |
| NF-092 | Native file | Generates the Android project; FCM is included only with google-services.json, Android Auto unless switched off | mobile/scripts/init-android.mjs:1 | Android | build-only |
| NF-093 | Native file | Generates the iOS project; CarPlay and mail notification filtering are opt-in switches | mobile/scripts/init-ios.mjs:1 | iOS | build-only |
| NF-094 | Native file | Applies the iOS project, Info.plist, entitlement and extension settings to the generated project | mobile/scripts/ios-patches.mjs:1 | iOS | build-only |
| NF-095 | Native file | Test of the mail alert build settings | mobile/scripts/mail-alerts-patches.test.mjs:1 | iOS+Android | build-only |
| NF-096 | Native file | The settings mail sign-in and instant alerts need, compiled into the app (`option_env!`) | mobile/scripts/mail-settings.mjs:1 | iOS+Android | build-only |
| NF-097 | Native file | Test of the missing mail setting warnings | mobile/scripts/mail-settings.test.mjs:1 | iOS+Android | build-only |
| NF-098 | Native file | Compiler settings the vendored OpenSSL and SQLCipher builds need when cross-compiling for a phone | mobile/scripts/native-env.mjs:1 | iOS+Android | build-only |
| NF-099 | Native file | Compiles and runs the Swift or Kotlin template tests listed in mobile/native-test-files.txt, each together with the sources it tests: `bun mobile/scripts/native-tests.mjs swift/kotlin` | mobile/scripts/native-tests.mjs:1 | iOS+Android | build-only |
| NF-100 | Native file | Puts Bun and Cargo on the PATH of the Xcode build phase | mobile/scripts/patch-xcode-script.py:1 | iOS | build-only |
| NF-101 | Native file | Test of every Android and iOS project patch against raw templates | mobile/scripts/patches.test.mjs:1 | iOS+Android | build-only |
| NF-102 | Native file | Runs release builds with the native compiler settings, warns about missing mail settings and fails when a Google client secret is in an artifact | mobile/scripts/tauri.mjs:1 | iOS+Android | build-only |
| NF-103 | Native file | Checks that applying the project patches twice changes nothing and that extensions stay declared | mobile/scripts/verify-patches.mjs:1 | iOS+Android | build-only |
| NF-104 | Native file | Pinned Rust dependencies of the phone app | mobile/src-tauri/Cargo.lock:1 | iOS+Android | build-only |
| NF-105 | Native file | Rust crates and versions the phone app links | mobile/src-tauri/Cargo.toml:1 | iOS+Android | build-only |
| NF-106 | Native file | Tauri build step | mobile/src-tauri/build.rs:1 | iOS+Android | build-only |
| NF-107 | Native file | Web content may scan barcodes and open only https and mailto links; nothing else native is granted | mobile/src-tauri/capabilities/mobile.json:1 | iOS+Android | reachable |
| NF-108 | App icon | Desktop and Windows bundle icon 128x128.png generated with the set | mobile/src-tauri/icons/128x128.png:1 | desktop | desktop-only (gate mobile/scripts/init-ios.mjs:86) |
| NF-109 | App icon | Desktop and Windows bundle icon 128x128@2x.png generated with the set | mobile/src-tauri/icons/128x128@2x.png:1 | desktop | desktop-only (gate mobile/scripts/init-ios.mjs:86) |
| NF-110 | App icon | Desktop and Windows bundle icon 32x32.png generated with the set | mobile/src-tauri/icons/32x32.png:1 | desktop | desktop-only (gate mobile/scripts/init-ios.mjs:86) |
| NF-111 | App icon | Desktop and Windows bundle icon 64x64.png generated with the set | mobile/src-tauri/icons/64x64.png:1 | desktop | desktop-only (gate mobile/scripts/init-ios.mjs:86) |
| NF-112 | App icon | Desktop and Windows bundle icon Square107x107Logo.png generated with the set | mobile/src-tauri/icons/Square107x107Logo.png:1 | desktop | desktop-only (gate mobile/scripts/init-ios.mjs:86) |
| NF-113 | App icon | Desktop and Windows bundle icon Square142x142Logo.png generated with the set | mobile/src-tauri/icons/Square142x142Logo.png:1 | desktop | desktop-only (gate mobile/scripts/init-ios.mjs:86) |
| NF-114 | App icon | Desktop and Windows bundle icon Square150x150Logo.png generated with the set | mobile/src-tauri/icons/Square150x150Logo.png:1 | desktop | desktop-only (gate mobile/scripts/init-ios.mjs:86) |
| NF-115 | App icon | Desktop and Windows bundle icon Square284x284Logo.png generated with the set | mobile/src-tauri/icons/Square284x284Logo.png:1 | desktop | desktop-only (gate mobile/scripts/init-ios.mjs:86) |
| NF-116 | App icon | Desktop and Windows bundle icon Square30x30Logo.png generated with the set | mobile/src-tauri/icons/Square30x30Logo.png:1 | desktop | desktop-only (gate mobile/scripts/init-ios.mjs:86) |
| NF-117 | App icon | Desktop and Windows bundle icon Square310x310Logo.png generated with the set | mobile/src-tauri/icons/Square310x310Logo.png:1 | desktop | desktop-only (gate mobile/scripts/init-ios.mjs:86) |
| NF-118 | App icon | Desktop and Windows bundle icon Square44x44Logo.png generated with the set | mobile/src-tauri/icons/Square44x44Logo.png:1 | desktop | desktop-only (gate mobile/scripts/init-ios.mjs:86) |
| NF-119 | App icon | Desktop and Windows bundle icon Square71x71Logo.png generated with the set | mobile/src-tauri/icons/Square71x71Logo.png:1 | desktop | desktop-only (gate mobile/scripts/init-ios.mjs:86) |
| NF-120 | App icon | Desktop and Windows bundle icon Square89x89Logo.png generated with the set | mobile/src-tauri/icons/Square89x89Logo.png:1 | desktop | desktop-only (gate mobile/scripts/init-ios.mjs:86) |
| NF-121 | App icon | Desktop and Windows bundle icon StoreLogo.png generated with the set | mobile/src-tauri/icons/StoreLogo.png:1 | desktop | desktop-only (gate mobile/scripts/init-ios.mjs:86) |
| NF-122 | App icon | Android launcher icon mipmap-anydpi-v26/ic_launcher.xml | mobile/src-tauri/icons/android/mipmap-anydpi-v26/ic_launcher.xml:1 | Android | reachable |
| NF-123 | App icon | Android launcher icon mipmap-hdpi/ic_launcher.png | mobile/src-tauri/icons/android/mipmap-hdpi/ic_launcher.png:1 | Android | reachable |
| NF-124 | App icon | Android launcher icon mipmap-hdpi/ic_launcher_foreground.png | mobile/src-tauri/icons/android/mipmap-hdpi/ic_launcher_foreground.png:1 | Android | reachable |
| NF-125 | App icon | Android launcher icon mipmap-hdpi/ic_launcher_round.png | mobile/src-tauri/icons/android/mipmap-hdpi/ic_launcher_round.png:1 | Android | reachable |
| NF-126 | App icon | Android launcher icon mipmap-mdpi/ic_launcher.png | mobile/src-tauri/icons/android/mipmap-mdpi/ic_launcher.png:1 | Android | reachable |
| NF-127 | App icon | Android launcher icon mipmap-mdpi/ic_launcher_foreground.png | mobile/src-tauri/icons/android/mipmap-mdpi/ic_launcher_foreground.png:1 | Android | reachable |
| NF-128 | App icon | Android launcher icon mipmap-mdpi/ic_launcher_round.png | mobile/src-tauri/icons/android/mipmap-mdpi/ic_launcher_round.png:1 | Android | reachable |
| NF-129 | App icon | Android launcher icon mipmap-xhdpi/ic_launcher.png | mobile/src-tauri/icons/android/mipmap-xhdpi/ic_launcher.png:1 | Android | reachable |
| NF-130 | App icon | Android launcher icon mipmap-xhdpi/ic_launcher_foreground.png | mobile/src-tauri/icons/android/mipmap-xhdpi/ic_launcher_foreground.png:1 | Android | reachable |
| NF-131 | App icon | Android launcher icon mipmap-xhdpi/ic_launcher_round.png | mobile/src-tauri/icons/android/mipmap-xhdpi/ic_launcher_round.png:1 | Android | reachable |
| NF-132 | App icon | Android launcher icon mipmap-xxhdpi/ic_launcher.png | mobile/src-tauri/icons/android/mipmap-xxhdpi/ic_launcher.png:1 | Android | reachable |
| NF-133 | App icon | Android launcher icon mipmap-xxhdpi/ic_launcher_foreground.png | mobile/src-tauri/icons/android/mipmap-xxhdpi/ic_launcher_foreground.png:1 | Android | reachable |
| NF-134 | App icon | Android launcher icon mipmap-xxhdpi/ic_launcher_round.png | mobile/src-tauri/icons/android/mipmap-xxhdpi/ic_launcher_round.png:1 | Android | reachable |
| NF-135 | App icon | Android launcher icon mipmap-xxxhdpi/ic_launcher.png | mobile/src-tauri/icons/android/mipmap-xxxhdpi/ic_launcher.png:1 | Android | reachable |
| NF-136 | App icon | Android launcher icon mipmap-xxxhdpi/ic_launcher_foreground.png | mobile/src-tauri/icons/android/mipmap-xxxhdpi/ic_launcher_foreground.png:1 | Android | reachable |
| NF-137 | App icon | Android launcher icon mipmap-xxxhdpi/ic_launcher_round.png | mobile/src-tauri/icons/android/mipmap-xxxhdpi/ic_launcher_round.png:1 | Android | reachable |
| NF-138 | App icon | Android launcher icon values/ic_launcher_background.xml | mobile/src-tauri/icons/android/values/ic_launcher_background.xml:1 | Android | reachable |
| NF-139 | App icon | Desktop and Windows bundle icon icon.icns generated with the set | mobile/src-tauri/icons/icon.icns:1 | desktop | desktop-only (gate mobile/scripts/init-ios.mjs:86) |
| NF-140 | App icon | Desktop and Windows bundle icon icon.ico generated with the set | mobile/src-tauri/icons/icon.ico:1 | desktop | desktop-only (gate mobile/scripts/init-ios.mjs:86) |
| NF-141 | App icon | Desktop and Windows bundle icon icon.png generated with the set | mobile/src-tauri/icons/icon.png:1 | desktop | desktop-only (gate mobile/scripts/init-ios.mjs:86) |
| NF-142 | App icon | iOS app icon image AppIcon-20x20@1x.png | mobile/src-tauri/icons/ios/AppIcon-20x20@1x.png:1 | iOS | reachable |
| NF-143 | App icon | iOS app icon image AppIcon-20x20@2x-1.png | mobile/src-tauri/icons/ios/AppIcon-20x20@2x-1.png:1 | iOS | reachable |
| NF-144 | App icon | iOS app icon image AppIcon-20x20@2x.png | mobile/src-tauri/icons/ios/AppIcon-20x20@2x.png:1 | iOS | reachable |
| NF-145 | App icon | iOS app icon image AppIcon-20x20@3x.png | mobile/src-tauri/icons/ios/AppIcon-20x20@3x.png:1 | iOS | reachable |
| NF-146 | App icon | iOS app icon image AppIcon-29x29@1x.png | mobile/src-tauri/icons/ios/AppIcon-29x29@1x.png:1 | iOS | reachable |
| NF-147 | App icon | iOS app icon image AppIcon-29x29@2x-1.png | mobile/src-tauri/icons/ios/AppIcon-29x29@2x-1.png:1 | iOS | reachable |
| NF-148 | App icon | iOS app icon image AppIcon-29x29@2x.png | mobile/src-tauri/icons/ios/AppIcon-29x29@2x.png:1 | iOS | reachable |
| NF-149 | App icon | iOS app icon image AppIcon-29x29@3x.png | mobile/src-tauri/icons/ios/AppIcon-29x29@3x.png:1 | iOS | reachable |
| NF-150 | App icon | iOS app icon image AppIcon-40x40@1x.png | mobile/src-tauri/icons/ios/AppIcon-40x40@1x.png:1 | iOS | reachable |
| NF-151 | App icon | iOS app icon image AppIcon-40x40@2x-1.png | mobile/src-tauri/icons/ios/AppIcon-40x40@2x-1.png:1 | iOS | reachable |
| NF-152 | App icon | iOS app icon image AppIcon-40x40@2x.png | mobile/src-tauri/icons/ios/AppIcon-40x40@2x.png:1 | iOS | reachable |
| NF-153 | App icon | iOS app icon image AppIcon-40x40@3x.png | mobile/src-tauri/icons/ios/AppIcon-40x40@3x.png:1 | iOS | reachable |
| NF-154 | App icon | iOS app icon image AppIcon-512@2x.png | mobile/src-tauri/icons/ios/AppIcon-512@2x.png:1 | iOS | reachable |
| NF-155 | App icon | iOS app icon image AppIcon-60x60@2x.png | mobile/src-tauri/icons/ios/AppIcon-60x60@2x.png:1 | iOS | reachable |
| NF-156 | App icon | iOS app icon image AppIcon-60x60@3x.png | mobile/src-tauri/icons/ios/AppIcon-60x60@3x.png:1 | iOS | reachable |
| NF-157 | App icon | iOS app icon image AppIcon-76x76@1x.png | mobile/src-tauri/icons/ios/AppIcon-76x76@1x.png:1 | iOS | reachable |
| NF-158 | App icon | iOS app icon image AppIcon-76x76@2x.png | mobile/src-tauri/icons/ios/AppIcon-76x76@2x.png:1 | iOS | reachable |
| NF-159 | App icon | iOS app icon image AppIcon-83.5x83.5@2x.png | mobile/src-tauri/icons/ios/AppIcon-83.5x83.5@2x.png:1 | iOS | reachable |
| NF-160 | Native file | Android notification taps | mobile/src-tauri/src/android_notify.rs:1 | Android | reachable |
| NF-161 | Native file | Registers with APNs, handles notification taps, silent pushes and the push seal key, and reports screen capture | mobile/src-tauri/src/apns.rs:1 | iOS+Android | reachable |
| NF-162 | Native file | The phone's side of the end-to-end attach channel | mobile/src-tauri/src/attach_bridge.rs:1 | iOS+Android | reachable |
| NF-163 | Native file | Android backend: a JNI bridge to `com.ferryx.mobile.BiometricSecretBridge` (`mobile/android-templates/BiometricSecretBridge.kt`, copied into the generated project by `mobile/scripts/init-android.mjs`) | crates/ferryx-mobile-ffi/src/biometric/android.rs:1 | Android | reachable |
| NF-164 | Native file | The phone's vault approver key: signs an approval after a fresh biometric prompt | crates/ferryx-mobile-ffi/src/biometric/approver.rs:1 | iOS+Android | reachable |
| NF-165 | Native file | iOS backend: one Keychain generic-password item per secret, readable only after Face ID / Touch ID with the currently enrolled biometrics (`kSecAccessControlBiometryCurrentSet`), never migrated off the device and gone if the passcode is removed (`kSecAttrAccessibleWhenPasscodeSetThisDeviceOnly`) | crates/ferryx-mobile-ffi/src/biometric/ios.rs:1 | iOS | reachable |
| NF-166 | Native file | On-device secret store unlocked by biometrics, and the native half of the sealed secret hand-off | crates/ferryx-mobile-ffi/src/biometric/mod.rs:1 | iOS+Android | reachable |
| NF-167 | Native file | Hosts without a biometric secret store (desktop builds of the mobile crate, simulators of other platforms) | crates/ferryx-mobile-ffi/src/biometric/unsupported.rs:1 | iOS+Android | reachable |
| NF-168 | Native file | High-level CarPlay / Android Auto client over [`CarTransport`] | crates/ferryx-mobile-ffi/src/car_bridge/client.rs:1 | iOS+Android | reachable |
| NF-169 | Native file | Credential and cached device-token persistence for the Car Bridge | crates/ferryx-mobile-ffi/src/car_bridge/credentials.rs:1 | iOS+Android | reachable |
| NF-170 | Native file | C ABI exports for iOS CarPlay (`#[cfg(target_os = "ios")]`) | crates/ferryx-mobile-ffi/src/car_bridge/ffi_ios.rs:1 | iOS | reachable |
| NF-171 | Native file | JNI exports for Android Auto (`com.ferryx.mobile.auto.CarRustBridge`) and Android `LiveVoiceForegroundService` delegation (`#[cfg(target_os = "android")]`) | crates/ferryx-mobile-ffi/src/car_bridge/jni_android.rs:1 | Android | reachable |
| NF-172 | Native file | Full-duplex Live Voice V2 session registry and WebSocket audio/event pump | crates/ferryx-mobile-ffi/src/car_bridge/live_session.rs:1 | iOS+Android | reachable |
| NF-173 | Native file | Common Rust E2EE Car Bridge for iOS CarPlay, Android Auto, and Live Voice V2 | crates/ferryx-mobile-ffi/src/car_bridge/mod.rs:1 | iOS+Android | reachable |
| NF-174 | Native file | Rust test of the car core end to end | crates/ferryx-mobile-ffi/src/car_bridge/tests.rs:1 | iOS+Android | build-only |
| NF-175 | Native file | Dual-mode transport for CarPlay, Android Auto, and Live Voice V2 | crates/ferryx-mobile-ffi/src/car_bridge/transport.rs:1 | iOS+Android | reachable |
| NF-176 | Native file | Older CarPlay credential file writer whose two commands nothing calls | mobile/src-tauri/src/carplay_credentials.rs:1 | iOS CarPlay | unmounted (gate mobile/src-tauri/src/lib.rs:108) |
| NF-177 | Native file | Native mobile haptics bridge (`trigger_haptic`) | mobile/src-tauri/src/haptics.rs:1 | iOS+Android | reachable |
| NF-178 | Native file | App shell: registers plugins, native commands and the ferryx-mail scheme, pauses and resumes mail with the app, and registers for push at launch | mobile/src-tauri/src/lib.rs:1 | iOS+Android | reachable |
| NF-179 | Native file | Signed requests to the relay's mail alert registry (`docs/account-service.md`) | crates/ferryx-mobile-ffi/src/mail/alerts/client.rs:1 | iOS+Android | reachable |
| NF-180 | Native file | The separate refresh credential of the iOS notification extension: one shared-Keychain item listing only the accounts whose alerts are on, read by `ios-templates/extensions/shared/MailAlert.swift` | crates/ferryx-mobile-ffi/src/mail/alerts/extension.rs:1 | iOS+Android | reachable |
| NF-181 | Native file | Fast alerts: the server watcher of a password IMAP or POP3 account | crates/ferryx-mobile-ffi/src/mail/alerts/fast.rs:1 | iOS+Android | reachable |
| NF-182 | Native file | Selecting a paired computer as an account's watcher | crates/ferryx-mobile-ffi/src/mail/alerts/hosts.rs:1 | iOS+Android | reachable |
| NF-183 | Native file | The phone's side of the relay's content-free mail alert registry: one Ed25519 identity per installation, its registration, signed requests, check-ins, mailboxes and the deletions that still have to reach the relay | crates/ferryx-mobile-ffi/src/mail/alerts/mod.rs:1 | iOS+Android | reachable |
| NF-184 | Native file | The alert setting of every account, published where the native alert code reads it: a watching computer's sealed alert and the iOS extension's provider alert are shown without the app's Rust code | crates/ferryx-mobile-ffi/src/mail/alerts/rules.rs:1 | iOS+Android | reachable |
| NF-185 | Native file | What the alert settings screen shows and changes: each account's alert state, its setting and the server side that follows the setting | crates/ferryx-mobile-ffi/src/mail/alerts/settings.rs:1 | iOS+Android | reachable |
| NF-186 | Native file | The notification permission as the system holds it, read without prompting, and the system screens that change it or limit background work | crates/ferryx-mobile-ffi/src/mail/alerts/system.rs:1 | iOS+Android | reachable |
| NF-187 | Native file | Rust test of the mail alert registry contract | crates/ferryx-mobile-ffi/src/mail/alerts/tests.rs:1 | iOS+Android | build-only |
| NF-188 | Native file | The provider watches of the accounts whose new-mail alerts are on: the Gmail `users.watch` and the Graph Inbox subscription behind each relay mailbox | crates/ferryx-mobile-ffi/src/mail/alerts/watches.rs:1 | iOS+Android | reachable |
| NF-189 | Native file | Rust test of provider watch creation, renewal and removal | crates/ferryx-mobile-ffi/src/mail/alerts/watches_tests.rs:1 | iOS+Android | build-only |
| NF-190 | Native file | The local notification of each new message, shared by every path that finds mail: the background sync behind a signal, the periodic job, the workers of an app that is no longer in front, and the iOS notification extension (`ios-templates/extensions/shared/MailAlert.swift`), which computes the same key | crates/ferryx-mobile-ffi/src/mail/arrivals.rs:1 | iOS+Android | reachable |
| NF-191 | Native file | [`super::arrivals`] over `MailNoticeBridge.showNew`, which keeps the announced keys | crates/ferryx-mobile-ffi/src/mail/arrivals_android.rs:1 | Android | reachable |
| NF-192 | Native file | [`super::arrivals`] on iOS | crates/ferryx-mobile-ffi/src/mail/arrivals_ios.rs:1 | iOS | reachable |
| NF-193 | Native file | Hands a fetched attachment to the phone: open, save or share | crates/ferryx-mobile-ffi/src/mail/attachments.rs:1 | iOS+Android | reachable |
| NF-194 | Native file | The mail commands of the phone app | crates/ferryx-mobile-ffi/src/mail/commands.rs:1 | iOS+Android | reachable |
| NF-195 | Native file | Android delivery: the periodic sync job that runs while a mail account exists, and whether FCM downgraded a mail signal (`MailPolicy.kt`), which makes every alert account best effort | crates/ferryx-mobile-ffi/src/mail/delivery.rs:1 | iOS+Android | reachable |
| NF-196 | Native file | Fans the engine's one event channel out to the webview's subscriptions, in order | crates/ferryx-mobile-ffi/src/mail/events.rs:1 | iOS+Android | reachable |
| NF-197 | Native file | The per-launch token every mail command requires | crates/ferryx-mobile-ffi/src/mail/gate.rs:1 | iOS+Android | reachable |
| NF-198 | Native file | What other apps hand to mail: shared files and `mailto:` links, waiting in app-private inbox directories until a compose screen takes them | crates/ferryx-mobile-ffi/src/mail/inbound.rs:1 | iOS+Android | reachable |
| NF-199 | Native file | Android: a JNI bridge to `com.ferryx.mobile.MailKeystoreBridge` (`mobile/android-templates/MailKeystoreBridge.kt`, installed by `scripts/init-android.mjs`) | crates/ferryx-mobile-ffi/src/mail/keystore/android.rs:1 | Android | reachable |
| NF-200 | Native file | iOS: one this-device-only, after-first-unlock Keychain generic-password item per secret, so a background launch can read it while the phone is locked and it never leaves the device | crates/ferryx-mobile-ffi/src/mail/keystore/ios.rs:1 | iOS | reachable |
| NF-201 | Native file | Holds the mail store key in the OS keystore; a store whose key is gone is reported and removed only after the user confirms | crates/ferryx-mobile-ffi/src/mail/keystore/mod.rs:1 | iOS+Android | reachable |
| NF-202 | Native file | Workers run while the app is in the foreground and stop a grace period after it leaves | crates/ferryx-mobile-ffi/src/mail/lifecycle.rs:1 | iOS+Android | reachable |
| NF-203 | Native file | The UIKit side of the background grace period: a background task holds off suspension while the workers wind down, and the application state tells a real background from an inactive app | crates/ferryx-mobile-ffi/src/mail/lifecycle_ios.rs:1 | iOS | reachable |
| NF-204 | Native file | The phone's own mail store: everything that hosts `ferryx-mail` on this device | crates/ferryx-mobile-ffi/src/mail/mod.rs:1 | iOS+Android | reachable |
| NF-205 | Native file | OS-local notifications of the phone's mail: the due prompt of a `confirm` scheduled send, and one "not sent yet" notice when the app leaves with a user's mail still queued | crates/ferryx-mobile-ffi/src/mail/notices.rs:1 | iOS+Android | reachable |
| NF-206 | Native file | [`super::notices`] over `com.ferryx.mobile.MailNoticeBridge` (`mobile/android-templates/MailNoticeBridge.kt`): inexact `setAndAllowWhileIdle` alarms | crates/ferryx-mobile-ffi/src/mail/notices_android.rs:1 | Android | reachable |
| NF-207 | Native file | `UNUserNotificationCenter` requests of [`super::notices`] | crates/ferryx-mobile-ffi/src/mail/notices_ios.rs:1 | iOS | reachable |
| NF-208 | Native file | Mail sign-in on the phone | crates/ferryx-mobile-ffi/src/mail/oauth.rs:1 | iOS+Android | reachable |
| NF-209 | Native file | Android: a JNI bridge to `com.ferryx.mobile.MailAuthBridge` (`mobile/android-templates/MailAuthBridge.kt`, installed by `scripts/init-android.mjs`) | crates/ferryx-mobile-ffi/src/mail/oauth_android.rs:1 | Android | reachable |
| NF-210 | Native file | `ASWebAuthenticationSession`: the provider page in a system sheet that hands the redirect for the app's scheme back to this session only | crates/ferryx-mobile-ffi/src/mail/oauth_ios.rs:1 | iOS | reachable |
| NF-211 | Native file | Loopback-only HTTP Range media stream proxy for the mobile companion (`com.ferryx.mobile`) | mobile/src-tauri/src/media_proxy.rs:1 | iOS+Android | reachable |
| NF-212 | Native file | The companion's loopback-only dev-server preview | mobile/src-tauri/src/preview_proxy.rs:1 | iOS+Android | reachable |
| NF-213 | Native file | Android entry points, called by `com.ferryx.mobile.PushBridge` (`mobile/android-templates/PushBridge.kt`) | crates/ferryx-mobile-ffi/src/push/android.rs:1 | Android | reachable |
| NF-214 | Native file | Bounded execution of an OS background hook: the work gets a deadline inside the time the OS grants, and the OS callback is completed exactly once, whichever of the work, the deadline or the OS expiry handler comes first | crates/ferryx-mobile-ffi/src/push/hook.rs:1 | iOS+Android | reachable |
| NF-215 | Native file | iOS background hooks: relay signals delivered to the remote-notification fetch handler (installed by `apns`) and the `BGAppRefreshTask` periodic run | crates/ferryx-mobile-ffi/src/push/ios.rs:1 | iOS | reachable |
| NF-216 | Native file | Push registration and the background hooks | crates/ferryx-mobile-ffi/src/push/mod.rs:1 | iOS+Android | reachable |
| NF-217 | Native file | The phone's push token and the alert permission | crates/ferryx-mobile-ffi/src/push/registration.rs:1 | iOS+Android | reachable |
| NF-218 | Native file | The eight payloads the relay sends to a phone, decoded from an FCM data map (every value a string) or from the APNs `ferryx` object (plus its top-level `envelope`) | crates/ferryx-mobile-ffi/src/push/signal.rs:1 | iOS+Android | reachable |
| NF-219 | Native file | The receive-only pass a background hook runs | crates/ferryx-mobile-ffi/src/push/sync.rs:1 | iOS+Android | reachable |
| NF-220 | Native file | Mobile decoder and replay ledger for E2EE sealed push notifications | crates/ferryx-mobile-ffi/src/push_seal.rs:1 | iOS+Android | reachable |
| NF-221 | Native file | The one place the mobile shell hands a file to the user, `share_text_file`, the supervisor transcript's export route (the shell has no browser download handler): - iOS stages the text as a file and opens the share sheet (Save to Files, AirDrop, Mail); - Android opens the system save dialog (`ACTION_CREATE_DOCUMENT`) through `com.ferryx.mobile.TranscriptExportBridge` (`mobile/android-templates/TranscriptExportBridge.kt`, copied into the generated project by `mobile/scripts/init-android.mjs`) and writes the text to the document the user created | mobile/src-tauri/src/share.rs:1 | iOS+Android | reachable |
| NF-222 | Native file | App id com.ferryx.mobile, name Ferryx, version 1.4.0, iOS 15.0 and Android API 24 minimums, and the content security policy | mobile/src-tauri/tauri.conf.json:1 | iOS+Android | reachable |
| ME-01 | Android permission | POST_NOTIFICATIONS is declared so alerts can be shown on Android 13 and later | mobile/scripts/android-patches.mjs:132 | Android | reachable |
| ME-02 | Android permission | POST_PROMOTED_NOTIFICATIONS is declared for the ongoing live status on Android 16 | mobile/scripts/android-patches.mjs:131 | Android | reachable |
| ME-03 | Android permission | RECEIVE_BOOT_COMPLETED is declared so scheduled mail notices are armed again after a restart | mobile/scripts/android-mail-notice.mjs:13 | Android | reachable |
| ME-04 | Android permission | RECORD_AUDIO is declared for voice | mobile/scripts/android-patches.mjs:773 | Android | reachable |
| ME-05 | Android permission | FOREGROUND_SERVICE is declared for live voice | mobile/scripts/android-patches.mjs:774 | Android | reachable |
| ME-06 | Android permission | FOREGROUND_SERVICE_MICROPHONE is declared for live voice | mobile/scripts/android-patches.mjs:775 | Android | reachable |
| ME-07 | Android permission | MODIFY_AUDIO_SETTINGS is declared for Bluetooth call audio routing | mobile/scripts/android-patches.mjs:776 | Android | reachable |
| ME-08 | Android manifest | FCM does not register by itself: firebase_messaging_auto_init_enabled is false until the user opts in | mobile/scripts/android-patches.mjs:555 | Android | reachable |
| ME-09 | Android manifest | FerryxMessagingService receives com.google.firebase.MESSAGING_EVENT and is present only in Firebase-configured builds | mobile/scripts/android-patches.mjs:563 | Android | reachable |
| ME-10 | Android manifest | MailAuthRedirectActivity opens msauth://com.ferryx.mobile from the browser | mobile/scripts/android-patches.mjs:575 | Android | reachable |
| ME-11 | Android manifest | ShareReceiveActivity accepts shared text (SEND text/*) | mobile/scripts/android-patches.mjs:596 | Android | reachable |
| ME-12 | Android manifest | ShareReceiveActivity accepts one or several images and application files (SEND, SEND_MULTIPLE) | mobile/scripts/android-patches.mjs:602 | Android | reachable |
| ME-13 | Android manifest | ShareReceiveActivity opens mailto: links (VIEW, BROWSABLE) | mobile/scripts/android-patches.mjs:609 | Android | reachable |
| ME-14 | Android manifest | ShareReceiveActivity handles SENDTO mailto:, so Ferryx can be chosen as the mail app | mobile/scripts/android-patches.mjs:612 | Android | reachable |
| ME-15 | Android manifest | MailNoticeReceiver, not exported, listens for BOOT_COMPLETED | mobile/scripts/android-mail-notice.mjs:14 | Android | reachable |
| ME-16 | Android manifest | Release builds use the network security configuration | mobile/scripts/android-patches.mjs:138 | Android | reachable |
| ME-17 | Android manifest | The Android Auto description is declared (com.google.android.gms.car.application) | mobile/scripts/android-patches.mjs:791 | Android Auto | reachable |
| ME-18 | Android manifest | The minimum car API level is declared (androidx.car.app.minCarApiLevel) | mobile/scripts/android-patches.mjs:799 | Android Auto | reachable |
| ME-19 | Android manifest | FerryxCarAppService is declared as a MESSAGING car app | mobile/scripts/android-patches.mjs:807 | Android Auto | reachable |
| ME-20 | Android manifest | AutoReplyReceiver handles car reply and mark-read actions | mobile/scripts/android-patches.mjs:820 | Android Auto | reachable |
| ME-21 | Android manifest | LiveVoiceForegroundService is declared with the microphone foreground type | mobile/scripts/android-patches.mjs:833 | Android | reachable |
| ME-22 | Android network | Cleartext is refused everywhere except 127.0.0.1 | mobile/android-templates/network_security_config.xml:13 | Android | reachable |
| ME-23 | Android network | Installed user certificates are trusted so private mail servers work | mobile/android-templates/network_security_config.xml:10 | Android | reachable |
| ME-24 | Android network | Ferryx, Google and Microsoft hosts accept system certificates only | mobile/android-templates/network_security_config.xml:19 | Android | reachable |
| ME-25 | Android build | Compile and target SDK are 36 | mobile/scripts/android-patches.mjs:13 | Android | reachable |
| ME-26 | Android build | minSdk is 24 | mobile/src-tauri/tauri.conf.json:31 | Android | reachable |
| ME-27 | Android build | NDK 28.2 is pinned | mobile/scripts/android-patches.mjs:18 | Android | reachable |
| ME-28 | Android build | Release signing reads a keystore file outside the repository | mobile/scripts/android-patches.mjs:188 | Android | reachable |
| ME-29 | Android build | The version code can be set by the build and must exceed published builds | mobile/scripts/android-patches.mjs:268 | Android | reachable |
| ME-30 | Android build | Release code is minified while classes that Rust loads by name are kept | mobile/scripts/android-patches.mjs:279 | Android | reachable |
| ME-31 | Android build | androidx.biometric is linked for the secret prompt | mobile/scripts/android-patches.mjs:21 | Android | reachable |
| ME-32 | Android build | WorkManager is linked for mail sync | mobile/scripts/android-patches.mjs:82 | Android | reachable |
| ME-33 | Android build | Google sign-in and credential libraries are linked for mail | mobile/scripts/android-patches.mjs:83 | Android | reachable |
| ME-34 | Android build | Firebase Messaging and the Google Services plugin apply only when google-services.json exists | mobile/scripts/android-patches.mjs:156 | Android | reachable |
| ME-35 | Android build | AndroidX Car App libraries are linked | mobile/scripts/android-patches.mjs:713 | Android Auto | reachable |
| ME-36 | Android build | The rustls platform verifier library is linked and kept for mail TLS | mobile/scripts/android-patches.mjs:203 | Android | reachable |
| ME-37 | Android launch | The launch and system bar background is #0a0a0a | mobile/scripts/android-patches.mjs:19 | Android | reachable |
| ME-38 | Android build switch | Android Auto can be left out with FERRYX_ANDROID_AUTO | mobile/scripts/init-android.mjs:16 | Android Auto | reachable |
| ME-39 | iOS Info.plist | NSMicrophoneUsageDescription explains supervisor voice | mobile/scripts/ios-patches.mjs:85 | iOS | reachable |
| ME-40 | iOS Info.plist | NSCameraUsageDescription explains scanning the mail sync recovery code | mobile/scripts/ios-patches.mjs:85 | iOS | reachable |
| ME-41 | iOS Info.plist | NSSpeechRecognitionUsageDescription is added with CarPlay | mobile/scripts/ios-patches.mjs:387 | iOS CarPlay | reachable |
| ME-42 | iOS Info.plist | ITSAppUsesNonExemptEncryption is false | mobile/scripts/ios-patches.mjs:98 | iOS | reachable |
| ME-43 | iOS Info.plist | NSSupportsLiveActivities is true | mobile/scripts/ios-patches.mjs:103 | iOS | reachable |
| ME-44 | iOS Info.plist | Background mode remote-notification is declared for silent pushes | mobile/scripts/ios-patches.mjs:11 | iOS | reachable |
| ME-45 | iOS Info.plist | Background mode fetch is declared for the periodic mail refresh | mobile/scripts/ios-patches.mjs:11 | iOS | reachable |
| ME-46 | iOS Info.plist | Background mode audio is declared for live voice | mobile/scripts/ios-patches.mjs:11 | iOS | reachable |
| ME-47 | iOS Info.plist | The background task id com.ferryx.mobile.refresh is permitted | mobile/scripts/ios-patches.mjs:109 | iOS | reachable |
| ME-48 | iOS Info.plist | The ferryx:// scheme opens the app | mobile/scripts/ios-patches.mjs:10 | iOS | reachable |
| ME-49 | iOS Info.plist | The mailto: scheme opens the app | mobile/scripts/ios-patches.mjs:135 | iOS | reachable |
| ME-50 | iOS Info.plist | FerryxAppIdentifierPrefix carries the team prefix for shared Keychain groups | mobile/scripts/ios-patches.mjs:8 | iOS | reachable |
| ME-51 | iOS Info.plist | NSAllowsLocalNetworking allows direct computers on the local network | mobile/ios-templates/Info-local-networking.plist:7 | iOS | reachable |
| ME-52 | iOS Info.plist | The CarPlay scene is declared for the CarPlay build | mobile/scripts/ios-patches.mjs:395 | iOS CarPlay | reachable |
| ME-53 | iOS entitlement | aps-environment allows APNs (development, replaced by production when signed for the store) | mobile/scripts/ios-patches.mjs:188 | iOS | reachable |
| ME-54 | iOS entitlement | App Group group.com.ferryx.mobile is shared with the extensions | mobile/scripts/ios-patches.mjs:5 | iOS | reachable |
| ME-55 | iOS entitlement | Keychain group com.ferryx.mobile is shared with the share and activity extensions | mobile/scripts/ios-patches.mjs:6 | iOS | reachable |
| ME-56 | iOS entitlement | Keychain group com.ferryx.mobile.push-seal is shared with the notification extension | mobile/scripts/ios-patches.mjs:7 | iOS | reachable |
| ME-57 | iOS entitlement | Mail notification filtering is an opt-in entitlement (FERRYX_MAIL_FILTERING=1) | mobile/scripts/ios-patches.mjs:319 | iOS | reachable |
| ME-58 | iOS entitlement | The CarPlay voice conversation entitlement is opt-in (FERRYX_CARPLAY=1) | mobile/scripts/ios-patches.mjs:341 | iOS CarPlay | reachable |
| ME-59 | iOS target | FerryxNotify notification extension com.ferryx.mobile.notify is built into the app | mobile/scripts/ios-patches.mjs:16 | iOS | reachable |
| ME-60 | iOS target | FerryxShare share extension com.ferryx.mobile.share is built into the app | mobile/scripts/ios-patches.mjs:23 | iOS | reachable |
| ME-61 | iOS target | FerryxActivity widget extension com.ferryx.mobile.activity is built into the app | mobile/scripts/ios-patches.mjs:30 | iOS | reachable |
| ME-62 | iOS build | The app runs on iPhone and iPad (device family 1,2) | mobile/scripts/ios-patches.mjs:69 | iOS+iPad | reachable |
| ME-63 | iOS build | The minimum iOS version is 15.0 | mobile/src-tauri/tauri.conf.json:32 | iOS | reachable |
| ME-64 | iOS build | BackgroundTasks.framework is linked | mobile/scripts/ios-patches.mjs:163 | iOS | reachable |
| ME-65 | iOS build | CarPlay.framework is linked in the CarPlay build | mobile/scripts/ios-patches.mjs:370 | iOS CarPlay | reachable |
| ME-66 | iOS privacy | No tracking is declared | mobile/ios-templates/PrivacyInfo.xcprivacy:5 | iOS | reachable |
| ME-67 | iOS privacy | Collected email address, device id and other data are declared for app functionality | mobile/ios-templates/PrivacyInfo.xcprivacy:13 | iOS | reachable |
| ME-68 | iOS privacy | UserDefaults and file timestamp access reasons are declared | mobile/ios-templates/PrivacyInfo.xcprivacy:52 | iOS | reachable |
| ME-69 | iOS launch | The launch screen background is #0a0a0a | mobile/scripts/ios-patches.mjs:4 | iOS | reachable |
| ME-70 | App identity | The app id is com.ferryx.mobile on both platforms | mobile/src-tauri/tauri.conf.json:5 | iOS+Android | reachable |
| ME-71 | App identity | The shown name is Ferryx | mobile/src-tauri/tauri.conf.json:3 | iOS+Android | reachable |
| ME-72 | App identity | The installed version is 1.4.0; the new app must be higher | mobile/src-tauri/tauri.conf.json:4 | iOS+Android | reachable |
| ME-73 | App security | The content security policy limits what the web view may load; previews frame only 127.0.0.1 | mobile/src-tauri/tauri.conf.json:17 | iOS+Android | reachable |
| ME-74 | App security | Links open outside the app only for https and mailto | mobile/src-tauri/capabilities/mobile.json:14 | iOS+Android | reachable |
| ME-75 | App security | The barcode scanner may scan, cancel and ask for the camera | mobile/src-tauri/capabilities/mobile.json:9 | iOS+Android | reachable |
| ME-76 | Build setting | FERRYX_GOOGLE_IOS_CLIENT_ID enables Gmail sign-in on iOS | mobile/scripts/mail-settings.mjs:6 | iOS | reachable |
| ME-77 | Build setting | FERRYX_MICROSOFT_ANDROID_SIGNATURE_HASH enables Microsoft sign-in on Android | mobile/scripts/mail-settings.mjs:7 | Android | reachable |
| ME-78 | Build setting | FERRYX_GOOGLE_SERVER_CLIENT_ID enables instant Gmail alerts on Android | mobile/scripts/mail-settings.mjs:8 | Android | reachable |
| ME-79 | Build setting | FERRYX_MAIL_GMAIL_TOPIC enables instant Gmail alerts | mobile/scripts/mail-settings.mjs:9 | iOS+Android | reachable |
| ME-80 | Build setting | FERRYX_MAIL_ALERT_URL can point the mail alert registry elsewhere | crates/ferryx-mobile-ffi/src/mail/alerts/client.rs:25 | iOS+Android | reachable |
| ME-81 | Build setting | FERRYX_APNS_SANDBOX chooses the APNs environment reported to the computer | mobile/src-tauri/src/apns.rs:98 | iOS | reachable |
| BG-01 | Background job | A pushed mail signal runs a unique expedited sync that survives the process (MailSyncWork) | mobile/android-templates/MailSyncWork.kt:67 | Android | reachable |
| BG-02 | Background job | Mail syncs every 15 minutes while an account exists, with or without Firebase (MailPeriodicWork) | mobile/android-templates/MailPeriodicWork.kt:33 | Android | reachable |
| BG-03 | Background job | After a restart, scheduled mail notices are armed again (MailNoticeReceiver) | mobile/android-templates/MailNoticeBridge.kt:228 | Android | reachable |
| BG-04 | Background job | A scheduled mail notice fires from an inexact alarm that also works while idle | mobile/android-templates/MailNoticeBridge.kt:168 | Android | reachable |
| BG-05 | Background job | An agent push is decrypted and posted with the app not running (FerryxMessagingService) | mobile/android-templates/FerryxMessagingService.kt:39 | Android | reachable |
| BG-06 | Background job | When FCM dropped messages, one full mail pass runs | mobile/android-templates/FerryxMessagingService.kt:35 | Android | reachable |
| BG-07 | Background job | A changed FCM token is stored for the next registration even when the app is closed | mobile/android-templates/FerryxMessagingService.kt:30 | Android | reachable |
| BG-08 | Background job | Live voice keeps recording and playing behind a microphone foreground service | mobile/android-templates/auto/LiveVoiceForegroundService.kt:202 | Android | reachable |
| BG-09 | Background job | A car notification reply is sent without opening the app (AutoReplyReceiver) | mobile/android-templates/auto/AutoReplyReceiver.kt:58 | Android Auto | reachable |
| BG-10 | Background job | iOS runs the periodic mail refresh as a BGAppRefreshTask | crates/ferryx-mobile-ffi/src/push/ios.rs:104 | iOS | reachable |
| BG-11 | Background job | Leaving the app submits the next iOS refresh request | crates/ferryx-mobile-ffi/src/push/ios.rs:132 | iOS | reachable |
| BG-12 | Background job | A silent iOS push wakes the app and completes the fetch handler once | mobile/src-tauri/src/apns.rs:822 | iOS | reachable |
| BG-13 | Background job | A background hook gets a deadline inside the time the OS grants and completes exactly once | crates/ferryx-mobile-ffi/src/push/hook.rs:32 | iOS+Android | reachable |
| BG-14 | Background job | Mail workers wind down in an iOS background task after the app leaves the front | crates/ferryx-mobile-ffi/src/mail/lifecycle_ios.rs:43 | iOS | reachable |
| BG-15 | Background job | The notification extension unseals each encrypted alert | mobile/ios-templates/extensions/notify/NotificationService.swift:21 | iOS | reachable |
| BG-16 | Background job | When the notification extension runs out of time it shows a generic alert | mobile/ios-templates/extensions/notify/NotificationService.swift:108 | iOS | reachable |
| BG-17 | Background job | The app registers for push at launch, before the user opens settings | mobile/src-tauri/src/lib.rs:155 | iOS | reachable |
| BG-18 | Background job | A launch for a push or refresh starts no mail workers | mobile/src-tauri/src/lib.rs:164 | iOS | reachable |
