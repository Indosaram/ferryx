# Google verification demo script

Not recorded. Needs a release-signed phone build, the production OAuth client and a test Gmail
account with no personal mail. English UI. Show the browser address bar with the client ID where the
platform shows one.

1. App home, then Mail, Add account, Gmail.
2. **Full consent**: every screen, every scope expanded, mail access ticked. Return to the app.
3. **Mail use**: inbox sync, open a message and attachment, search, reply, send; show the reply in
   Gmail web.
4. **Calendar**: open the calendar, create and delete an event, show both in Google Calendar.
5. **Permanent deletion**: delete a message to Trash, delete it again from Trash and confirm; refresh
   Gmail web and show it in neither Trash nor All Mail.
6. **Alert relay**: enable alerts, show the settings state "Signalled on arrival", close the app, send
   mail from another account, show the alert. Say: the relay receives the address and a change
   number, not the message; delivery is best effort.
7. **Remote companion**: pair a computer and open its mail from the phone. Say: the connection is
   between the user's devices; through the relay it is end-to-end encrypted.
8. **Optional AI**: show that nothing is configured, add a provider with the user's key, run Summarise
   on the test message. Say which provider receives the text. Show the account exclusion switch.
9. **Scheduled mail**: schedule, show the reminder, tap to send.
10. **Revocation (failure case)**: at https://myaccount.google.com/permissions remove Ferryx, return
    to the app, sync, show the sign-in-required state and that new mail no longer arrives. An access
    token already issued can work until it expires (up to about an hour), so record after that. Mail
    already cached stays on the device until the account is removed.
