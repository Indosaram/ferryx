# Apple entitlement requests

Not submitted. Only the Account Holder can submit. Bundle id `com.ferryx.mobile`.

## Default mail app (`com.apple.developer.mail-client`)

Form: <https://developer.apple.com/contact/request/default-mail-client>
([requirements](https://developer.apple.com/documentation/bundleresources/entitlements/com.apple.developer.mail-client)).

> Ferryx Mail is a standalone email client for Gmail, Microsoft, IMAP, POP3 and Exchange accounts.
> It registers the mailto: scheme, sends to any valid address and receives from any sender; any
> screening (blocked senders, rules, muted threads, people-only alerts) is controlled by the user.
> Mail and credentials are stored encrypted on the device. We request the default mail client
> entitlement so users can have mail links open in Ferryx.

Current state: `mobile/scripts/ios-patches.mjs` adds the `mailto` scheme; it does not add the
entitlement. Verify sending and receiving on a device before submitting.

## Notification filtering (`com.apple.developer.usernotifications.filtering`)

Form: <https://developer.apple.com/contact/request/notification-service>
([documentation](https://developer.apple.com/documentation/bundleresources/entitlements/com.apple.developer.usernotifications.filtering)).

> Ferryx Mail's server sends content-free signals; the Notification Service Extension fetches the
> message metadata from the user's provider and writes the alert on the device. Gmail's change
> notification also fires when no new mail arrived, and the same message can be signalled twice. A
> user can also ask for alerts from people only. In those cases there is nothing to show, and we need
> to deliver no alert. Every other signal produces a visible new-mail alert; on failure or timeout the
> generic alert is shown.

Without the grant, Gmail uses background pushes, which iOS may delay or drop, and a filtered message
can still appear as a silent alert without sender. After the grant, build with
`FERRYX_MAIL_FILTERING=1` and set `FERRYX_MAIL_ALERT_GMAIL_FILTERING=1` on the relay.
