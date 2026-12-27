# Ferryx Mail privacy policy text

Status: draft, not published. The same text is in `site/src/content/docs/privacy.md` (the check
in `scripts/check-mail-disclosures.mjs` keeps the two equal); it goes live when the owner deploys the
site. Open owner decisions: legal review, operator backup retention period, contact address.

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
