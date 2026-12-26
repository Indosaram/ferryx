#if canImport(BackgroundTasks)
import BackgroundTasks
#endif
import CryptoKit
import Foundation
#if canImport(Security)
import Security
#endif

/// The notification extension's small metadata request behind a mail signal, without the Rust
/// engine. Credentials come from the shared-Keychain item `mail/alerts/extension.rs` writes;
/// the announced keys are the App Group list `mail/arrivals_ios.rs` writes.
public struct MailAlertAccount: Codable, Equatable {
    public let account_id: String
    public let provider: String
    public let handle: String
    public let client_id: String
    public let client_secret: String
    public var refresh_token: String
    /// Sender addresses this account blocked, lowercased.
    public var blocked: [String]? = nil
    /// `MailAlert.notificationKey` of every known message of a muted thread.
    public var muted: [String]? = nil
    public var rules: [MailAlertFilterRule]? = nil
}

/// `AlertFilterRule` in `ferryx-mail`, in priority order.
public struct MailAlertFilterRule: Codable, Equatable {
    public struct Condition: Codable, Equatable {
        public let field: String
        public let `operator`: String
        public let value: String
    }

    public let conditions: [Condition]
    public var moves: Bool? = nil
    public var read: Bool? = nil
    public let stops: Bool
}

/// One account's alert setting as `mail/alerts/rules.rs` publishes it.
public struct MailAlertRule: Codable, Equatable {
    /// `off`, `all` or `people`.
    public let mode: String
    /// `sender_subject`, `sender_only` or `generic`.
    public let preview: String
    public let newMail: String

    public init(mode: String = "all", preview: String = "sender_subject", newMail: String = "New mail") {
        self.mode = mode
        self.preview = preview
        self.newMail = newMail
    }
}

public enum MailAlertResult: Equatable {
    /// A message nobody announced yet; `key` is recorded once it is delivered.
    case arrival(key: String, title: String, body: String)
    /// The provider's history holds no new unread Inbox message.
    case nonArrival
    /// Every new message was already announced.
    case duplicate
    /// Mail arrived, and the account's setting alerts for none of it.
    case filtered
    /// Logged out, locked, offline, too slow or a stale cursor: nothing is known.
    case unavailable
}

/// What becomes of a watching computer's sealed new-mail alert.
public enum SealedMailDelivery: Equatable {
    /// Shown as sent; the key is recorded once it is delivered.
    case announce
    /// Already announced and nothing may be shown (filtering entitlement).
    case withdraw
    /// Already announced, but the extension must show something: no sound, passive.
    case quiet
}

public struct MailAlertEnvironment {
    public var accounts: () -> [MailAlertAccount]
    /// The default rule for an account nothing was published for.
    public var rule: (_ accountID: String) -> MailAlertRule
    public var saveRefreshToken: (_ accountID: String, _ token: String) -> Void
    public var isAnnounced: (_ key: String) -> Bool
    public var historyID: (_ accountID: String) -> String?
    public var setHistoryID: (_ accountID: String, _ historyID: String?) -> Void
    /// Blocks; `nil` on a transport failure or timeout.
    public var send: (URLRequest) -> (status: Int, body: Data)?
    public var now: () -> Date
    /// Asks for the app's background sync as soon as iOS allows.
    public var scheduleSync: () -> Void
}

public enum MailAlert {
    public static let ledgerKey = "ferryx.mail.notified"
    /// `RULES_KEY` in `src-tauri/src/mail/arrivals_ios.rs`.
    public static let rulesKey = "ferryx.mail.rules"
    static let ledgerLimit = 500
    /// `watched_key` in `src-tauri/src/mail/arrivals_ios.rs`.
    public static func watchedKey(_ handle: String) -> String { "ferryx.mail.watched.\(handle)" }
    static var noSubject: String { NSLocalizedString("mail_no_subject", value: "(No subject)", comment: "") }
    /// `REFRESH_TASK_ID` in `src-tauri/src/push/mod.rs`; the app registers its handler.
    static let refreshTaskID = "com.ferryx.mobile.refresh"
    static let requestTimeout: TimeInterval = 6
    /// A Graph message older than this is not what woke the phone.
    static let outlookWindow: TimeInterval = 10 * 60

    /// Must equal `notification_key` in `src-tauri/src/mail/arrivals.rs`.
    public static func notificationKey(accountID: String, messageID: String) -> String {
        var id = messageID.trimmingCharacters(in: .whitespacesAndNewlines)
        if id.hasPrefix("<") { id.removeFirst() }
        if id.hasSuffix(">") { id.removeLast() }
        var input = Data(accountID.utf8)
        input.append(0)
        input.append(Data(id.utf8))
        return "mail-new:" + SHA256.hash(data: input).map { String(format: "%02x", $0) }.joined()
    }

    /// Whether the notification is withdrawn: mail the setting does not alert for, or a Gmail
    /// change that is no arrival, and only with the filtering entitlement, which alone lets an
    /// extension show nothing.
    public static func suppresses(_ result: MailAlertResult, kind: String, filtering: Bool) -> Bool {
        guard filtering else { return false }
        if result == .filtered { return true }
        return kind == "gmail-changed" && (result == .nonArrival || result == .duplicate)
    }

    /// `heuristic_classify` of `ferryx-mail`, the Smart Inbox class of a message.
    public static func category(from address: String, subject: String) -> String {
        let from = address.lowercased()
        let subject = subject.lowercased()
        func any(_ text: String, _ words: [String]) -> Bool { words.contains { text.contains($0) } }
        if any(from, ["noreply", "no-reply", "notifications@", "alert@", "notify@"])
            || any(subject, ["notification", "alert:", "security alert", "password reset", "verification code", "confirm your"]) {
            return "notification"
        }
        if any(from, ["newsletter", "digest@", "weekly@", "updates@"])
            || any(subject, ["newsletter", "weekly digest", "monthly update", "unsubscribe"]) {
            return "newsletter"
        }
        if any(from, ["promo", "marketing@", "deals@", "offers@", "sales@"])
            || any(subject, ["% off", "limited time", "free shipping", "exclusive offer", "deal", "discount", "coupon"]) {
            return "promotion"
        }
        return "personal"
    }

    /// Whether the account's rules keep a new message from being announced, as
    /// `evaluate_rules_for_email_in_tx` would; `nil` when that needs more than the headers
    /// (the body, or attachments).
    public static func ruleHides(_ rules: [MailAlertFilterRule], from: String, to: [String], subject: String) -> Bool? {
        var moved = false
        var read = false
        for rule in rules {
            var unknown = false
            var matches = true
            for condition in rule.conditions {
                switch holds(condition, from: from, to: to, subject: subject) {
                case false?: matches = false
                case nil: unknown = true
                default: break
                }
            }
            if !matches { continue }
            if unknown { return nil }
            moved = rule.moves ?? moved
            read = rule.read ?? read
            if rule.stops { break }
        }
        return moved || read
    }

    private static func holds(_ condition: MailAlertFilterRule.Condition, from: String, to: [String], subject: String) -> Bool? {
        let expected = condition.value.lowercased()
        func value(_ text: String) -> Bool {
            let text = text.lowercased()
            // Rust finds the empty string everywhere; Foundation's `contains` does not.
            switch condition.`operator` {
            case "contains", "matches_regex": return expected.isEmpty || text.contains(expected)
            case "not_contains": return !expected.isEmpty && !text.contains(expected)
            case "equals": return text == expected
            case "not_equals": return text != expected
            case "starts_with": return text.hasPrefix(expected)
            case "ends_with": return text.hasSuffix(expected)
            default: return false
            }
        }
        switch condition.field {
        case "from": return value(from)
        case "to": return to.contains(where: value)
        case "subject": return value(subject)
        case "body", "has_attachment": return nil
        default: return false
        }
    }

    /// Whether the message or one it answers belongs to a muted thread.
    static func isMuted(_ account: MailAlertAccount, messageIDs: [String]) -> Bool {
        guard let muted = account.muted, !muted.isEmpty else { return false }
        let muted_keys = Set(muted)
        return messageIDs.contains { muted_keys.contains(notificationKey(accountID: account.account_id, messageID: $0)) }
    }

    /// The Message-IDs of an `In-Reply-To` or `References` header.
    static func messageIDs(_ header: String) -> [String] {
        header.split(whereSeparator: { $0.isWhitespace || $0 == "," }).map(String.init)
    }

    /// The addresses of a `To` header; commas inside a quoted display name do not split.
    static func addressList(_ header: String) -> [String] {
        var quoted = false
        return header.split(whereSeparator: { character in
            if character == "\"" { quoted.toggle() }
            return character == "," && !quoted
        }).map { senderAddress(String($0)).trimmingCharacters(in: .whitespaces) }
    }

    /// The title and body of one message's alert, `nil` for none: `AlertRule::alert` in
    /// `ferryx-mail`.
    public static func shown(_ rule: MailAlertRule, category: String, sender: String, subject: String) -> (title: String, body: String)? {
        if rule.mode == "off" { return nil }
        if rule.mode == "people" && ["newsletter", "promotion", "notification"].contains(category) { return nil }
        switch rule.preview {
        case "sender_only": return (sender, rule.newMail)
        case "generic": return ("Ferryx", rule.newMail)
        default:
            let subject = subject.trimmingCharacters(in: .whitespacesAndNewlines)
            return (sender, subject.isEmpty ? noSubject : subject)
        }
    }

    public static func sealedDelivery(announced: Bool, filtering: Bool) -> SealedMailDelivery {
        if !announced { return .announce }
        return filtering ? .withdraw : .quiet
    }

    public static func appending(_ key: String, to ledger: [String]) -> [String] {
        Array((ledger.filter { $0 != key } + [key]).suffix(ledgerLimit))
    }

    public static func check(handle: String, environment: MailAlertEnvironment) -> MailAlertResult {
        guard let account = environment.accounts().first(where: { $0.handle == handle }),
              let token = accessToken(account, environment)
        else { return .unavailable }
        switch account.provider {
        case "gmail": return gmail(account, token, environment)
        case "outlook": return outlook(account, token, environment)
        default: return .unavailable
        }
    }

    private static func accessToken(_ account: MailAlertAccount, _ environment: MailAlertEnvironment) -> String? {
        let outlook = account.provider == "outlook"
        let endpoint = outlook
            ? "https://login.microsoftonline.com/common/oauth2/v2.0/token"
            : "https://oauth2.googleapis.com/token"
        var form = [
            ("grant_type", "refresh_token"),
            ("client_id", account.client_id),
            ("refresh_token", account.refresh_token),
        ]
        if !account.client_secret.isEmpty { form.append(("client_secret", account.client_secret)) }
        if outlook { form.append(("scope", "https://graph.microsoft.com/Mail.ReadBasic offline_access")) }
        var allowed = CharacterSet.alphanumerics
        allowed.insert(charactersIn: "-._~")
        guard let url = URL(string: endpoint) else { return nil }
        var request = URLRequest(url: url, timeoutInterval: requestTimeout)
        request.httpMethod = "POST"
        request.setValue("application/x-www-form-urlencoded", forHTTPHeaderField: "Content-Type")
        request.httpBody = Data(form.map { name, value in
            "\(name)=\(value.addingPercentEncoding(withAllowedCharacters: allowed) ?? "")"
        }.joined(separator: "&").utf8)
        guard let json = object(environment.send(request)),
              let token = json["access_token"] as? String
        else { return nil }
        if let rotated = json["refresh_token"] as? String, rotated != account.refresh_token {
            environment.saveRefreshToken(account.account_id, rotated)
        }
        return token
    }

    private static func object(_ response: (status: Int, body: Data)?) -> [String: Any]? {
        guard let response, response.status == 200 else { return nil }
        return (try? JSONSerialization.jsonObject(with: response.body)) as? [String: Any]
    }

    private static func get(_ url: String, _ token: String, _ environment: MailAlertEnvironment) -> (status: Int, body: Data)? {
        guard let url = URL(string: url) else { return nil }
        var request = URLRequest(url: url, timeoutInterval: requestTimeout)
        request.setValue("Bearer \(token)", forHTTPHeaderField: "Authorization")
        return environment.send(request)
    }

    private static func gmail(_ account: MailAlertAccount, _ token: String, _ environment: MailAlertEnvironment) -> MailAlertResult {
        let base = "https://gmail.googleapis.com/gmail/v1/users/me"
        func restartCursor() {
            let profile = object(get("\(base)/profile", token, environment))
            environment.setHistoryID(account.account_id, profile?["historyId"] as? String)
        }
        guard let cursor = environment.historyID(account.account_id) else {
            restartCursor()
            return .unavailable
        }
        let response = get("\(base)/history?startHistoryId=\(cursor)&historyTypes=messageAdded&labelId=INBOX", token, environment)
        if response?.status == 404 {
            // Stale: start over from now, and let the app's sync find what is in between.
            restartCursor()
            environment.scheduleSync()
            return .unavailable
        }
        guard let page = object(response), let current = page["historyId"] as? String else { return .unavailable }
        let added = (page["history"] as? [[String: Any]] ?? [])
            .flatMap { $0["messagesAdded"] as? [[String: Any]] ?? [] }
            .compactMap { $0["message"] as? [String: Any] }
            // The API only promises `id` and `threadId` here; the message itself is checked below.
            .filter { isUnreadInbox($0) }
            .compactMap { $0["id"] as? String }
        let rule = environment.rule(account.account_id)
        var filtered = false
        var undecided = false
        for id in added.reversed().prefix(3) {
            let url = "\(base)/messages/\(id)?format=metadata&metadataHeaders=From&metadataHeaders=Subject&metadataHeaders=Message-ID"
                + "&metadataHeaders=To&metadataHeaders=In-Reply-To&metadataHeaders=References"
            let response = get(url, token, environment)
            // Deleted since it arrived.
            if response?.status == 404 { continue }
            guard let message = object(response),
                  let payload = message["payload"] as? [String: Any],
                  let headers = payload["headers"] as? [[String: String]]
            else { return .unavailable }
            func header(_ name: String) -> String {
                headers.first { $0["name"]?.caseInsensitiveCompare(name) == .orderedSame }?["value"] ?? ""
            }
            if !isUnreadInbox(message) || isBlocked(senderAddress(header("From")), account) { continue }
            let messageID = header("Message-ID")
            guard !messageID.isEmpty else { return .unavailable }
            let key = notificationKey(accountID: account.account_id, messageID: messageID)
            if environment.isAnnounced(key) { continue }
            let subject = decodeWords(header("Subject"))
            let thread = [messageID] + messageIDs(header("In-Reply-To")) + messageIDs(header("References"))
            if isMuted(account, messageIDs: thread) {
                filtered = true
                continue
            }
            switch ruleHides(account.rules ?? [], from: senderAddress(header("From")), to: addressList(header("To")), subject: subject) {
            case true?:
                filtered = true
                continue
            case nil:
                undecided = true
                continue
            default:
                break
            }
            let kind = category(from: senderAddress(header("From")), subject: subject)
            guard let alert = shown(rule, category: kind, sender: senderName(header("From")), subject: subject) else {
                filtered = true
                continue
            }
            environment.setHistoryID(account.account_id, current)
            return .arrival(key: key, title: alert.title, body: alert.body)
        }
        if undecided {
            // Only the app can tell: the relay's text stands and its sync decides.
            environment.setHistoryID(account.account_id, current)
            environment.scheduleSync()
            return .unavailable
        }
        // More history than one page holds, or than was looked at beside filtered mail, is not
        // proof of anything.
        if page["nextPageToken"] != nil || (filtered && added.count > 3) { return .unavailable }
        environment.setHistoryID(account.account_id, current)
        if filtered { return .filtered }
        return added.isEmpty ? .nonArrival : .duplicate
    }

    /// True also when the labels are not part of the answer.
    private static func isUnreadInbox(_ message: [String: Any]) -> Bool {
        guard let labels = message["labelIds"] as? [String] else { return true }
        return labels.contains("INBOX") && labels.contains("UNREAD")
    }

    private static func isBlocked(_ address: String, _ account: MailAlertAccount) -> Bool {
        account.blocked?.contains(address.trimmingCharacters(in: .whitespaces).lowercased()) ?? false
    }

    static func senderAddress(_ from: String) -> String {
        guard let open = from.lastIndex(of: "<") else { return from }
        return String(from[from.index(after: open)...].prefix { $0 != ">" })
    }

    private static func outlook(_ account: MailAlertAccount, _ token: String, _ environment: MailAlertEnvironment) -> MailAlertResult {
        let url = "https://graph.microsoft.com/v1.0/me/mailFolders('inbox')/messages"
            + "?$top=5&$orderby=receivedDateTime%20desc&$select=internetMessageId,subject,from,toRecipients,isRead,receivedDateTime"
        guard let page = object(get(url, token, environment)),
              let messages = page["value"] as? [[String: Any]]
        else { return .unavailable }
        let oldest = environment.now().addingTimeInterval(-outlookWindow)
        let dates = ISO8601DateFormatter()
        let rule = environment.rule(account.account_id)
        var seen = false
        var filtered = false
        var undecided = false
        for message in messages {
            guard message["isRead"] as? Bool == false,
                  let received = (message["receivedDateTime"] as? String).flatMap(dates.date(from:)),
                  received >= oldest,
                  let messageID = message["internetMessageId"] as? String
            else { continue }
            let from = (message["from"] as? [String: Any])?["emailAddress"] as? [String: Any]
            let address = from?["address"] as? String ?? ""
            if isBlocked(address, account) { continue }
            seen = true
            let key = notificationKey(accountID: account.account_id, messageID: messageID)
            if environment.isAnnounced(key) { continue }
            let name = from?["name"] as? String ?? ""
            let sender = name.isEmpty ? address : name
            let subject = message["subject"] as? String ?? ""
            let to = (message["toRecipients"] as? [[String: Any]] ?? [])
                .compactMap { ($0["emailAddress"] as? [String: Any])?["address"] as? String }
            var hidden = ruleHides(account.rules ?? [], from: address, to: to, subject: subject)
            if hidden != true, account.muted?.isEmpty == false {
                if let replied = repliedIDs(message["id"] as? String, token, environment) {
                    if isMuted(account, messageIDs: [messageID] + replied) { hidden = true }
                } else {
                    hidden = isMuted(account, messageIDs: [messageID]) ? true : nil
                }
            }
            switch hidden {
            case true?:
                filtered = true
                continue
            case nil:
                undecided = true
                continue
            default:
                break
            }
            let kind = category(from: address, subject: subject)
            guard let alert = shown(rule, category: kind, sender: sender, subject: subject) else {
                filtered = true
                continue
            }
            return .arrival(key: key, title: alert.title, body: alert.body)
        }
        if undecided {
            environment.scheduleSync()
            return .unavailable
        }
        if filtered { return .filtered }
        return seen ? .duplicate : .nonArrival
    }

    /// The Message-IDs a Graph message answers; `nil` when its headers cannot be read.
    private static func repliedIDs(_ id: String?, _ token: String, _ environment: MailAlertEnvironment) -> [String]? {
        var allowed = CharacterSet.alphanumerics
        allowed.insert(charactersIn: "-_=")
        guard let id = id?.addingPercentEncoding(withAllowedCharacters: allowed),
              let message = object(get("https://graph.microsoft.com/v1.0/me/messages/\(id)?$select=internetMessageHeaders", token, environment)),
              let headers = message["internetMessageHeaders"] as? [[String: String]]
        else { return nil }
        return headers
            .filter { header in
                ["in-reply-to", "references"].contains(header["name"]?.lowercased() ?? "")
            }
            .flatMap { messageIDs($0["value"] ?? "") }
    }

    /// The display name of a `From` header, or its address.
    static func senderName(_ from: String) -> String {
        guard let open = from.lastIndex(of: "<") else { return from }
        let name = decodeWords(String(from[..<open]))
            .trimmingCharacters(in: CharacterSet(charactersIn: " \""))
        return name.isEmpty ? String(from[from.index(after: open)...].prefix { $0 != ">" }) : name
    }

    /// RFC 2047 encoded words; a word that cannot be decoded stays as it is.
    static func decodeWords(_ text: String) -> String {
        guard let pattern = try? NSRegularExpression(pattern: "=\\?([^?]+)\\?([bBqQ])\\?([^?]*)\\?=(\\s+(?==\\?))?") else { return text }
        var result = text
        for match in pattern.matches(in: text, range: NSRange(text.startIndex..., in: text)).reversed() {
            guard let whole = Range(match.range, in: result),
                  let charset = Range(match.range(at: 1), in: text),
                  let kind = Range(match.range(at: 2), in: text),
                  let payload = Range(match.range(at: 3), in: text)
            else { continue }
            let bytes: Data?
            if text[kind].lowercased() == "b" {
                bytes = Data(base64Encoded: String(text[payload]))
            } else {
                let quoted = text[payload].replacingOccurrences(of: "_", with: " ")
                var out = Data()
                var rest = Substring(quoted)
                while let first = rest.first {
                    if first == "=", let byte = UInt8(rest.dropFirst().prefix(2), radix: 16) {
                        out.append(byte)
                        rest = rest.dropFirst(3)
                    } else {
                        out.append(contentsOf: String(first).utf8)
                        rest = rest.dropFirst()
                    }
                }
                bytes = out
            }
            let encoding = CFStringConvertIANACharSetNameToEncoding(String(text[charset]) as CFString)
            guard let bytes, encoding != kCFStringEncodingInvalidId,
                  let decoded = String(data: bytes, encoding: String.Encoding(rawValue: CFStringConvertEncodingToNSStringEncoding(encoding)))
            else { continue }
            result.replaceSubrange(whole, with: decoded)
        }
        return result
    }
}

#if canImport(Security)
extension MailAlertEnvironment {
    /// The device's Keychain, App Group and network.
    public static func device() -> MailAlertEnvironment {
        let defaults = UserDefaults(suiteName: "group.com.ferryx.mobile")
        let query: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: "com.ferryx.mobile.mail.alerts",
            kSecAttrAccount as String: "accounts",
        ]
        func accounts() -> [MailAlertAccount] {
            var read = query
            read[kSecReturnData as String] = true
            var result: AnyObject?
            guard SecItemCopyMatching(read as CFDictionary, &result) == errSecSuccess,
                  let data = result as? Data
            else { return [] }
            return (try? JSONDecoder().decode([MailAlertAccount].self, from: data)) ?? []
        }
        return MailAlertEnvironment(
            accounts: accounts,
            rule: { accountID in
                let published = defaults?.string(forKey: MailAlert.rulesKey)
                    .flatMap { try? JSONDecoder().decode([String: MailAlertRule].self, from: Data($0.utf8)) }
                return published?[accountID] ?? MailAlertRule()
            },
            saveRefreshToken: { accountID, token in
                var all = accounts()
                guard let index = all.firstIndex(where: { $0.account_id == accountID }) else { return }
                all[index].refresh_token = token
                guard let data = try? JSONEncoder().encode(all) else { return }
                SecItemUpdate(query as CFDictionary, [kSecValueData as String: data] as CFDictionary)
            },
            isAnnounced: { defaults?.stringArray(forKey: MailAlert.ledgerKey)?.contains($0) ?? false },
            historyID: { defaults?.string(forKey: "ferryx.mail.history.\($0)") },
            setHistoryID: { defaults?.set($1, forKey: "ferryx.mail.history.\($0)") },
            send: { request in
                let done = DispatchSemaphore(value: 0)
                var answer: (status: Int, body: Data)?
                URLSession.shared.dataTask(with: request) { data, response, _ in
                    if let http = response as? HTTPURLResponse, let data { answer = (http.statusCode, data) }
                    done.signal()
                }.resume()
                // The request's own timeout ends the task, which signals.
                done.wait()
                return answer
            },
            now: Date.init,
            scheduleSync: {
                #if os(iOS)
                // An extension may submit; only the app is launched. A refused request leaves the
                // app's own periodic refresh, which it scheduled itself.
                do {
                    try BGTaskScheduler.shared.submit(BGAppRefreshTaskRequest(identifier: MailAlert.refreshTaskID))
                } catch {
                    NSLog("the mail refresh was not requested: \(error)")
                }
                #endif
            }
        )
    }

    public static func recordAnnounced(_ key: String) {
        let defaults = UserDefaults(suiteName: "group.com.ferryx.mobile")
        let ledger = defaults?.stringArray(forKey: MailAlert.ledgerKey) ?? []
        defaults?.set(MailAlert.appending(key, to: ledger), forKey: MailAlert.ledgerKey)
    }

    /// The app's next sync names the message in the slot the watched-mailbox push took.
    public static func recordWatched(_ handle: String) {
        let defaults = UserDefaults(suiteName: "group.com.ferryx.mobile")
        defaults?.set(Date().timeIntervalSince1970 * 1000, forKey: MailAlert.watchedKey(handle))
    }
}
#endif
