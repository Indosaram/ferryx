// swiftc mobile/ios-templates/extensions/shared/MailAlert.swift native-app/targets/notify/NotifyMailHandler.swift
//   ../MailAlertHandler.swift <this file>
import Foundation
import UserNotifications

private func expect<T: Equatable>(_ actual: T, _ expected: T, _ name: String) {
    if actual != expected {
        print("FAIL \(name): expected \(expected), got \(actual)")
        exit(1)
    }
}

private final class World {
    var rule = MailAlertRule()
    var announced: Set<String> = []
    var recorded: [String] = []
    var watched: [String] = []
    /// What the provider answers; nil is an offline phone.
    var online = true
    var arrived = true
    /// The first request waits here, so that a test can end the extension's time in between.
    var gate: DispatchSemaphore?
    let asked = DispatchSemaphore(value: 0)

    func handler(filtering: Bool) -> MailAlertHandler {
        let account = MailAlertAccount(
            account_id: "a", provider: "gmail", handle: "h", client_id: "c", client_secret: "", refresh_token: "r")
        let environment = MailAlertEnvironment(
            accounts: { [account] },
            rule: { _ in self.rule },
            saveRefreshToken: { _, _ in },
            isAnnounced: { self.announced.contains($0) },
            historyID: { _ in "10" },
            setHistoryID: { _, _ in },
            send: { request in
                self.asked.signal()
                self.gate?.wait()
                return self.online ? self.answer(request.url!.absoluteString) : nil
            },
            now: Date.init,
            scheduleSync: {}
        )
        return MailAlertHandler(
            environment: environment, filtering: filtering,
            recordAnnounced: { self.recorded.append($0) }, recordWatched: { self.watched.append($0) })
    }

    private func answer(_ url: String) -> (status: Int, body: Data) {
        let body: [String: Any]
        if url.hasSuffix("/token") {
            body = ["access_token": "t"]
        } else if url.contains("/history?") {
            let message: [String: Any] = ["message": ["id": "m", "labelIds": ["INBOX", "UNREAD"]] as [String: Any]]
            body = ["historyId": "11", "history": arrived ? [["messagesAdded": [message]]] : []]
        } else {
            body = [
                "id": "m", "labelIds": ["INBOX", "UNREAD"],
                "payload": ["headers": [
                    ["name": "From", "value": "Ada <ada@example.com>"],
                    ["name": "Subject", "value": "Lunch"],
                    ["name": "Message-ID", "value": "<m@example.com>"],
                ]],
            ]
        }
        return (200, try! JSONSerialization.data(withJSONObject: body))
    }
}

private func push(_ kind: String?, mailbox: String? = "h") -> UNMutableNotificationContent {
    let content = UNMutableNotificationContent()
    content.title = "Ferryx"
    content.body = "New mail"
    content.sound = .default
    var signal: [String: Any] = [:]
    signal["kind"] = kind
    signal["mailbox"] = mailbox
    content.userInfo = kind == nil ? [:] : ["ferryx": signal]
    return content
}

private func delivered(_ world: World, _ kind: String, filtering: Bool = false) -> UNNotificationContent {
    let done = DispatchSemaphore(value: 0)
    var shown: UNNotificationContent?
    expect(world.handler(filtering: filtering).handle(push(kind)) { shown = $0; done.signal() }, true, "\(kind) is mail")
    done.wait()
    return shown!
}

private func sealed(_ world: World, filtering: Bool) -> UNNotificationContent {
    var shown: UNNotificationContent?
    world.handler(filtering: filtering).handle(
        sealed: SealedMailAlert(key: "k", accountID: "a", category: "personal", sender: "Ada", subject: "Lunch"), content: push(nil)
    ) { shown = $0 }
    return shown!
}

@main
private enum Tests {
    static func main() {
        expect(NotifyHandlers.mail() is MailAlertHandler, true, "the extension finds the handler by its name")

        let other = World().handler(filtering: false)
        expect(other.handle(push(nil)) { _ in }, false, "a push without a signal is not mail")
        expect(other.handle(push("sealed-envelope")) { _ in }, false, "a sealed envelope is unsealed first")

        var world = World()
        var shown = delivered(world, "gmail-changed")
        expect([shown.title, shown.body], ["Ada", "Lunch"], "the message is named")
        expect(world.recorded.count, 1, "and recorded as announced")

        world = World()
        var recordedFirst = false
        expect(world.handler(filtering: false).handle(push("watched-arrived")) { _ in recordedFirst = world.watched == ["h"] }, true, "a watched signal is mail")
        expect(recordedFirst, true, "it is recorded before iOS may end the process")

        world = World()
        world.online = false
        shown = delivered(world, "gmail-changed")
        expect([shown.title, shown.body], ["Ferryx", "New mail"], "offline, the relay's text stands")
        expect(world.recorded, [], "and nothing is recorded")

        world = World()
        world.arrived = false
        expect(delivered(world, "gmail-changed", filtering: true).title, "", "a change that is no arrival shows nothing")
        expect(delivered(world, "gmail-changed").title, "Ferryx", "without the entitlement it shows the relay's text")

        world = World()
        world.rule = MailAlertRule(mode: "off")
        shown = delivered(world, "gmail-changed")
        expect(shown.sound == nil, true, "a filtered message makes no sound")
        expect(shown.body, "New mail", "and is not named")

        world = World()
        expect(delivered(world, "watched-arrived").body, "New mail", "a watched mailbox keeps the relay's text")
        expect(world.watched, ["h"], "and the next sync fills its slot")

        // The extension's time ends while the provider has not answered: one delivery, nothing recorded.
        world = World()
        let gate = DispatchSemaphore(value: 0)
        world.gate = gate
        let slow = world.handler(filtering: false)
        var deliveries: [String] = []
        expect(slow.handle(push("gmail-changed")) { deliveries.append($0.body) }, true, "a slow signal is mail")
        world.asked.wait()
        expect(slow.expire(), true, "the relay's text is delivered at the end")
        world.gate = nil
        gate.signal()
        world.asked.wait()
        expect(deliveries, ["New mail"], "once")
        expect(slow.expire(), false, "a second end delivers nothing")

        world = World()
        shown = sealed(world, filtering: false)
        expect([shown.title, shown.body], ["Ada", "Lunch"], "a computer's alert is shown")
        expect(world.recorded, ["k"], "and recorded")
        world.announced = ["k"]
        expect(sealed(world, filtering: true).title, "", "an announced one is withdrawn")
        expect(sealed(world, filtering: false).sound == nil, true, "or silent")
        world.rule = MailAlertRule(mode: "people", preview: "generic", newMail: "New")
        world.announced = []
        expect(sealed(world, filtering: false).body, "New", "the preview setting hides the message")
        print("mail alert handler: all passed")
    }
}
