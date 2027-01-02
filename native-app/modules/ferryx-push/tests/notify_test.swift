import CryptoKit
import Foundation
import UserNotifications

// The notify extension over alerts that Rust sealed (contracts/notification-wire-vectors.json), run by
// mobile/scripts/native-tests.mjs on a Mac.

private func check(_ condition: Bool, _ what: String) {
    guard condition else {
        print("FAILED: \(what)")
        exit(1)
    }
}

private final class Mail: NotifyMailHandler {
    var signals = 0
    var sealed: [SealedMailAlert] = []
    var takes = true

    init() {}
    func handle(_ content: UNNotificationContent, deliver: @escaping (UNNotificationContent) -> Void) -> Bool {
        signals += 1
        if takes { deliver(content) }
        return takes
    }
    func handle(sealed alert: SealedMailAlert, content: UNNotificationContent, deliver: @escaping (UNNotificationContent) -> Void) {
        sealed.append(alert)
        let shown = content.mutableCopy() as! UNMutableNotificationContent
        shown.title = alert.sender
        deliver(shown)
    }
    func expire() -> Bool { false }
}

private struct Phone {
    static let grant = "dev-grant-01"
    static let generic = "You have a new update. Open Ferryx to view."
    let folder = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
    let key: Data
    var mail: Mail?

    func service(ledger: Bool = true, withdraw: @escaping (String, @escaping () -> Void) -> Void = { _, done in done() }) -> NotificationService {
        let store = PushStore(ledgerURL: ledger ? folder.appendingPathComponent("push/ledger.json") : nil) { $0 == Self.grant ? key : nil }
        return NotificationService(store: store, mail: mail, withdraw: withdraw)
    }

    /// What iOS shows for a push with `userInfo`.
    func show(_ userInfo: [String: Any], by service: NotificationService? = nil) -> UNNotificationContent {
        let content = UNMutableNotificationContent()
        content.title = "From the server"
        content.body = "From the server"
        content.subtitle = "From the server"
        content.sound = .default
        content.userInfo = userInfo
        var shown: [UNNotificationContent] = []
        (service ?? self.service()).receive(content) { shown.append($0) }
        check(shown.count == 1, "iOS gets one answer, not \(shown.count)")
        return shown[0]
    }

    func seal(_ seq: UInt64, _ plaintext: String, kind: String = "decision") throws -> [String: Any] {
        let nonce = Data(repeating: UInt8(seq), count: 12)
        let aad = try SealedPush.canonicalAAD(version: 1, grant: Self.grant, id: "id-\(seq)", kind: kind, seq: seq, structuralKey: "s")
        let box = try AES.GCM.seal(Data(plaintext.utf8), using: SymmetricKey(data: SealedPush.derivePushKey(masterKey: key)), nonce: AES.GCM.Nonce(data: nonce), authenticating: aad)
        return [
            "v": 1, "grant": Self.grant, "id": "id-\(seq)", "kind": kind, "seq": seq, "structural_key": "s",
            "nonce": SealedPush.base64URLEncode(nonce), "ct": SealedPush.base64URLEncode(box.ciphertext + box.tag),
        ]
    }
}

@main
struct NotifyTest {
    static func main() throws {
        let file = try JSONSerialization.jsonObject(with: Data(contentsOf: URL(fileURLWithPath: CommandLine.arguments[1]))) as! [String: Any]
        let vectors = file["sealedPush"] as! [String: Any]
        let key = SealedPush.base64URLDecode(vectors["masterKeyB64url"] as! String)!
        func envelope(_ name: String) -> [String: Any] { ((vectors[name] as! [String: Any])["apns"] as! [String: Any])["envelope"] as! [String: Any] }
        let alert = vectors["alert"] as! [String: Any]
        let words = try JSONSerialization.jsonObject(with: Data((alert["plaintext"] as! String).utf8)) as! [String: Any]

        var phone = Phone(key: key)
        var shown = phone.show(["envelope": envelope("alert")])
        check(shown.title == words["title"] as? String && shown.body == words["body"] as? String, "a sealed alert shows its own words")
        check(shown.userInfo["url"] as? String == alert["expectedUrl"] as? String, "it leads to its own link")
        check(shown.userInfo["ferryx_grant"] as? String == Phone.grant && shown.threadIdentifier == "decision:sess-abc:tool_approval", "it names its computer and its group")
        check(shown.subtitle == "", "the server adds no words of its own")
        check(shown.interruptionLevel == .timeSensitive, "it is as loud as it says")
        shown = phone.show(["envelope": envelope("alert"), "url": "/?panel=mail", "ferryx_grant": "x"])
        check(shown.title == "Ferryx" && shown.body == Phone.generic && shown.userInfo["url"] == nil && shown.userInfo["ferryx_grant"] == nil, "a replay shows nothing of itself")

        phone = Phone(key: key)
        for (field, value) in [("seq", 44), ("kind", "finished"), ("structural_key", "x"), ("ct", envelope("clear")["ct"]!), ("grant", "stranger")] as [(String, Any)] {
            var changed = envelope("alert")
            changed[field] = value
            check(phone.show(["envelope": changed]).body == Phone.generic, "a changed \(field) shows nothing of the alert")
        }
        check(phone.show([:]).body == Phone.generic, "a push without an envelope shows no words of the server")
        check(phone.show(["envelope": envelope("alert")], by: phone.service(ledger: false)).body == Phone.generic, "without the App Group nothing opens")
        check(phone.show(["envelope": envelope("alert")]).title == words["title"] as? String, "none of them used up the genuine one")

        phone = Phone(key: key)
        var withdrawn: [String] = []
        let service = phone.service { structuralKey, done in withdrawn.append(structuralKey); done() }
        var forged = envelope("clear")
        forged["structural_key"] = "other"
        check(phone.show(["envelope": forged], by: service).body == "" && withdrawn.isEmpty, "a forged withdrawal takes nothing away and shows nothing")
        shown = phone.show(["envelope": envelope("clear")], by: service)
        check(withdrawn == ["decision:sess-abc:tool_approval"] && shown.title == "" && shown.sound == nil, "a withdrawal takes its alert away in silence")

        let mailWords = #"{"title":"Ann","body":"Lunch?","mail_key":"m1","account":"a1","category":"primary"}"#
        check(phone.show(["envelope": try phone.seal(50, mailWords)]).body == Phone.generic, "mail without the mail feature says only that there is something")
        let mail = Mail()
        phone.mail = mail
        check(phone.show(["envelope": try phone.seal(51, mailWords)]).title == "Ann", "the mail feature shows its own alert")
        check(mail.sealed.first?.key == "m1" && mail.sealed.first?.subject == "Lunch?", "it gets what was sealed")
        check(phone.show(["ferryx": ["kind": "gmail-changed"]]).title == "From the server" && mail.signals == 1, "it gets the signals of the relay")
        check(phone.show(["ferryx": ["kind": "sealed-envelope"], "envelope": try phone.seal(52, #"{"title":"T","loudness":"passive"}"#)]).title == "T", "the relay can pass a sealed alert on")
        mail.takes = false
        shown = phone.show(["ferryx": ["kind": "renew"], "url": "/?panel=decision", "ferryx_grant": "x"])
        check(shown.title == "From the server", "a signal nobody takes keeps its own text")
        check(shown.userInfo["url"] == nil && shown.userInfo["ferryx_grant"] == nil, "a signal does not say where a tap leads")

        // A handler that never answers, then the end of the time.
        final class Stuck: NotifyMailHandler {
            init() {}
            func handle(_: UNNotificationContent, deliver _: @escaping (UNNotificationContent) -> Void) -> Bool { true }
            func handle(sealed _: SealedMailAlert, content _: UNNotificationContent, deliver _: @escaping (UNNotificationContent) -> Void) {}
            func expire() -> Bool { false }
        }
        let store = PushStore(ledgerURL: phone.folder.appendingPathComponent("late.json")) { _ in key }
        let late = NotificationService(store: store, mail: Stuck(), withdraw: { _, done in done() })
        let content = UNMutableNotificationContent()
        content.userInfo = ["envelope": try phone.seal(53, mailWords)]
        var answers: [UNNotificationContent] = []
        late.receive(content) { answers.append($0) }
        check(answers.isEmpty, "nothing is shown before the handler answers")
        late.serviceExtensionTimeWillExpire()
        late.serviceExtensionTimeWillExpire()
        check(answers.count == 1 && answers[0].body == Phone.generic, "out of time, the generic text is shown once")
        print("notify_test passed")
    }
}
