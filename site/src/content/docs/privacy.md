---
title: Ferryx Privacy Declaration
description: "How Ferryx handles data: local-first storage, remote gateway traffic, pairing tokens, region-aware website analytics, and zero desktop telemetry."
lastUpdated: 2026-12-26
prev: false
next: false
---

This declaration explains how Ferryx handles your data, based on the implementation in the desktop application, remote gateway, and project website.

## Local-first operation

Ferryx stores your data on your own machine. Local terminal sessions, workspaces, Git worktree configurations, and application preferences remain stored on disk. When you connect to remote SSH hosts, workspace files and command execution remain on the remote host (`crates/ferryx-terminal-runtime/src/remote.rs:169-240`).

Local state lives in predictable paths:

- **Session and workspace layout:** The background daemon persists running sessions to disk:
  - Linux checks `$XDG_DATA_HOME/rorca/session_state.json` first, falling back to `~/.local/share/rorca/session_state.json` (`crates/ferryx-foundation/src/runtime_paths.rs:344-401`). If neither base resolves, it composes `~/.rorca/rorca/session_state.json` (`:360,399-401`) or writes to the runtime directory (`:368-375`). Development builds use `rorca-dev` or `session_state.dev.json` (`:365,373`).
  - macOS defaults to `~/Library/Application Support/rorca/session_state.json` (`crates/ferryx-foundation/src/runtime_paths.rs:383-386`).
  - Windows defaults to `%APPDATA%\rorca\session_state.json` (`crates/ferryx-foundation/src/runtime_paths.rs:387-390`).
  - You can override the session directory using `FERRYX_SESSION_DIR` (`crates/ferryx-foundation/src/runtime_paths.rs:12-16`).
- **Interface preferences:** Saved sidebar visibility, active workspace selections, and terminal font settings stay in webview or browser `localStorage` (`ui/src/App.tsx:2826`, `ui/src/lib/terminalSettings.ts:90-107,313-320`).
- **Browsing history:** Embedded browser tabs record visited URLs locally in application storage only when `rememberBrowsingHistory` is enabled (`ui/src/lib/browserHistory.ts:15-20,66-98`). You can toggle this setting off or clear the history list at any time (`ui/src/components/settings/BrowserSection.tsx:239-242`). Clearing this list doesn't erase webview cookies or external site profile data.
- **SSH connections:** Configured SSH hosts live in the platform application data directory under `com.ferryx.app/ssh_hosts.json` (`src-tauri/src/ipc/ssh.rs:73-86`, `crates/ferryx-foundation/src/runtime_paths.rs:469-481`), or under `FERRYX_DATA_DIR/ssh_hosts.json` if set. On Linux, this resolves to `$XDG_DATA_HOME/com.ferryx.app` or `~/.local/share/com.ferryx.app`.
- **Runtime files:** On Unix, the runtime directory (`/tmp/ferryx-<UID>`, with `/tmp/rorca-<UID>` legacy compatibility) resolves from the process real UID via POSIX `libc::getuid` (`crates/ferryx-foundation/src/runtime_paths.rs:164-175,557-564`), created with 0700 permissions (`:571-605`). The canonical daemon socket (`daemon.sock`) is validated and secured with 0600 permissions (`crates/ferryx-daemon/src/daemon/server/serve_loop.rs:1532-1536`). Unix agent sockets (`agent-state.sock`) apply best-effort 0600 permissions without halting startup on error (`crates/ferryx-daemon/src/daemon/server/agent_ingress.rs:1337-1370`). Windows builds bind a loopback TCP listener and record the port in `daemon.port` (`crates/ferryx-foundation/src/runtime_paths.rs:205-229`, `crates/ferryx-daemon/src/daemon/server/serve_loop.rs:1508-1529`). These permissions restrict access to your local user account against unprivileged local users, without preventing root or administrative access.

- **Diagnostic logs:** In headless daemon mode, agent activity release reasons (`manual_reset`, `foreground_agent_to_shell`) are recorded to a bounded local log file at `~/.ferryx/logs/daemon.log` or `$FERRYX_DATA_DIR/logs/daemon.log` (`crates/ferryx-foundation/src/logging.rs:15-20,104-112,329-435`). This log is created with 0600 permissions, bounded to a maximum of 1 MiB (truncating oldest records when exceeded), and fed through a non-blocking 256-record queue. It records only session identifiers, previous activity states, and release triggers without logging terminal output or command history.

Terminal output stays in an in-memory ring buffer with a default capacity of 512 KiB per session (`crates/ferryx-terminal/src/output_hub.rs:15`). Monotonic sequence numbers let reattaching clients catch up on retained chunks without writing raw terminal streams to persistent logs (`crates/ferryx-daemon/src/daemon/server/stream_pump.rs:845-895`). Chunks evicted past the buffer capacity can't be replayed, and this in-memory buffer doesn't prevent running tools or agents from keeping their own logs.

## Zero desktop telemetry

The desktop application and the project website are separate: the sections below describe the app, and [Website analytics](#website-analytics) describes the site. The desktop app contains no analytics of any kind, and nothing on the website changes that.

Inspecting `src-tauri` and `ui` source code confirms the absence of desktop analytics tooling:

- Product dependency manifests contain no metrics SDKs such as Sentry, PostHog, or Google Analytics (`src-tauri/Cargo.toml:58-177`, `ui/package.json:13-55`).
- The desktop shell Content Security Policy permits local dev endpoints, internal IPC, and hardcoded `ferryx.dev` relay domains (`src-tauri/tauri.conf.json:30`). It doesn't dynamically adapt to arbitrary custom relays, nor does it govern native Rust requests or external webviews.
- Software update checks: In native desktop builds, Ferryx periodically queries GitHub release metadata on startup and on an hourly schedule (`ui/src/App.tsx:260-262`, `ui/src/lib/updater.ts:54-63,154-178`). When an update is downloaded, the updater verifies the artifact signature against the configured public key (`src-tauri/tauri.conf.json:34-40`, `ui/src/lib/updater.ts:108-134`). Builds running from `WindowsApps` paths skip these updater checks (`src-tauri/src/ipc/updater.rs:66-82`), leaving delivery to the Microsoft Store.

## Website analytics

This section covers `https://ferryx.dev` only. The desktop application is unaffected by every choice described here and sends no analytics either way.

The website uses Google Analytics 4. Whether it asks first depends on where you visit from:

- **EEA, United Kingdom and Switzerland: off until you choose.** The site's Cloudflare Worker reads the country Cloudflare assigns to the request and marks the page (`site/worker.js`, `site/src/lib/consentRegion.ts`). For these countries, and whenever the country is missing or unknown, the page shows the consent choice and nothing else: no Google script is requested, no `dataLayer` is created, and nothing is written to `localStorage` before you press a button. The country is used only to pick this behaviour and is not stored.
- **Everywhere else: on by default, with an opt-out.** Google Analytics loads when the page opens. The "Analytics choice" button at the end of every page lets you decline, and a refusal is remembered on later visits.
- **Equal choice, reversible:** "Allow analytics" and "Decline analytics" are the same control with the same styling and size. Your answer is stored under `ferryx.site.analytics-consent` in `localStorage`, and an "Analytics choice" button at the end of every page reopens the panel so you can change your mind. Withdrawing consent sets `ga-disable-<measurement id>` and sends a `denied` consent update, which stops further measurement for the page (`site/src/lib/analyticsRuntime.ts:186-220`).
- **Declining costs you nothing:** Every part of the site behaves identically with analytics declined.
- **Builds without an ID measure nothing:** The tag only exists when the site is built with a valid `PUBLIC_GA_MEASUREMENT_ID` (format `G-XXXXXXXXXX`). Local development builds, forks, and previews without that variable ship no consent panel and make no Google requests (`site/src/lib/analytics.ts:53-56`, `site/src/components/SiteAnalytics.astro:11-13,112-119`).

When analytics is active, the site records:

- **`page_view`:** Sent once per page load, replacing the automatic page view so the reported URL can be sanitized first (`site/src/lib/analyticsRuntime.ts:161-184`).
- **`download_click`:** Sent when you click a release artifact link (including `.dmg`, `.exe`, `.AppImage`, `.deb`, and versioned `ferryx-cli` artifacts), with the parameters `platform`, `asset_id`, `destination`, and `link_location` (`site/src/lib/analytics.ts`). The classifier also recognises Microsoft Store links, but the current menu offers the GitHub Windows installer, not a Store listing. Opening the GitHub releases listing page is not recorded as a download.

What is deliberately not collected:

- **URL query strings:** Before any measurement is sent, the page URL is rebuilt with only the campaign parameters `utm_source`, `utm_medium`, `utm_campaign`, `utm_term`, `utm_content`, and `utm_id`. Every other query parameter is discarded, so search terms, e-mail addresses, or tokens that ride along in a link never reach Google (`site/src/lib/analytics.ts:19-26,88-104`).
- **Advertising and cross-site signals:** Consent defaults deny `ad_storage`, `ad_user_data`, `ad_personalization`, and `analytics_storage`; activating analytics grants `analytics_storage` only. The tag is configured with `allow_google_signals: false` and `allow_ad_personalization_signals: false` (`site/src/lib/analyticsRuntime.ts:152-176`).
- **Outbound link rewriting:** Download links are never rewritten with tracking parameters; the URL you click is the URL in the page.

Google Analytics receives the request metadata any web request carries, including your IP address, which Google uses for coarse geolocation before discarding it, and a first-party cookie identifier set when analytics is active (after you accept in the regions listed above, on arrival elsewhere). Clearing site data for `ferryx.dev` removes both the cookie and your stored choice.

The site is served by Cloudflare, which reports aggregate request, page-view and visitor counts for the domain from its own edge logs. Cloudflare also adds its Web Analytics script to every page at the edge. It measures page views, visits, referrers, countries and page-load timing for every visitor, sets no cookie, stores nothing on your device, and keeps no identifier that follows you between visits.

A self-hosted, cookieless analytics script is also supported for forks: it renders only when both `PUBLIC_ANALYTICS_SRC` and `PUBLIC_ANALYTICS_DOMAIN` build environment variables are set (`site/src/components/SiteAnalytics.astro:106-110`). Neither variable is required by, nor related to, the Google Analytics path above.

Search engine verification meta tags (`google-site-verification`, `msvalidate.01`) render only when `PUBLIC_GSC_VERIFICATION` or `PUBLIC_BING_VERIFICATION` are set at build time (`site/src/components/SiteAnalytics.astro:104-105`). They are static ownership tokens and collect nothing.

## Remote gateway and network modes

Remote access lets you monitor or control terminal sessions from another device. The gateway starts Off by default (`crates/ferryx-remote-core/src/state.rs:40-48`). You enable it through network configuration. Persisted non-Off configuration restores automatically when the daemon starts (`crates/ferryx-daemon/src/daemon/server/serve_loop.rs:1748-1767`).

Four network modes determine connection behavior:

- **Off:** The gateway shuts down its listener and aborts active relay tasks (`crates/ferryx-remote-gateway/src/remote/server/gateway_listener.rs:432-434`, `crates/ferryx-daemon/src/daemon/server/remote_gateway.rs:610-617,647-654`). Turning off the gateway stops remote listening, but it doesn't block independent outbound client traffic such as SSH sessions, embedded browser tabs, or background updater queries.
- **LocalNetwork:** Ferryx binds port 43821 on loopback and a selected network interface (`crates/ferryx-remote-gateway/src/remote/server/gateway_listener.rs:425-565`, `crates/ferryx-remote-gateway/src/remote/state.rs:654-665`). Resolution prefers a usable route-probe address, which can be public even when another interface has a private address. Paired devices can access protected session endpoints, while health, UI assets, and pair exchange routes remain unauthenticated (`crates/ferryx-remote-gateway/src/remote/server/device_pairing.rs:234-260`, `crates/ferryx-remote-gateway/src/remote/server.rs:163,200`). Direct connections use plain HTTP and WebSockets over TCP (`crates/ferryx-remote-gateway/src/remote/server/gateway_listener.rs:306-350`).
- **Tailscale:** The daemon binds port 43821 to loopback and any interface address matching the CGNAT range `100.64.0.0/10` (`crates/ferryx-remote-gateway/src/remote/state.rs:60-63,667-672`, `crates/ferryx-remote-gateway/src/remote/server/gateway_listener.rs:514-565`). Restricting access relies on network firewall rules and Tailscale ACLs. WireGuard transport encryption is handled by Tailscale, not Ferryx TLS.
- **Relay:** The daemon opens an outbound WebSocket to a relay server, defaulting to `https://relay.ferryx.dev` (`crates/ferryx-remote-core/src/relay_url.rs:1`, `crates/ferryx-remote-relay-client/src/lib.rs:1761-1815`). Connections use TLS encryption when directed to secure `https://` or `wss://` endpoints, while custom endpoints configured with `http://` or `ws://` run unencrypted.

The gateway listener never binds to the wildcard `0.0.0.0` address (`crates/ferryx-remote-gateway/src/remote/server/gateway_listener.rs:365-370,466-508`). Operators deploying a custom relay should set `relayUrl` in persisted `remote-config.json` (`crates/ferryx-remote-gateway/src/remote/server/gateway_listener.rs:438-451`) or via IPC (`src-tauri/src/ipc/remote.rs:335,353-354`) for deterministic restoration across restarts, because `FERRYX_RELAY_URL` is not read during startup restoration (it is only forwarded by the Linux supervisor allowlist at `crates/ferryx-daemon/src/daemon/supervisor_linux.rs:190`).

## What leaves your machine during remote access

Enabling remote access exposes specific workspace data to paired devices. Traffic through the default relay uses TLS (`crates/ferryx-remote-relay-client/src/lib.rs:1761-1815`). For direct LAN connections without a reverse proxy, the internal server listens on plain HTTP and WebSockets (`crates/ferryx-remote-gateway/src/remote/server/gateway_listener.rs:306-350`). Operators on untrusted networks should place a TLS-terminating proxy in front of the port.

Authorized remote clients receive:

- **Workspace metadata:** Project names, worktree branch labels, session identifiers, and optional titles (`crates/ferryx-reference-chat/src/protocol.rs:148-193`, `crates/ferryx-remote-gateway/src/remote/server/workspace_state.rs:606-660`). Process names are not sent as dedicated metadata fields.
- **Desktop context:** Identifiers for the active workspace, worktree, session, and tab, without a separate pane identifier (`crates/ferryx-daemon-client/src/remote/protocol.rs:64-80`).
- **Terminal output:** Live text, ANSI escape codes, snapshots, and recent chunk buffers from running sessions (`crates/ferryx-remote-gateway/src/remote/server/terminal_socket.rs:297-338`, `crates/ferryx-remote-gateway/src/remote/server/grid_socket.rs:350-375`).

Client permissions govern available actions:

- **Keystrokes and input:** Raw text chunks sent to active PTY processes require Control permission (`crates/ferryx-remote-gateway/src/remote/server/terminal_socket.rs:369-400`, `crates/ferryx-remote-gateway/src/remote/server/grid_socket.rs:481-515`).
- **Window geometry:** Terminal resize events require Control permission (`crates/ferryx-remote-gateway/src/remote/server/terminal_socket.rs:509-521`, `crates/ferryx-remote-gateway/src/remote/server/grid_socket.rs:637-656`).
- **Control signals:** Interrupt signals (VINTR byte 0x03) require Control permission (`crates/ferryx-remote-gateway/src/remote/server/terminal_socket.rs:523-528`, `crates/ferryx-remote-gateway/src/remote/server/grid_socket.rs:658-664`, `crates/ferryx-terminal/src/session.rs:2187-2189,2273`), directing SIGINT through the PTY line discipline to the foreground process group rather than guaranteeing child process termination.
- **Worktree actions:** Creating or removing Git worktrees requires Control permission (`crates/ferryx-remote-gateway/src/remote/server/workspace_selection.rs:188-193,234-239`).

Clients paired with View permission have input keystrokes and resize commands discarded (`crates/ferryx-remote-gateway/src/remote/server/terminal_socket.rs:369-400,509-521`, `crates/ferryx-remote-gateway/src/remote/server/grid_socket.rs:481-515,637-656`), while still being able to revoke their own tokens (`crates/ferryx-remote-gateway/src/remote/server/device_pairing.rs:369-374`). The gateway HTTP router exposes routes for session streaming and metadata without endpoints for repository tree browsing (`crates/ferryx-remote-gateway/src/remote/server.rs:144-790`), though Control sessions can execute arbitrary shell commands inside terminals.

Mail alerts are described under [Ferryx Mail](#ferryx-mail). The iOS app can register its Apple Push Notification service (APNs) device token with a paired host, which stores it on the host (`src-tauri/src/remote/push.rs`). Only when the host owner configures an Apple push key does the host send notifications through Apple's push service.

## Grants, tokens, and credentials

Pairing authorizes access to protected session endpoints (`crates/ferryx-remote-gateway/src/remote/server/device_pairing.rs:82-92`, `crates/ferryx-remote-gateway/src/remote/server.rs:144-790`). Public endpoints like health, static assets, and pair exchange do not require tokens (`crates/ferryx-remote-gateway/src/remote/server/device_pairing.rs:234-260`, `crates/ferryx-remote-gateway/src/remote/server.rs:163,200`), and pairing alone doesn't encrypt plain LAN transport.

Defensive layers protect pairing credentials:

- **Machine identity:** The host generates a unique machine UUID and an Ed25519 keypair lazily on the first pair exchange, identity lookup, or Relay startup (`crates/ferryx-foundation/src/remote_paths.rs:70-104`, `crates/ferryx-daemon/src/daemon/server/remote_gateway.rs:52-59`, `crates/ferryx-remote-gateway/src/remote/server/device_pairing.rs:255`, `crates/ferryx-remote-gateway/src/remote/server/gateway_listener.rs:464-472`). These reside in `identity.json`. Hostname discovery queries `PATH` with fallback to "Ferryx machine" (`crates/ferryx-foundation/src/remote_paths.rs:82-94`). Unix writes set 0700 parent and 0600 file permissions (`:384-436`), without retroactively updating permissions on read (`:70-80`). Windows relies on inherited filesystem ACLs.
- **Grants:** A machine is added with a single-use grant that the account service or an SSH login issues for one client key. The relay never sees the exchange. Unused grants are included in best-effort saves to `remote-auth.json`; expiry rejects use, but does not guarantee immediate disk erasure.
- **Rate limiting:** Failed pairing attempts are counted per connection source and in total (`crates/ferryx-remote-core/src/auth.rs:255-360`). After 5 failures from one source, or 50 overall, further attempts return HTTP 429 until every grant that was live during the window has expired, or, when none is live, until 60 seconds after the last counted failure. The counts are saved in `remote-auth.json` (`crates/ferryx-remote-core/src/auth.rs:1508-1522`), so restarting the daemon does not reset them; they are lost on a restart only when that file could not be written.
- **Device tokens:** Successful pairing mints a 64-character alphanumeric bearer token (`crates/ferryx-remote-core/src/auth.rs:140-146,845-885`). Approved devices and tokens are stored in `remote-auth.json` (`:1499-1536`). The mobile app stores its token in the app webview's `localStorage` (`ui/src/lib/remoteClient.ts:6-30`); the desktop app stores the tokens of its paired machines in `paired-hosts.v1.json`, in the credential directory described below (`crates/ferryx-paired-host-runtime/src/inventory.rs:15`).
- **Socket tickets:** Connecting to WebSockets can use a short-lived single-use ticket minted by an authenticated client (`crates/ferryx-remote-gateway/src/remote/server/device_pairing.rs:131-196`, `crates/ferryx-remote-gateway/src/remote/state.rs:826`), avoiding long-lived tokens in query strings.
- **Expiration and revocation:** Inactive devices expire after 30 days of inactivity (`crates/ferryx-foundation/src/remote_paths.rs:259`, `crates/ferryx-remote-core/src/auth.rs:928,990-1012`). Re-pairing an existing installation replaces and revokes its previous bearer tokens (`:789-803,849-866`). Revoking a device removes its tokens and signals its active WebSocket streams to terminate (`:1315-1346`, `crates/ferryx-remote-gateway/src/remote/server/events_socket.rs:75-85`, `crates/ferryx-remote-gateway/src/remote/server/terminal_socket.rs:35,165`).

Credential storage on Linux and macOS resolves under `~/.ferryx/remote/` (`crates/ferryx-cli/src/cli.rs:2914`, `crates/ferryx-foundation/src/remote_paths.rs:55`). Windows installations place credentials in `%LOCALAPPDATA%\Ferryx\remote\` or `%USERPROFILE%\.ferryx\remote\` (`crates/ferryx-cli/src/cli.rs:2905`, `crates/ferryx-foundation/src/remote_paths.rs:46-50`). Operators can override this directory using `FERRYX_DATA_DIR` (`crates/ferryx-cli/src/cli.rs:2899`, `crates/ferryx-foundation/src/remote_paths.rs:41`). Missing directories are created automatically on write (`:384-396`). Pairing state remains memory-only only when no per-user base directory can be resolved from the environment (`:37-60`), in which case the CLI returns an error if run without `FERRYX_DATA_DIR` (`crates/ferryx-cli/src/cli.rs:2918-2920`).

## External services and tools

Ferryx connects to external servers in several operational contexts:

- **Remote SSH sessions:** Outbound SSH connections connect to configured remote hosts (`crates/ferryx-terminal-runtime/src/remote.rs:226-240`).
- **Relay connections:** In Relay mode, the daemon establishes an outbound connection to the relay server (`crates/ferryx-remote-relay-client/src/lib.rs:1761-1815`).
- **Software updates:** Direct native desktop builds query GitHub release metadata on an hourly schedule (`src-tauri/tauri.conf.json:34-40`, `ui/src/App.tsx:260-262`, `ui/src/lib/updater.ts:54-63,154-178`). Executables running from `WindowsApps` paths skip updater checks (`src-tauri/src/ipc/updater.rs:66-82`), leaving updates to the Microsoft Store.
- **Coding agents:** CLI tools like Claude Code, Codex, or custom agents execute as terminal child processes or report status via local sockets (`crates/ferryx-daemon/src/daemon/server/agent_ingress.rs:1337-1405`). Their network traffic, credential use, and API communications depend on their own tooling and provider configurations.
- **Embedded web views:** Navigating to an external URL inside a browser tab loads assets from that site (`src-tauri/src/ipc/browser.rs:925-934`). Remote sites receive standard HTTP request details and set cookies under their own policies.

Setting the gateway mode to Off does not block SSH connections, external web views, or updater queries.

## Relay and account data

This section covers what the relay (`ferryx-relay`) and the account service it hosts keep on the operator's server, for example `relay.ferryx.dev`. If you never use Relay mode or a Ferryx account, none of it exists for you. Where the code has no expiry, the retention is listed as "kept until account removal": nothing deletes it until an operator removes it on request.

- **Machine ownership:** The relay binds each machine ID to the Ed25519 public key that first enrolled it, and writes that map to `machine_keys.json` (`crates/ferryx-relay/src/relay_server.rs:1626`). The default path is `~/.ferryx/relay/machine_keys.json`, or `FERRYX_RELAY_DATA_DIR`/`FERRYX_RELAY_KEY_FILE` when set (`:770-783`). The account service also records each enrolled machine (machine ID, display name, platform, public keys, enrollment and last-seen times) in its `machines` table (`crates/ferryx-account/src/store_sqlite/schema.rs:190-202`). Retention: kept until account removal.
- **Billing state:** Account and billing records live in the SQLite store `account-store.sqlite3` (`STORE_SQLITE_FILENAME`, `crates/ferryx-relay/src/relay_server.rs:11232`, `crates/ferryx-account/src/store_sqlite/mod.rs:12`). Billing tables hold the plan, seats, host packs, status, end date, the Lemon Squeezy customer ID and portal URL (`subscriptions`), the grace and stop timestamps (`billing_states`), and a SHA-256 hash, name, and outcome for each received webhook (`payment_events`) (`crates/ferryx-account/src/store_sqlite/schema.rs:229-260`). Retention: kept until account removal; `payment_events` rows contain no account identifier and have no expiry.
- **Peer IP addresses:** The relay reads the connecting TCP peer address (`peer_ip`, `crates/ferryx-relay/src/relay_server.rs:4964`, defined at `:4480`) to rate-limit connection and pairing attempts. These counters are kept in memory per IP (`:668-672`) and dropped after a 60-second window or lockout ends (`:706`, `:749,1708-1728,2209`). The relay code does not write peer IPs to disk or to its own log lines; the hosting provider or a reverse proxy in front of the relay can keep its own access logs. Separately, the account service stores the requester IP taken from `cf-connecting-ip` or `x-forwarded-for` on each pending machine request (`crates/ferryx-account/src/machine_requests.rs:162-175,323`). Retention: the request's 15-minute lifetime plus 7 days (`crates/ferryx-account/src/machine_requests.rs:23`, `crates/ferryx-account/src/store.rs:19,472-474`).
- **Email address and code hashes:** Signing in stores your email address in the `users` table (`crates/ferryx-account/src/store_sqlite/schema.rs:158-162`) in the account data directory (`docs/account-service.md:29`). Login codes, pairing capabilities, and session bearers are stored only as hashes (`docs/account-service.md:63-64`). Retention: the email address is kept until account removal. Sessions expire after 30 days and login codes after 10 minutes (`crates/ferryx-account/src/store.rs:13-14`). Expired sessions are purged on the next store write (`:475`); a login code row is removed when the app collects its session or when an expired code is presented (`crates/ferryx-account/src/service.rs:1961,1973,2015`). Login emails go out through Resend when the operator configures `RESEND_API_KEY` (`crates/ferryx-account/src/mailer.rs:448-455`), so Resend receives the address and the message.
- **Payment processor:** Paid plans are sold through Lemon Squeezy, which handles checkout, quantity changes, and webhooks (`docs/account-service.md:111-114`). Checkout sends Lemon Squeezy your account ID and, when known, your email address (`crates/ferryx-account/src/billing/lemonsqueezy.rs:1278-1290`). Card and invoice data stay with Lemon Squeezy and never reach the Ferryx account service. Retention: Ferryx keeps only the `subscriptions` fields listed above, until account removal; Lemon Squeezy keeps its records under its own policy.

You can delete your Ferryx account in the mobile app (the account sheet asks you to type the account email). This removes your sessions, machines, organisations you own, billing state and synced records; an account with an active subscription is refused until the subscription is cancelled. If you cannot use the app, send a request through the private reporting channel listed in [`SECURITY.md`](https://github.com/Indosaram/ferryx/blob/main/SECURITY.md) from, or naming, the email address on the account. The operator then deletes the records by hand, following the "Account data deletion requests" steps in `docs/billing-operations.md`: cancel any subscription, remove your user, sessions, machines, and billing rows from `account-store.sqlite3`, remove your machine IDs from the relay's `machine_keys.json`, and ask Lemon Squeezy to delete the customer record.

<!-- mail-policy:start -->
## Ferryx Mail

This section applies to builds that include standalone mail, where the phone and the computer each run their own mail engine. Code blocks, file paths and protocol details are listed in the repository's `docs/mail/data-flow.md`.

### Mail stays on your devices

Ferryx Mail signs in to your mail provider directly from your phone or computer and keeps messages, attachments, contacts, calendar copies, rules and sign-in tokens or passwords in an encrypted database on that device. Ferryx servers do not receive mail bodies, attachments or OAuth access or refresh tokens. On phones the database key is held by the iOS Keychain or Android Keystore and the mail directory is excluded from iCloud and Android backup. Each device signs in separately.

Data is kept until you delete it, remove the account or delete the app's data. Removing an account deletes its local data and tokens. It does not withdraw the permission at Google or Microsoft; withdraw that in your Google Account or Microsoft account security settings, after which Ferryx can no longer read the mailbox and asks you to sign in again. Deleting a message moves it to Trash; deleting it from Trash, or confirming a permanent delete, removes it from the server as well. POP3 accounts are different: they receive the Inbox only, their server copies are kept, and read, move and delete actions stay on the device.

When you add an account on a custom domain, Ferryx looks up the server settings at that domain and in Mozilla's public database, sending the domain name. Exchange Autodiscover sends your sign-in to your organisation's server after you confirm. Remote images in messages are blocked by default.

### Mail alerts

Alerts are optional. For alerts on arrival, the phone registers with the Ferryx relay without a Ferryx account. The relay stores: a random device key, the push token (encrypted), the last check-in time, and for each watched mailbox a random handle, the provider kind, identifiers needed to verify provider notifications, expiry times and watch status. For Gmail it receives a Google ID token, checks it, discards it and stores only a keyed hash of the address. Google's notifications to the relay contain the Gmail address and a change number; the relay uses them to find the handle and discards them. Microsoft's notifications carry no message content.

Signals sent through Apple or Google contain no address, sender or subject. The phone fetches the message itself. Records are deleted when you turn alerts off or remove the account (the phone retries until the server confirms), and a device that has not checked in for 60 days is removed.

Alerts are best effort. They can be late or missing, and mail is found at the next sync. On iPhone, Gmail alerts can be delayed until Apple grants Ferryx the notification filtering entitlement. Android can delay signals it deprioritises. Only one phone at a time receives Outlook change signals for an account.

If you choose one of your own computers to watch an account, that computer sends the sender and subject through the relay encrypted so that only your phone can read them.

### Fast alerts: the one case where a Ferryx server holds your mail password

Fast alerts are off by default, apply only to password-based IMAP and POP3 accounts, and are turned on per account after a consent screen.

- **What is stored:** the mail server, port, protocol, user name and password, encrypted by your phone to the watching server's key, plus the position of the newest message (no content), check-in and status information.
- **Purpose:** to sign in to your Inbox and notice new mail. The server does not read or store messages and never sends, changes or deletes mail.
- **Retention:** until you turn the switch off, turn alerts off or remove the account. A record whose phone has not checked in for 30 days is removed. A rejected password is discarded after one failed sign-in. After deletion only the random handle and a version number remain, so an old upload cannot be replayed. The watching server's database is not backed up.
- **Deletion:** turn the switch off. If the phone is offline or the server cannot confirm, the app shows the deletion as pending and retries.
- **Risk:** a server that can sign in for you must be able to decrypt your password. If the server were breached, your mailbox could be exposed. Use an app password, and revoke it at your provider if we tell you of a breach.

Fast alerts usually arrive within a few minutes; this is not guaranteed, and a provider may refuse server connections.

### Scheduled mail

On a phone, a scheduled message does not send itself. Ferryx shows a notification at the due time and you tap to send it; the notification can be late. You can instead hand the message to one of your own running computers that has the same account, which then sends it; the message and attachments travel over your paired connection.

### Sync between your devices

If you sign in to a Ferryx account and turn on encrypted sync, snoozes, reminders, muted threads, sender decisions, rules, templates, signatures and alert settings are stored on the account server encrypted with a key that only your devices hold. Mail, passwords, tokens and the fast-alert switch are not included. The server can see the number, size and time of records and which ones are deletions. Deletion markers are kept 90 days. Reset sync deletes all records for every device; deleting your Ferryx account deletes them too.

### Viewing a paired computer's mail

The phone can show the mail of your paired computer. Requests and mail then travel between your two devices; through the relay they are end-to-end encrypted. A direct local-network connection to the computer without a TLS proxy is not encrypted.

### Optional AI features

AI features do nothing until you configure a provider (OpenAI, Anthropic, OpenRouter or a model server you choose). When you use a summary, reply draft, automatic draft, classification, tone, translation, search or assistant action, the text needed for it, which can include message content, is sent from your device directly to that provider under its terms. It does not pass through Ferryx servers. You can exclude an account from AI reading.

### Google user data

Ferryx uses Google user data only to provide the mail and calendar features you see. Its use and transfer of information received from Google APIs adheres to the [Google API Services User Data Policy](https://developers.google.com/terms/api-services-user-data-policy), including the Limited Use requirements. Ferryx does not sell it, use it for advertising or use it to train generalised models, and Ferryx staff do not read your mail.

### Server operations

The relay keeps request rate counters by IP address and device in memory. The hosting provider may keep its own access logs. The account and alert database is replicated to a standby server; copies made by the operator for recovery can outlive a deletion until they are removed.
<!-- mail-policy:end -->

## Your choices and data deletion

You retain control over the data Ferryx stores:

- You can change or withdraw the website analytics choice at any time using the "Analytics choice" button at the end of any page on `https://ferryx.dev`. This affects the website only; the desktop application never sends analytics.
- You can stop remote access by switching the gateway mode to Off (`crates/ferryx-remote-gateway/src/remote/server/gateway_listener.rs:432-434`, `crates/ferryx-daemon/src/daemon/server/remote_gateway.rs:610-617,647-654`). This stops the listener and aborts relay tasks, using graceful shutdown that doesn't forcibly sever active local WebSocket streams immediately.
- Paired devices can be revoked through the desktop settings interface (`ui/src/components/settings/RemoteAccessSection.tsx:252-263`) or HTTP API (`src-tauri/src/ipc/remote.rs:424`, `crates/ferryx-remote-gateway/src/remote/server/device_pairing.rs:356-384`). The CLI tool lets you list paired devices (`crates/ferryx-cli/src/cli.rs:2880-2934`), but doesn't include a revoke command.
- Clearing browsing history removes the application history list (`ui/src/lib/browserHistory.ts:90-98`, `ui/src/components/settings/BrowserSection.tsx:239-242`), but doesn't erase webview cookies or site storage.
- To remove persistent state, stop any running Ferryx processes first, then delete local paths according to your platform:
  - Linux: `~/.local/share/rorca` (or `$XDG_DATA_HOME/rorca`), `com.ferryx.app` app data (containing SSH hosts), `~/.ferryx` (containing remote auth, machine identity, and remote config), `/tmp/ferryx-<UID>` (runtime socket and locks, plus legacy `/tmp/rorca-<UID>` if present), and legacy `~/.rorca` if present (`crates/ferryx-foundation/src/runtime_paths.rs:172,364,475`, `crates/ferryx-foundation/src/remote_paths.rs:55`).
  - macOS: `~/Library/Application Support/rorca`, `~/Library/Application Support/com.ferryx.app` (SSH hosts), `~/.ferryx`, and `/tmp/ferryx-<UID>` (`crates/ferryx-foundation/src/runtime_paths.rs:385,475`, `crates/ferryx-foundation/src/remote_paths.rs:55`).
  - Windows: `%LOCALAPPDATA%\Ferryx` (remote auth), `%APPDATA%\rorca` (sessions), `%APPDATA%\Ferryx` (persistent lock), `%APPDATA%\com.ferryx.app` (SSH hosts), `%USERPROFILE%\.ferryx`, and `%LOCALAPPDATA%\Ferryx\runtime` (`crates/ferryx-foundation/src/runtime_paths.rs:323,389,475`, `crates/ferryx-foundation/src/remote_paths.rs:46`).
  - Custom overrides: Check any directories configured by `FERRYX_DATA_DIR` (`crates/ferryx-cli/src/cli.rs:2899`, `crates/ferryx-foundation/src/runtime_paths.rs:470`), `FERRYX_SESSION_DIR` (`:12-16`), or `FERRYX_RUNTIME_DIR` (`:165`).
  - Web storage: Clear webview or browser `localStorage` (`ui/src/App.tsx:2826`, `ui/src/lib/remoteClient.ts:17`) to purge interface preferences and the mobile app's cached tokens. Clearing site data for `ferryx.dev` also removes the website analytics choice stored under `ferryx.site.analytics-consent` and any Google Analytics cookie set after you accepted.
  - This cleanup list is non-exhaustive. External assets like Git worktrees created inside project directories (`.ferryx-worktrees`, or `.orca-worktrees` for the older location), shell command logs, and browser profile cookies remain subject to their own storage locations.
