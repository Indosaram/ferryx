import Foundation
import UserNotifications

/// Opens the sealed alerts of computers before iOS shows them. Whatever it cannot open, verify or
/// finish in time is shown with a text that says nothing.
final class NotificationService: UNNotificationServiceExtension {
    private let store: PushStore
    private let mail: NotifyMailHandler?
    private let withdraw: (String, @escaping () -> Void) -> Void
    private let lock = NSLock()
    private var deliver: ((UNNotificationContent) -> Void)?
    private var fallback = UNNotificationContent()

    override convenience init() {
        self.init(store: .device(ownLedger: false), mail: NotifyHandlers.mail(), withdraw: PushStore.withdraw)
    }

    init(store: PushStore, mail: NotifyMailHandler?, withdraw: @escaping (String, @escaping () -> Void) -> Void) {
        self.store = store
        self.mail = mail
        self.withdraw = withdraw
    }

    override func didReceive(_ request: UNNotificationRequest, withContentHandler contentHandler: @escaping (UNNotificationContent) -> Void) {
        receive(request.content, deliver: contentHandler)
    }

    func receive(_ content: UNNotificationContent, deliver: @escaping (UNNotificationContent) -> Void) {
        let kind = (content.userInfo["ferryx"] as? [String: Any])?["kind"] as? String
        if let kind, kind != "sealed-envelope" {
            // A signal of the relay. Its own text names nobody, and stands unless mail knows better.
            let signal = Self.unaddressed(content)
            begin(deliver, fallback: signal)
            if mail?.handle(signal, deliver: { self.finish($0) }) != true { finish(signal) }
            return
        }
        let envelope = PushStore.envelope(in: content.userInfo)
        let generic = envelope?.kind == "clear" ? Self.silent(content) : Self.generic(content)
        begin(deliver, fallback: generic)
        guard let envelope, let plaintext = try? store.open(envelope) else {
            finish(generic)
            return
        }
        if envelope.kind == "clear" {
            withdraw(envelope.structural_key) { self.finish(generic) }
            return
        }
        guard let payload = try? JSONDecoder().decode(DecryptedPushPayload.self, from: plaintext) else {
            finish(generic)
            return
        }
        if let key = payload.mail_key {
            deliverMail(key, payload, generic: generic)
        } else {
            finish(Self.alert(payload, envelope, content))
        }
    }

    override func serviceExtensionTimeWillExpire() {
        if mail?.expire() != true { finish(nil) }
    }

    private func deliverMail(_ key: String, _ payload: DecryptedPushPayload, generic: UNNotificationContent) {
        guard let mail else {
            finish(generic)
            return
        }
        let alert = SealedMailAlert(
            key: key,
            accountID: payload.account ?? "",
            category: payload.category ?? "",
            sender: Self.text(payload.title) ?? "Ferryx",
            subject: payload.body ?? ""
        )
        let content = Self.copy(generic)
        content.userInfo["url"] = payload.resolvedURL
        mail.handle(sealed: alert, content: content) { self.finish($0) }
    }

    private func begin(_ deliver: @escaping (UNNotificationContent) -> Void, fallback: UNNotificationContent) {
        lock.lock()
        defer { lock.unlock() }
        self.deliver = deliver
        self.fallback = fallback
    }

    /// iOS takes one answer; the first one wins. Nil stands for the fallback.
    private func finish(_ content: UNNotificationContent?) {
        lock.lock()
        let deliver = self.deliver
        let shown = content ?? fallback
        self.deliver = nil
        lock.unlock()
        deliver?(shown)
    }

    private static func alert(_ payload: DecryptedPushPayload, _ envelope: SealedEnvelope, _ content: UNNotificationContent) -> UNNotificationContent {
        let shown = copy(content)
        shown.subtitle = ""
        shown.title = text(payload.title) ?? "Ferryx"
        shown.body = text(payload.body) ?? "Open Ferryx to view details."
        shown.threadIdentifier = envelope.structural_key
        shown.userInfo["structural_key"] = envelope.structural_key
        // Names the computer, for the tap.
        shown.userInfo["ferryx_grant"] = envelope.grant
        shown.userInfo["url"] = payload.resolvedURL
        switch payload.loudness?.trimmingCharacters(in: .whitespacesAndNewlines).lowercased() {
        case "passive":
            shown.sound = nil
            shown.interruptionLevel = .passive
        case "active":
            shown.sound = shown.sound ?? .default
            shown.interruptionLevel = .active
        case "timesensitive", "time-sensitive":
            shown.sound = shown.sound ?? .default
            shown.interruptionLevel = .timeSensitive
        default:
            break
        }
        return shown
    }

    private static func generic(_ content: UNNotificationContent) -> UNNotificationContent {
        let shown = unaddressed(content)
        shown.title = "Ferryx"
        shown.subtitle = ""
        shown.body = "You have a new update. Open Ferryx to view."
        return shown
    }

    /// Only what was verified may decide where a tap leads, and which alerts belong together.
    private static func unaddressed(_ content: UNNotificationContent) -> UNMutableNotificationContent {
        let shown = copy(content)
        shown.threadIdentifier = ""
        for field in ["url", "ferryx_grant", "structural_key"] { shown.userInfo[field] = nil }
        return shown
    }

    /// iOS has no way to show nothing here; without text and sound nothing appears.
    private static func silent(_ content: UNNotificationContent) -> UNNotificationContent {
        let shown = unaddressed(content)
        shown.title = ""
        shown.subtitle = ""
        shown.body = ""
        shown.badge = nil
        shown.sound = nil
        shown.interruptionLevel = .passive
        return shown
    }

    private static func copy(_ content: UNNotificationContent) -> UNMutableNotificationContent {
        (content.mutableCopy() as? UNMutableNotificationContent) ?? UNMutableNotificationContent()
    }

    private static func text(_ value: String?) -> String? {
        let trimmed = value?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
        return trimmed.isEmpty ? nil : trimmed
    }
}
