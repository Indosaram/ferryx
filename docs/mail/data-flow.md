# Standalone mail data flow

Read from source on 2026-12-26; nothing was built or observed on a network.

## Parties

- **Device**: phone or computer running `crates/ferryx-mail`.
- **Mail provider**: Google, Microsoft or the user's IMAP, POP3, SMTP or Exchange server.
- **Relay**: `ferryx-relay` with the account service (`crates/ferryx-relay`, `crates/ferryx-account`).
- **Watcher**: `crates/ferryx-mail-watch`, a separate host, used only for fast alerts.
- **Push services**: Apple APNs, Google FCM and Pub/Sub.
- **User's other devices** and **user-chosen AI provider**.

## Items

| Data | From, to | Purpose | Retention | Deletion |
| --- | --- | --- | --- | --- |
| Mail, attachments, contacts, calendar, rules | provider and device | the mail client | on device, SQLCipher database | delete, remove account, reset store, delete app data |
| OAuth tokens, passwords | device to its provider | sign-in | on device until removal | remove account; provider grant is withdrawn only at the provider |
| iPhone extension: refresh token, client credential, blocked senders (shared Keychain); alert settings, notified-message hashes, Gmail history id (App Group) | app to its own extension | rewrite alerts | while the account is watched; ledger capped at 500 | rewritten from the watch list; removed accounts drop out |
| Domain name | device to the domain and Mozilla ISPDB; DNS | server discovery | third party's logs | not held by Ferryx |
| Password | device to Autodiscover server after confirmation | Exchange setup | not retained by Ferryx | not held by Ferryx |
| Device public key, push token (encrypted and HMACed), APNs environment, times | phone to relay | deliver signals | until unregistration or 60 days without check-in | `DELETE /device`, expiry, or a reinstall confirming the same token |
| Mailbox handle, provider kind, collapse id, client state hash, subscription id, expiry, watch status, capability hashes, expiry notices | phone to relay | route and verify notifications | with the mailbox record | `DELETE /mailboxes/{handle}` |
| Pending watcher deletions (handle, capability hash) | relay | finish deletion | until the watcher acknowledges | on acknowledgement |
| Signature nonces | phone to relay | replay protection | while the timestamp is accepted (300 s skew) | pruned |
| IP address | to relay | rate limits | memory only; host or proxy logs are outside the code | expiry of the window |
| Google ID token (contains the address) | phone to relay | prove the Gmail address | request only; a keyed hash of the address is stored | with the mailbox record |
| Gmail address and history id | Google Pub/Sub to relay | find the mailbox | request only | discarded |
| Graph notification without resource data | Microsoft to relay | signal change | 10 s coalescing, memory | discarded |
| Watch request: Gmail `users.watch`, Graph Inbox subscription | phone to provider | provider notifications | provider expiry, renewed by the phone | stop or delete subscription |
| Content-free signals (mailbox handle, action; fixed generic alert text) | relay to APNs or FCM | wake the phone | 24 h send window; registration 10 min; pulse 30 min | expiry |
| Sealed alert: sender, subject, account id, category, message key | user's computer, relay, APNs or FCM, phone | alert from own computer | forwarded, not stored or readable by the relay | not stored |
| Mail server, port, protocol, user name, password (sealed) | phone, relay (forward only), watcher | fast alerts | see below | switch off, alerts off, account removal, 30-day expiry |
| Newest-message position (IMAP UIDVALIDITY/UIDNEXT, POP3 UIDL hashes), state, failure and check-in times | watcher | detect arrival | with the watch record | with the record; handle and version number are kept |
| Encrypted decision records; record count, size, time, deletion flag | device, account server, devices | sync | until reset or account deletion; tombstones 90 days | reset sync, delete Ferryx account |
| Scheduled message and attachments (at most 10 MiB) | phone to the user's computer | send while the phone is away | in that computer's mail store; ledger entry remembers the hand-off | cancel before sending; remove from the computer's store |
| Paired-computer mail view requests and content | phone and computer, directly or through the relay | remote companion | not stored by the relay (end-to-end encrypted through it; plain HTTP on a direct LAN without TLS) | on the computer |
| Message text for an AI action | device to the chosen AI provider | the action | provider's terms; a local action log on device | provider's controls; remove the account |

## Fast-alert password

The phone encrypts to a key pinned in the build (`ferryx-mail-seal`: X25519, HKDF-SHA256,
AES-256-GCM), bound to device, mailbox handle and version. The relay checks the phone's signature,
forwards the envelope and keeps no copy. The watcher stores the envelope with a data key wrapped by
a key service outside the host (`FERRYX_MAIL_WATCH_KEY_COMMAND`; a local key file only for tests and
staging), keeps transport keys outside its data directory, enables SQLite secure delete and takes no
backups. It connects only to public addresses on 993, 143, 995 and 110 with verified TLS, issues
`EXAMINE INBOX`/`IDLE` or `UIDL` and fetches no message. **Breach risk:** an attacker who controls
the running watcher can decrypt passwords and read or change those mailboxes. Response: stop
watching, destroy the key, tell users to revoke app passwords.

## AI

No AI provider is configured by default. Actions found: summary, reply draft, automatic draft (on the
user's click), classification, tone, translation, natural-language search and agent tools. The
per-account "assistant may read" exclusion is enforced by the features that read mail through
`require_email_owned`, search and the agent tools. `ClassifyEmailsSmart` sends sender, subject and
snippet without checking that exclusion; no current screen calls it. This is a code gap to close.
