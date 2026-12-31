# Ferryx Mobile Native Protocol, Transport, Terminal & Upgrade Migration Report

Revision inspected: `origin/main` (`9fc1c6c8f049e5ca277319686a6cb087f302e0da`).

---

## (A) `mobile/**`: Native Commands, Plugins, Extensions, Permissions, Push, OAuth & Signing

### 1. Bundle IDs, Versions, Targets & Signing/Build Scripts
- **App Identifier**: `com.ferryx.mobile` (`mobile/src-tauri/tauri.conf.json:5`).
- **Product Name & Version**: `Ferryx`, `1.4.0` (`mobile/src-tauri/tauri.conf.json:3-4`, `mobile/src-tauri/Cargo.toml:2-3`).
- **Minimum OS**: iOS `15.0`, Android `minSdkVersion: 24` (`mobile/src-tauri/tauri.conf.json:31-32`).
- **iOS Extensions** (`mobile/scripts/ios-patches.mjs:18-36`):
  - `FerryxNotify` (`extensions/notify/FerryxNotify.entitlements`)
  - `FerryxShare` (`extensions/share/FerryxShare.entitlements`)
  - `FerryxActivity` (`extensions/activity/FerryxActivity.entitlements`)
- **Build & Signing Scripts**:
  - `mobile/package.json:6-13`: `tauri` (`bun scripts/tauri.mjs`), `android:init` (`bun scripts/init-android.mjs`), `ios:init` (`bun scripts/init-ios.mjs`), `icons` (`bun scripts/icons.mjs`).
  - `mobile/scripts/init-ios.mjs:44-106`: Patches `ferryx-mobile_iOS.entitlements` (adds `aps-environment`, `com.apple.security.application-groups`, optional CarPlay entitlement when `FERRYX_CARPLAY=1`), `Info.plist`, and `FerryxNotify.entitlements`.
  - `mobile/scripts/box-build.sh:78-83`, `mobile/scripts/box-release.sh:150`, `mobile/scripts/box-unsigned.sh:25`, `mobile/scripts/box-device.sh`, `mobile/scripts/box-upload.sh`: XenoBox iOS build, device install, unsigned archive, and TestFlight upload scripts.

### 2. Tauri Plugins & Capabilities
Registered in `mobile/src-tauri/src/lib.rs:47-50` and `mobile/src-tauri/capabilities/mobile.json:7-17`:
- `tauri_plugin_barcode_scanner` (`mobile/src-tauri/src/lib.rs:47`): `barcode-scanner:allow-scan`, `allow-cancel`, `allow-check-permissions`, `allow-request-permissions` (QR code scanning for mail decision sync recovery).
- `tauri_plugin_opener` (`mobile/src-tauri/src/lib.rs:49`): `opener:allow-open-url` scoped to `https://*` and `mailto:*` (`mobile/src-tauri/capabilities/mobile.json:14-16`).
- `mail::inbound::plugin()` (`mobile/src-tauri/src/lib.rs:50`): Handles inbound mail intents/links.
- Custom URI scheme protocol `ferryx-mail` (`mobile/src-tauri/src/lib.rs:52-61`): Serves per-launch token to `APP_ORIGIN` (and `dev_url` in dev).

### 3. Registered Tauri Commands (`mobile/src-tauri/src/lib.rs:88-147`) & JS Callers

| Command | Rust Module (`mobile/src-tauri/src/`) | Purpose | JS Caller (`ui/src/`) |
|---|---|---|---|
| `share_text_file` | `share.rs` (`lib.rs:89`) | Export transcript/text via iOS share sheet or Android save dialog | `ui/src/lib/tauri.ts:941` |
| `request_push_permission` | `apns.rs` (`lib.rs:90`) | Request APNs permission & return `{ token, sandbox }` | `ui/src/remote/RemoteApp.tsx:10080` (comment/call) |
| `cmd_mobile_ensure_push_seal_key` | `apns.rs` (`lib.rs:91`) | Ensure E2EE push seal key exists in Keychain/Keystore | UNVERIFIED (not found in `ui/src/remote/` grep) |
| `cmd_mobile_reset_push_seq_ledger` | `apns.rs` (`lib.rs:92`) | Reset push replay-protection sequence ledger for a grant | UNVERIFIED (not found in `ui/src/remote/` grep) |
| `take_pending_notification_url` | `apns.rs` (`lib.rs:93`) | Drain cold-launch notification tap deep-link URL | `ui/src/remote/decisionDeepLink.ts:210` |
| `get_screen_captured` | `apns.rs` (`lib.rs:94`) | Query iOS screen capture/recording state | `ui/src/remote/panelPresence.ts:47` |
| `get_client_attach_public_key` | `attach_bridge.rs` (`lib.rs:95`) | Return client Noise IK attach public key | UNVERIFIED (not found in `ui/src/remote/` grep) |
| `native_direct_probe` | `attach_bridge.rs` (`lib.rs:96`) | Native direct-route QUIC/Noise IK probe | `ui/src/remote/attachTunnel.ts:1625` |
| `clear_machine_attach_pin` | `attach_bridge.rs` (`lib.rs:97`) | Clear pinned machine attach key | `ui/src/remote/accountSession.ts:731` |
| `preview_start` | `preview_proxy.rs` (`lib.rs:98`) | Start loopback `127.0.0.1:0` dev-server preview proxy over Noise IK | `ui/src/remote/MobileDevPreviewSheet.tsx:203` |
| `preview_stop` | `preview_proxy.rs` (`lib.rs:99`) | Stop a preview proxy by `siteId` | `ui/src/remote/MobileDevPreviewSheet.tsx:155,220,224` |
| `preview_stop_all` | `preview_proxy.rs` (`lib.rs:100`) | Stop all active preview proxies | UNVERIFIED |
| `preview_list` | `preview_proxy.rs` (`lib.rs:101`) | List active preview proxies | UNVERIFIED |
| `preview_supply_ticket` | `preview_proxy.rs` (`lib.rs:102`) | Supply socket ticket to preview proxy | `ui/src/remote/MobileDevPreviewSheet.tsx:167` |
| `media_stream_start` | `media_proxy.rs` (`lib.rs:103`) | Start loopback E2E media stream proxy | `ui/src/remote/RemoteApp.tsx:9265` |
| `media_stream_stop` | `media_proxy.rs` (`lib.rs:104`) | Stop loopback E2E media stream proxy | `ui/src/remote/RemoteApp.tsx:9284` |
| `secret_list_names` | `biometric/mod.rs` (`lib.rs:105`) | List saved biometric secret names | `ui/src/remote/secretSeal.ts:285` |
| `secret_save` | `biometric/mod.rs` (`lib.rs:106`) | Save secret in native biometric store | `ui/src/remote/secretSeal.ts:286` |
| `secret_delete` | `biometric/mod.rs` (`lib.rs:107`) | Delete secret from native biometric store | `ui/src/remote/secretSeal.ts:287` |
| `secret_approve_and_seal` | `biometric/mod.rs` (`lib.rs:108`) | Biometric unlock & seal secret (X25519+HKDF-SHA256+XChaCha20-Poly1305) | `ui/src/remote/secretSeal.ts:294` |
| `vault_approver_create` | `biometric/approver.rs` (`lib.rs:109`) | Create Ed25519 vault approver keypair | `ui/src/remote/vault/phoneApproverApi.ts:48` |
| `vault_approver_sign` | `biometric/approver.rs` (`lib.rs:110`) | Sign vault approval attestation with biometric | `ui/src/remote/vault/phoneApproverApi.ts:83` |
| `write_carplay_credentials` | `carplay_credentials.rs` (`lib.rs:111`) | Write CarPlay credentials JSON | UNVERIFIED (superseded by `sync_car_credentials`?) |
| `clear_carplay_credentials` | `carplay_credentials.rs` (`lib.rs:112`) | Clear CarPlay credentials JSON | UNVERIFIED |
| `sync_car_credentials` | `car_bridge/mod.rs` (`lib.rs:113`) | Sync credentials to CarPlay / Android Auto | `ui/src/remote/accountSession.ts:695` |
| `clear_car_credentials` | `car_bridge/mod.rs` (`lib.rs:114`) | Clear CarPlay / Android Auto credentials | `ui/src/remote/accountSession.ts:703` |
| `native_live_audio_start` | `car_bridge/mod.rs` (`lib.rs:115`) | Start native full-duplex live voice audio | `ui/src/lib/liveVoiceClient.ts:1010` |
| `native_live_audio_barge_in` | `car_bridge/mod.rs` (`lib.rs:116`) | Barge-in / cut playback on native live audio | `ui/src/lib/liveVoiceClient.ts:1055` |
| `native_live_audio_set_muted` | `car_bridge/mod.rs` (`lib.rs:117`) | Mute/unmute native live audio mic | `ui/src/lib/liveVoiceClient.ts:1061` |
| `native_live_audio_stop` | `car_bridge/mod.rs` (`lib.rs:118`) | Stop native live audio session | `ui/src/lib/liveVoiceClient.ts:1031,1067` |
| `trigger_haptic` | `haptics.rs` (`lib.rs:119`) | Trigger native haptic feedback | `ui/src/remote/haptics.ts:48` |
| `cmd_mail_call` | `mail/commands.rs:333` (`lib.rs:120`) | RPC call to phone's native mail engine | `ui/src/mail/__tests__/mobileMailTransport.test.ts:76` |
| `cmd_mail_take_inbound` | `mail/inbound.rs:200` (`lib.rs:121`) | Drain inbound mailto/share intents | `ui/src/mail/__tests__/mobileMailTransport.test.ts:66` |
| `cmd_mail_status` | `mail/commands.rs:343` (`lib.rs:122`) | Get mail engine status | `ui/src/mail/` (transport) |
| `cmd_mail_subscribe` | `mail/commands.rs:360` (`lib.rs:123`) | Subscribe to mail engine events | `ui/src/mail/__tests__/mobileMailTransport.test.ts:106` |
| `cmd_mail_unsubscribe` | `mail/commands.rs:372` (`lib.rs:124`) | Unsubscribe from mail engine events | `ui/src/mail/__tests__/mobileMailTransport.test.ts:114` |
| `cmd_mail_open_attachment` | `mail/commands.rs:395` (`lib.rs:125`) | Open mail attachment | `ui/src/mail/__tests__/mobileMailTransport.test.ts:141` |
| `cmd_mail_save_attachment` | `mail/commands.rs:413` (`lib.rs:126`) | Save mail attachment | `ui/src/mail/__tests__/mobileMailTransport.test.ts:141` |
| `cmd_mail_share_attachment` | `mail/commands.rs:430` (`lib.rs:127`) | Share mail attachment | `ui/src/mail/` |
| `cmd_mail_read_attachment` | `mail/commands.rs:448` (`lib.rs:128`) | Read mail attachment bytes | `ui/src/mail/` |
| `cmd_mail_reset` | `mail/commands.rs:466` (`lib.rs:129`) | Reset mail engine state | `ui/src/mail/` |
| `cmd_mail_notice_sync` | `mail/notices.rs:143` (`lib.rs:130`) | Sync scheduled mail notices | `ui/src/mail/__tests__/mobileMailTransport.test.ts:60` |
| `cmd_mail_notice_outbox_text` | `mail/notices.rs:164` (`lib.rs:131`) | Get mail notice outbox text | `ui/src/mail/` |
| `cmd_mail_oauth_start` | `mail/oauth.rs:421` (`lib.rs:132`) | Start mail OAuth flow (`ASWebAuthenticationSession` / Android Custom Tab) | `ui/src/mail/__tests__/mobileMailTransport.test.ts:154` |
| `cmd_mail_oauth_cancel` | `mail/oauth.rs:470` (`lib.rs:133`) | Cancel in-flight mail OAuth | `ui/src/mail/` |
| `cmd_mail_google_id_token` | `mail/oauth.rs:519` (`lib.rs:134`) | Get Google ID token | `ui/src/mail/` |
| `cmd_mail_graph_alerts_consent` | `mail/oauth.rs:495` (`lib.rs:135`) | Request Microsoft Graph alerts consent | `ui/src/mail/` |
| `cmd_mail_alerts_attention` | `mail/alerts/watches.rs:682` (`lib.rs:136`) | Fetch mail attention watches | `ui/src/mail/` |
| `cmd_mail_alerts_host_select` | `mail/alerts/hosts.rs:187` (`lib.rs:137`) | Select host for mail alerts | `ui/src/mail/` |
| `cmd_mail_alerts_host_remove` | `mail/alerts/hosts.rs:215` (`lib.rs:138`) | Remove host from mail alerts | `ui/src/mail/` |
| `cmd_mail_alerts_delivery` | `mail/delivery.rs:83` (`lib.rs:139`) | Check/report mail alert delivery | `ui/src/mail/` |
| `cmd_mail_oauth_take_failure` | `mail/oauth.rs:460` (`lib.rs:140`) | Drain OAuth failure state | `ui/src/mail/__tests__/mobileMailTransport.test.ts:166` |
| `cmd_mail_push_enable` | `push/mod.rs` (`lib.rs:141`) | Enable push for mail | `ui/src/mail/` |
| `cmd_mail_alert_overview` | `mail/alerts/settings.rs:521` (`lib.rs:142`) | Get mail alert settings overview | `ui/src/mail/` |
| `cmd_mail_alert_set` | `mail/alerts/settings.rs:540` (`lib.rs:143`) | Set mail alert rule | `ui/src/mail/` |
| `cmd_mail_alert_computer` | `mail/alerts/settings.rs:572` (`lib.rs:144`) | Configure mail alert computer | `ui/src/mail/` |
| `cmd_mail_alert_fast` | `mail/alerts/fast.rs:493` (`lib.rs:145`) | Configure fast mail alerts (seals password to watcher pubkey) | `ui/src/mail/` |
| `cmd_mail_alert_open_settings` | `mail/alerts/system.rs:154` (`lib.rs:146`) | Open OS notification settings | `ui/src/mail/` |

### 4. iOS & Android Entitlements, Permissions, Deep Links & Services
- **iOS Entitlements**:
  - Main app (`mobile/scripts/ios-patches.mjs:188-205`): `aps-environment` (`development` in debug, `production` in App Store/TestFlight), `com.apple.security.application-groups` (`group.com.ferryx.mobile`), optional `com.apple.developer.carplay-voice-based-conversation` when `FERRYX_CARPLAY=1` (`mobile/scripts/init-ios.mjs:44,93`).
  - `FerryxNotify.entitlements`: `com.apple.security.application-groups` = `group.com.ferryx.mobile`, `keychain-access-groups` = `$(AppIdentifierPrefix)com.ferryx.mobile.push-seal`.
  - `FerryxShare.entitlements` & `FerryxActivity.entitlements`: `com.apple.security.application-groups` = `group.com.ferryx.mobile`, `keychain-access-groups` = `$(AppIdentifierPrefix)com.ferryx.mobile`.
- **iOS Info.plist Permissions & Schemes** (`mobile/scripts/ios-patches.mjs:85,94,117,136`):
  - `NSMicrophoneUsageDescription`: "Talk to the supervisor by voice."
  - `NSCameraUsageDescription`: "Scan the recovery code of mail sync."
  - `ITSAppUsesNonExemptEncryption`: `false`
  - `CFBundleURLSchemes`: `ferryx`, `mailto`
  - `UIBackgroundModes`: periodic refresh, `audio` (CarPlay Live Voice).
- **Android Permissions, Services & Schemes**:
  - `POST_NOTIFICATIONS`, `POST_PROMOTED_NOTIFICATIONS` (`mobile/scripts/android-patches.mjs:540,548`), `RECEIVE_BOOT_COMPLETED` (`mobile/scripts/android-mail-notice.mjs:37`).
  - URL schemes: `msauth://com.ferryx.mobile` (`MailAuthRedirectActivity.kt:18`, `android-patches.mjs:581`), `mailto:` (`ShareReceiveActivity.kt:30`, `android-patches.mjs:609,614`).
  - Services: `FerryxMessagingService` (FCM), `MailSyncWork` / `MailPeriodicWork` (WorkManager), `FerryxCarAppService` & `LiveVoiceForegroundService` (Android Auto).
- **Push Flow (APNs/FCM, E2EE & Sequence Ledger)**:
  - APNs token is 32 bytes -> 64 lowercase hex chars (`apns.rs:76-84`); `sandbox` boolean is derived from `FERRYX_APNS_SANDBOX` or `cfg!(debug_assertions)` (`apns.rs:96-100`).
  - E2EE sealed push (`push_seal.rs:1-53`, `SealedPush.swift`, `PushPayloadDecoder.kt`): AES-256-GCM with HKDF-SHA256 (`info = b"ferryx-push-seal-v1"`), `MAX_SEALED_BYTES = 2048`, canonical binary AAD `(v, grant, id, kind, seq, structural_key)`, and `SeqLedger` (`push/seq-ledger.json` in App Group, `MAX_RECENT_IDS = 128`) for replay protection.
- **OTA / Update**: No OTA/CodePush mechanism found in `mobile/` (UNVERIFIED).

---

## (B) How the Phone Reaches Computers

### 1. HTTP Routes & WebSocket Endpoints Used by `ui/src/remote/`
- **Account / Relay Origin**:
  - `GET /api/account/v1/health` (`accountSession.ts:805`)
  - Account-proxied WebSocket: `openAccountWebSocket(..., pathAndQuery: "/api/v1/events")` (`RemoteApp.tsx:5810`)
- **Host Gateway / Tunnel Routes** (via `transport.fetchLike` or `remoteFetch`):
  - `GET /api/v1/health` (`RemoteApp.tsx:5846`)
  - `GET /api/v1/capabilities` (`RemoteApp.tsx:1546,1553`, `accountSession.ts:2008`)
  - `POST /api/v1/pair/exchange` (`accountSession.ts:1303`)
  - `POST /api/v1/socket-ticket` (`phoneMachineTools.tsx:20`)
  - `GET/POST /api/v1/sessions` (`RemoteApp.tsx:1648,3274,4599,4780,4972,8615`)
  - `GET /api/v1/workspace/state` (`RemoteApp.tsx:3242,3830,5342`)
  - `GET /api/v1/workspace/projects` (`?scope=auto`, `?scope=desktopLocal`) (`RemoteApp.tsx:3621-3646`, `remoteSidebarSource.ts:219-239`)
  - `POST /api/v1/workspace/select` (`RemoteApp.tsx:5090,5199`)
  - `GET/DELETE /api/v1/workspace/worktrees`, `/api/v1/workspace/ssh-worktrees` (`RemoteWorktreeDeleteSheet.tsx:12,14`)
  - `POST /api/v1/workspace/worktree-file-read` (`RemoteFileViewerSheet.tsx:61`)
  - `POST /api/v1/workspace/worktree-file-stream-open`, `GET /api/v1/workspace/worktree-file-stream/:id` (`remoteFileRead.ts:10-11`)
  - `POST /api/v1/agent-history/search`, `POST /api/v1/agent-history/read` (`RemoteSearchSheet.tsx:35-36`)
  - `GET/POST /api/v1/reference-chat/*` (`chat/referenceTypes.ts:29`)
  - `GET/POST /api/v1/browser/sessions`, `/api/v1/browser/engine`, `/api/v1/browser/engine/install` (`headlessBrowserApi.ts:104,131,203`)
  - `POST /api/v1/push/panel-presence` (`panelPresence.ts:63`)
  - `GET /api/v1/resources`, `GET /api/v1/agent-accounts`, `POST /api/v1/agent-accounts/toggle` (`phoneMachineTools.tsx:17-19`)
  - `POST /api/v1/mail/watcher`, `/api/v1/mail/call`, `/api/v1/mail/status`, `WS /api/v1/mail/events` (`remoteMailTransport.ts:105,130,165,191-192`)
  - `WS /api/v1/events` (`RemoteApp.tsx:4338,4341,5810`)
  - `WS /api/v1/terminal/:sessionId` (`accountSession.ts:1800`, `RemoteTerminal.tsx:2667`)
  - `TCP /api/v1/tunnel/tcp/preview` (`MobileDevPreviewSheet.tsx:16`, `lib.rs:5`)

### 2. Cryptography, Transport & Rust vs. TypeScript Binding Options
- **Where it lives**:
  - `crates/ferryx-paired-host` (`src/lib.rs:1-20`): Direct QUIC path (`direct/*`), UDP hole punching (`direct/punch.rs`), STUN (`direct/stun.rs`), path selection (`path_select.rs`), relay mux (`relay_mux.rs`), resume link (`resume_link.rs`).
  - `crates/ferryx-remote-relay-client` (`src/lib.rs:1-40`): Desktop daemon reverse tunnel client (`/tunnel/control`, `/tunnel/data/:session_id`, `home_channel.rs`).
  - `crates/ferryx-attach-core`: Noise IK attach transport shared between desktop and mobile (`mobile/src-tauri/Cargo.toml:37`). Used by `attach_bridge.rs` (native direct probe) and `preview_proxy.rs` (loopback dev-server preview).
  - TypeScript (`ui/src/remote/noisePrimitives.ts`, `attachTunnel.ts`, `relayE2E.ts`, `webrtcCarrier.ts`): WebSocket-based Noise IK tunnel and WebRTC data-channel carrier in JS.
- **React Native Binding Strategy**:
  - **Expose via Rust (UniFFI / JSI)**: `ferryx-attach-core`, `ferryx-paired-host` (direct QUIC/UDP punching), `push_seal`, `biometric` sealing/Ed25519 approver, `ferryx-mail-core` — because React Native has no native QUIC/raw-UDP or hardware-backed Noise IK/Ed25519/Keychain-group integration in JS.
  - **Keep in TypeScript**: High-level HTTP/WS JSON state machines (`RemoteApp`, `accountSession`, `remoteSidebarSource`, `terminalGridProtocol`).

---

## (C) Terminal Output Path & `libghostty-vt` on iOS/Android

- **Current Phone Terminal Path**:
  - `RemoteTerminal.tsx:2323-2370` receives `grid` (`FullGridFrame`) and `gridDiff` (`GridDiffFrame`) JSON frames over `WS /api/v1/terminal/:sessionId`, parsed by `parseGridFrame` and applied via `applyGridFrame` (`ui/src/remote/terminalGridProtocol.ts:1-51`).
  - It does **not** run `libghostty-vt` on the phone; the desktop daemon's `ScreenMirror` parses PTY output with `libghostty-vt` and streams grid frames.
- **`libghostty-vt` on iOS/Android (`crates/ferryx-native-vt`)**:
  - `crates/ferryx-native-vt/src/lib.rs:1`: Headless `libghostty-vt` terminal engine without GPU/window dependencies.
  - `crates/ferryx-native-vt/Cargo.toml:18-19`: Delegates building/linking `ghostty-vt` to `crates/ferryx-vt`.
  - `crates/ferryx-vt/build.rs`: No iOS/Android target handling found in `git grep` (UNVERIFIED beyond `build.rs` grep). Compiling `libghostty-vt` (Zig 0.17.0) for `aarch64-apple-ios` / `aarch64-linux-android` is possible in principle but not currently wired in `mobile/`.

---

## (D) Data Preserved Across In-Place App Upgrade

1. **iOS Keychain / Android Keystore**:
   - Push seal keys: Service `com.ferryx.mobile.push-seal`, access group `<TeamID>.com.ferryx.mobile.push-seal`, accounts `master-key-v1` and `seal-key:<grant>` (`push_seal.rs:39-52`, `SealedPush.swift:16-20`).
   - Biometric secrets & Ed25519 vault approver key (`mobile/src-tauri/src/biometric/`).
2. **iOS App Group Container (`group.com.ferryx.mobile`)**:
   - `push/seq-ledger.json` (`SealedPush.swift:22`)
   - `share-inbox/` (`SealedPush.swift:23`)
   - `intent-actions/` (`SealedPush.swift:24`)
   - `carplay-credentials.json` (`CarPlayPanel.swift:19`)
3. **`localStorage` Keys (`ui/src/remote/`)**:
   - `ferryx.account.identity` (`accountSession.ts:554`)
   - `ferryx.account.origin` (`accountSession.ts:750`)
   - `ferryx.account.tokenOrigin` (`accountSession.ts:751`)
   - `ferryx.account.entitlement` (`accountSession.ts:101`)
   - `ferryx.account.sessionExpiredOrigin` (`accountSession.ts:477`)
   - `ferryx.account.origin.probe` (`accountSession.ts:803`)
   - `ferryx.account.machine_attach_key_pin.<machineId>` (`accountSession.ts:1200`, `secretSeal.ts:217`)
   - `ferryx.account.preferred_session.v2.<origin>.<scope>.<machineId>.<workspaceId>.<slug>` (`accountSession.ts:2283`)
   - `ferryx.account.last_target.v2.<origin>.<scope>` (`accountSession.ts:2517`)
   - `ferryx.account.cache_migration.<hash>` (`accountSession.ts:2188`)
   - `ferryx.vaultApprover` (`vault/phoneApproverApi.ts:8`)
   - `ferryx.mobile.preferredHarness.v1`, `ferryx.mobile.preferredEffort.v1`, `ferryx.mobile.preferredPermissionMode.v1` (`RemoteApp.tsx:8215,8226,8235`)
4. **Push Registration**:
   - APNs device token (64-char hex) + `sandbox` flag; FCM registration token.
