# Question to Google: is a security assessment (CASA) required?

Not sent. We do not claim an exemption. Google's
[restricted scope verification](https://developers.google.com/identity/protocols/oauth2/production-readiness/restricted-scope-verification)
page ties the assessment to the ability to access restricted data from or through a server.

---

Our app, Ferryx Mail (Google Cloud project 789444705286), requests `https://mail.google.com/`. Please
tell us whether this design requires a CASA security assessment, and at which tier.

- OAuth tokens and mail are held only on the user's device. No Ferryx server receives a Google access
  or refresh token or any message body.
- For new-mail alerts, our relay server receives: (a) a Google ID token at registration, which it
  verifies and discards, keeping a keyed hash of the address; (b) Gmail Pub/Sub notifications with
  the address and history id, which it discards after sending a signal without mail data to the phone.
- A user may let their own computer watch Gmail. It sends sender and subject through our relay and
  Apple or Google push, end-to-end encrypted to the user's phone.
- A user may view their computer's mail on their phone; the data passes through our relay end-to-end
  encrypted. A user may hand a scheduled message from phone to computer the same way.
- A user may sync mail decisions (for example muted threads, identified by keyed values inside the
  ciphertext, and rules) through our account server, end-to-end encrypted.
- A user may configure a third-party AI provider with their own key; message text they act on goes
  from the device to that provider.

Does any of these flows count as accessing restricted scope data from or through a server?
