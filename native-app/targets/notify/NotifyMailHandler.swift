import UserNotifications

/// What the notify extension does with a push about mail. The mail feature compiles a class into the
/// extension and names it `@objc(FerryxNotifyMailHandler)`, as an `NSObject` subclass; without one
/// the relay's text stands for a signal, and the generic text for a sealed alert.
protocol NotifyMailHandler: AnyObject {
    init()

    /// Takes a relay signal (`ferryx.kind` in `userInfo`) and calls `deliver` once; false when the
    /// push is none of its kinds, and then it must not call `deliver`.
    func handle(_ content: UNNotificationContent, deliver: @escaping (UNNotificationContent) -> Void) -> Bool

    /// A watching computer's alert, unsealed and not a replay. `content` has the generic text.
    func handle(sealed alert: SealedMailAlert, content: UNNotificationContent, deliver: @escaping (UNNotificationContent) -> Void)

    /// The extension's time is over. True when the handler delivered now; false when no push of its
    /// own is open.
    func expire() -> Bool
}

/// `key` names the message in the ledger of announced mail; `accountID` is this phone's id.
struct SealedMailAlert {
    let key: String
    let accountID: String
    let category: String
    let sender: String
    let subject: String
}

enum NotifyHandlers {
    static func mail() -> NotifyMailHandler? {
        (NSClassFromString("FerryxNotifyMailHandler") as? NotifyMailHandler.Type)?.init()
    }
}
