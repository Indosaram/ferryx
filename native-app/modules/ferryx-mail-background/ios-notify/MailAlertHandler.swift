import Foundation
import UserNotifications

/// What the notify extension does with a push that is about mail. It is compiled into the extension
/// beside `MailAlert.swift`; the extension's service hands over pushes and delivers the content.
final class MailAlertHandler {
    /// A watching computer's alert after the extension unsealed it.
    struct Sealed {
        let key: String
        let accountID: String
        let category: String
        let sender: String
        let subject: String
    }

    private let environment: MailAlertEnvironment
    private let filtering: Bool
    private let recordAnnounced: (String) -> Void
    private let recordWatched: (String) -> Void
    private let lock = NSLock()
    private var deliver: ((UNNotificationContent) -> Void)?
    private var relayContent: UNNotificationContent?

    init(
        environment: MailAlertEnvironment = .device(),
        filtering: Bool = Bundle.main.object(forInfoDictionaryKey: "FerryxMailFiltering") as? Bool ?? false,
        recordAnnounced: @escaping (String) -> Void = MailAlertEnvironment.recordAnnounced,
        recordWatched: @escaping (String) -> Void = MailAlertEnvironment.recordWatched
    ) {
        self.environment = environment
        self.filtering = filtering
        self.recordAnnounced = recordAnnounced
        self.recordWatched = recordWatched
    }

    /// Takes a relay signal and calls `deliver` once, after a few small requests; false for any
    /// other push. Without `expire()` the answer may come after iOS gave up waiting.
    func handle(_ content: UNNotificationContent, deliver: @escaping (UNNotificationContent) -> Void) -> Bool {
        guard let signal = content.userInfo["ferryx"] as? [String: Any],
              let kind = signal["kind"] as? String, kind != "sealed-envelope"
        else { return false }
        begin(content, deliver)
        let shown = Self.mutable(content)
        guard let handle = signal["mailbox"] as? String,
              ["watched-arrived", "gmail-changed", "outlook-arrived"].contains(kind)
        else {
            finish(shown)
            return true
        }
        if kind == "watched-arrived" {
            // The relay's text stands; the app's next sync names the message in the same slot.
            if finish(shown) { recordWatched(handle) }
            return true
        }
        DispatchQueue.global(qos: .userInitiated).async { self.check(kind: kind, handle: handle, shown) }
        return true
    }

    private func check(kind: String, handle: String, _ shown: UNMutableNotificationContent) {
        let result = MailAlert.check(handle: handle, environment: environment)
        if case let .arrival(key, title, body) = result {
            shown.title = title
            shown.body = body
            if finish(shown) { recordAnnounced(key) }
        } else if MailAlert.suppresses(result, kind: kind, filtering: filtering) {
            finish(UNNotificationContent())
        } else {
            // Without the entitlement something is shown: the relay's text, silently.
            if result == .filtered { Self.quiet(shown) }
            finish(shown)
        }
    }

    /// A watching computer's alert follows the account's setting, and a message this phone already
    /// announced is not alerted again.
    func handle(sealed alert: Sealed, content: UNNotificationContent, deliver: @escaping (UNNotificationContent) -> Void) {
        begin(content, deliver)
        let shown = Self.mutable(content)
        let rule = environment.rule(alert.accountID)
        guard let text = MailAlert.shown(rule, category: alert.category, sender: alert.sender, subject: alert.subject) else {
            if filtering {
                finish(UNNotificationContent())
            } else {
                shown.title = "Ferryx"
                shown.body = rule.newMail
                Self.quiet(shown)
                finish(shown)
            }
            return
        }
        shown.title = text.title
        shown.body = text.body
        switch MailAlert.sealedDelivery(announced: environment.isAnnounced(alert.key), filtering: filtering) {
        case .announce:
            if finish(shown) { recordAnnounced(alert.key) }
        case .withdraw:
            finish(UNNotificationContent())
        case .quiet:
            Self.quiet(shown)
            finish(shown)
        }
    }

    /// The extension's time is over: the relay's own text stands, with no invented sender. False when
    /// no mail push is open.
    @discardableResult
    func expire() -> Bool {
        lock.lock()
        let content = relayContent
        lock.unlock()
        return content.map(finish) ?? false
    }

    private func begin(_ content: UNNotificationContent, _ deliver: @escaping (UNNotificationContent) -> Void) {
        lock.lock()
        defer { lock.unlock() }
        relayContent = content
        self.deliver = deliver
    }

    /// Delivers once; false when the other path already did.
    @discardableResult
    private func finish(_ content: UNNotificationContent) -> Bool {
        lock.lock()
        let deliver = self.deliver
        self.deliver = nil
        lock.unlock()
        guard let deliver else { return false }
        deliver(content)
        return true
    }

    private static func mutable(_ content: UNNotificationContent) -> UNMutableNotificationContent {
        (content.mutableCopy() as? UNMutableNotificationContent) ?? UNMutableNotificationContent()
    }

    private static func quiet(_ content: UNMutableNotificationContent) {
        content.sound = nil
        content.interruptionLevel = .passive
    }
}
