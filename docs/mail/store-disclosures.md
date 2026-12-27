# Store disclosures

Not submitted. Based on [data-flow.md](data-flow.md). The definitions used:
[Apple App privacy details](https://developer.apple.com/app-store/app-privacy-details) (data kept
only to serve a request in real time is not "collected") and
[Google Play Data safety](https://support.google.com/googleplay/android-developer/answer/10787469)
(end-to-end encrypted and ephemerally processed data is not disclosed as collected).

## App Store "App Privacy" (matches `mobile/ios-templates/PrivacyInfo.xcprivacy`)

Tracking: none.

| Data type | Linked | Purpose | What it is | Deletion |
| --- | --- | --- | --- | --- |
| Email address | yes | App functionality | Ferryx account email; keyed hash of a watched Gmail address; user name of a fast-alert account | delete account; turn off alerts |
| Device ID | yes | App functionality | push token and random installation key | turn off alerts; 60-day expiry |
| Other data | yes | App functionality | fast alerts only: mail password, server and port, encrypted | turn the switch off; 30-day expiry |

Not collected: mail content, contacts, calendar, location, usage data, diagnostics. Mail stays on the
device; synced decisions are end-to-end encrypted. Owner to confirm: text sent to an AI provider the
user configures with their own key is treated as not collected by the developer.

## Google Play "Data safety"

- Collected, encrypted in transit, not shared, optional, app functionality (and account management
  for email): **Email address**; **Device or other IDs**; **Other info** (fast-alert credentials).
- Emails, attachments, calendar events and contacts: not collected (on device, or end-to-end
  encrypted between the user's devices). Transfer to a user-configured AI provider is a
  user-initiated action.
- Users can request deletion: yes, in app. Account deletion URL: required by Play; owner to provide
  (the privacy page explains the in-app path and the request channel).
- The paired-computer connection over a local network without TLS is unencrypted in the desktop
  gateway; the released phone app allows HTTPS and WSS only, so "encrypted in transit" holds for it.

## Description sentences (both stores)

- Ferryx Mail works on its own, with no computer needed.
- Alerts are best effort and may be late or missing.
- Fast alerts are optional and store your mail password, encrypted, on Ferryx's server.
- Scheduled mail on a phone is sent when you tap the reminder, unless you hand it to your computer.

## Review notes

Ferryx is a mail client and a terminal companion for Ferryx on a computer. Mail can be reviewed
without a computer: add the supplied test account under Mail. For the terminal features use the
supplied demo account and computer. Account deletion is in the account sheet. Test credentials are
entered by the owner in the console, never in this repository.
