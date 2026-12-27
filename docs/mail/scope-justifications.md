# OAuth scope justifications

`scripts/check-mail-disclosures.mjs` collects scope strings from production source and fails when this
table differs. "Frozen" means this is what the code requests today.

<!-- scopes:start -->
| Scope | Requested by | Justification |
| --- | --- | --- |
| `https://mail.google.com/` | Gmail account sign-in | IMAP and SMTP with XOAUTH2 require it. Used to read, search, compose, send, organise, and permanently delete mail the user confirms deleting. |
| `https://www.googleapis.com/auth/calendar.events` | Gmail account sign-in | Show, create, edit, move and delete events. |
| `https://www.googleapis.com/auth/calendar.calendarlist.readonly` | Gmail account sign-in | List the user's calendars so events can be shown and filed. |
| `openid` | Google and Microsoft sign-in; Google ID token for alerts | Verify which account signed in. |
| `email` | Google and Microsoft sign-in; Google ID token for alerts | Label the account; the relay proves the Gmail address before watching it. |
| `profile` | Google and Microsoft sign-in | Display name for the account and sender line. |
| `offline_access` | Microsoft sign-in | Sync and renew tokens without asking again. |
| `https://outlook.office365.com/IMAP.AccessAsUser.All` | Outlook sign-in | Read and organise mail over IMAP. |
| `https://outlook.office365.com/SMTP.Send` | Outlook sign-in | Send mail. |
| `https://graph.microsoft.com/Mail.ReadWrite` | Microsoft 365 with IMAP disabled | Read and organise mail through Graph. |
| `https://graph.microsoft.com/Mail.Send` | Microsoft 365 with IMAP disabled | Send mail through Graph. |
| `https://graph.microsoft.com/Mail.ReadBasic` | separate Outlook alert consent; iPhone notification extension | New-mail subscription and alert sender and subject, without bodies. |
| `https://graph.microsoft.com/Calendars.ReadWrite` | separate Outlook calendar consent; Ferryx calendar connection | Show and edit events. |
| `https://www.googleapis.com/auth/calendar.readonly` | Ferryx calendar connection (`crates/ferryx-calendar`, not mail) | Read calendars for the supervisor's agenda. |
| `https://www.googleapis.com/auth/firebase.messaging` | relay's own service account, not a user consent | Send Android push signals. |
<!-- scopes:end -->

## Text for Google's restricted scope (`https://mail.google.com/`)

Ferryx Mail is a mail client on the user's phone and computer. It connects to Gmail over IMAP and
SMTP, which accept only this scope; Gmail's narrower API scopes cannot authenticate IMAP or SMTP.
It also offers permanent deletion after confirmation. Tokens and mail stay on the device. The relay
learns the address and change notifications for alerts, not content.

## Open before submission

- `crates/ferryx-mail/src/ffi/calendar_api.rs` calls Calendar `freeBusy` and `calendarList.insert`
  (holiday calendars). Google's reference does not list any requested scope for either, so both are
  expected to fail with 403. Either remove them or request `calendar.freebusy` and
  `calendar.calendarlist` and update this table and the consent screen.
- The phone requests the calendar scopes with the mail scope. Google requires minimum scopes: confirm
  the phone shows calendar features, or ask for calendar access separately.
- The mail and calendar sign-ins may be separate Google clients; list in the console exactly the
  scopes of each client.
