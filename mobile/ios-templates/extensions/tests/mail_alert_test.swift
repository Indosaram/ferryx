import Foundation

private func expect<T: Equatable>(_ actual: T, _ expected: T, _ name: String) {
    if actual != expected {
        print("FAIL \(name): expected \(expected), got \(actual)")
        exit(1)
    }
}

private final class World {
    var announced: Set<String> = []
    var history: String? = "10"
    var offline = false
    var added: [String] = []
    var historyExpired = false
    var scheduledSyncs = 0
    var rule = MailAlertRule()
    var subject = "=?UTF-8?B?7JWI64WV?="
    var references = ""

    func environment(_ accounts: [MailAlertAccount]) -> MailAlertEnvironment {
        MailAlertEnvironment(
            accounts: { accounts },
            rule: { _ in self.rule },
            saveRefreshToken: { _, _ in },
            isAnnounced: { self.announced.contains($0) },
            historyID: { _ in self.history },
            setHistoryID: { self.history = $1 },
            send: { request in
                if self.offline { return nil }
                let url = request.url!.absoluteString
                let body: [String: Any]
                if url.hasSuffix("/token") {
                    body = ["access_token": "t"]
                } else if url.hasSuffix("/profile") {
                    body = ["historyId": "20"]
                } else if url.contains("/history?") {
                    if self.historyExpired { return (404, Data()) }
                    let messages = self.added.map { ["message": ["id": $0, "labelIds": ["INBOX", "UNREAD"]] as [String: Any]] }
                    body = ["historyId": "11", "history": [["messagesAdded": messages]]]
                } else {
                    body = ["payload": ["headers": [
                        ["name": "From", "value": "Kim <kim@example.invalid>"],
                        ["name": "Subject", "value": self.subject],
                        ["name": "Message-ID", "value": "<1@x>"],
                        ["name": "References", "value": self.references],
                        ["name": "To", "value": "\"Lee, Min\" <min@example.invalid>, two@example.invalid"],
                    ]]]
                }
                return (200, try! JSONSerialization.data(withJSONObject: body))
            },
            now: Date.init,
            scheduleSync: { self.scheduledSyncs += 1 }
        )
    }
}

@main
private enum MailAlertTest {
    static func main() {
        let account = MailAlertAccount(account_id: "a", provider: "gmail", handle: "h", client_id: "c", client_secret: "", refresh_token: "r")
        let key = MailAlert.notificationKey(accountID: "a", messageID: "<1@x>")
        expect(key, "mail-new:0b5af033c02a935cc0f5e6904245d1cc78657039374e69430bd4fff220a99770", "key shared with Rust")

        let world = World()
        expect(MailAlert.check(handle: "h", environment: world.environment([])), .unavailable, "logged-out account")
        expect(MailAlert.check(handle: "h", environment: world.environment([account])), .nonArrival, "non-arrival")

        world.added = ["m1"]
        expect(MailAlert.check(handle: "h", environment: world.environment([account])), .arrival(key: key, title: "Kim", body: "안녕"), "arrival")

        world.rule = MailAlertRule(mode: "people")
        expect(MailAlert.check(handle: "h", environment: world.environment([account])), .arrival(key: key, title: "Kim", body: "안녕"), "people only keeps a person")
        world.subject = "Weekly digest"
        expect(MailAlert.check(handle: "h", environment: world.environment([account])), .filtered, "people only drops a newsletter")
        world.rule = MailAlertRule(preview: "generic", newMail: "새 메일")
        expect(MailAlert.check(handle: "h", environment: world.environment([account])), .arrival(key: key, title: "Ferryx", body: "새 메일"), "generic preview")
        world.rule = MailAlertRule()
        world.subject = "=?UTF-8?B?7JWI64WV?="

        // The same list as `the_classes_the_extension_repeats` in `alert_policy.rs`.
        for (from, subject, category) in [
            ("noreply@x.example", "Hi", "notification"),
            ("a@x.example", "Security alert", "notification"),
            ("newsletter@shop.example", "Hi", "newsletter"),
            ("a@x.example", "Weekly Digest", "newsletter"),
            ("deals@shop.example", "Hi", "promotion"),
            ("a@x.example", "50% off today", "promotion"),
            ("kim@example.com", "Lunch?", "personal"),
        ] {
            expect(MailAlert.category(from: from, subject: subject), category, "\(from) \(subject)")
        }

        world.announced = [key]
        expect(MailAlert.check(handle: "h", environment: world.environment([account])), .duplicate, "duplicate")

        var blocking = account
        blocking.blocked = ["kim@example.invalid"]
        world.announced = []
        expect(MailAlert.check(handle: "h", environment: world.environment([blocking])), .duplicate, "blocked sender")

        var muting = account
        muting.muted = [MailAlert.notificationKey(accountID: "a", messageID: "<root@x>")]
        world.references = "<root@x> <mid@x>"
        expect(MailAlert.check(handle: "h", environment: world.environment([muting])), .filtered, "reply in a muted thread")
        world.references = "<else@x>"
        expect(MailAlert.check(handle: "h", environment: world.environment([muting])), .arrival(key: key, title: "Kim", body: "안녕"), "another thread")

        func ruled(_ field: String, _ op: String, _ value: String) -> MailAlertAccount {
            var ruled = account
            ruled.rules = [MailAlertFilterRule(conditions: [.init(field: field, operator: op, value: value)], moves: true, stops: false)]
            return ruled
        }
        expect(MailAlert.check(handle: "h", environment: world.environment([ruled("to", "equals", "MIN@example.invalid")])), .filtered, "rule-moved mail")
        let synced = world.scheduledSyncs
        expect(MailAlert.check(handle: "h", environment: world.environment([ruled("body", "contains", "x")])), .unavailable, "a body rule is left to the app")
        expect(world.scheduledSyncs, synced + 1, "the app is asked to decide")

        let keep = MailAlertFilterRule(conditions: [.init(field: "from", operator: "contains", value: "kim")], stops: true)
        let drop = MailAlertFilterRule(conditions: [.init(field: "from", operator: "contains", value: "")], moves: true, stops: false)
        expect(MailAlert.ruleHides([keep, drop], from: "kim@x", to: [], subject: ""), false, "stop before a delete")
        expect(MailAlert.ruleHides([drop], from: "kim@x", to: [], subject: ""), true, "empty value matches")

        let scheduled = world.scheduledSyncs
        world.historyExpired = true
        expect(MailAlert.check(handle: "h", environment: world.environment([account])), .unavailable, "stale cursor")
        expect(world.scheduledSyncs, scheduled + 1, "a stale cursor schedules a sync")
        expect(world.history, "20", "a stale cursor restarts")
        world.historyExpired = false

        world.offline = true
        expect(MailAlert.check(handle: "h", environment: world.environment([account])), .unavailable, "timeout")

        for filtering in [true, false] {
            expect(MailAlert.suppresses(.nonArrival, kind: "gmail-changed", filtering: filtering), filtering, "gmail non-arrival")
            expect(MailAlert.suppresses(.unavailable, kind: "gmail-changed", filtering: filtering), false, "unknown is shown")
            expect(MailAlert.suppresses(.nonArrival, kind: "outlook-arrived", filtering: filtering), false, "outlook is shown")
            for kind in ["gmail-changed", "outlook-arrived"] {
                expect(MailAlert.suppresses(.filtered, kind: kind, filtering: filtering), filtering, "filtered \(kind)")
            }
        }

        for filtering in [true, false] {
            expect(MailAlert.sealedDelivery(announced: false, filtering: filtering), .announce, "new sealed alert")
        }
        expect(MailAlert.sealedDelivery(announced: true, filtering: true), .withdraw, "announced, filtered")
        expect(MailAlert.sealedDelivery(announced: true, filtering: false), .quiet, "announced, shown quietly")

        expect(MailAlert.appending("b", to: ["a", "b"]), ["a", "b"], "ledger keeps one entry")
        expect(MailAlert.watchedKey("h"), "ferryx.mail.watched.h", "watched key shared with Rust")
        print("mail_alert_test passed")
    }
}
