import Foundation
#if canImport(Security)
import Security
#endif
#if canImport(UserNotifications)
import UserNotifications

/// Notification Service Extension (`FerryxNotify.appex`).
///
/// Unseals E2EE push envelopes using the shared Keychain master key, validates replay protection
/// via the App Group `SeqLedger`, handles `kind == "clear"` by withdrawing delivered notifications
/// matching `structural_key`, and falls back to a generic scrubbed alert on any failure.
final class NotificationService: UNNotificationServiceExtension {
    private var contentHandler: ((UNNotificationContent) -> Void)?
    private var bestAttemptContent: UNMutableNotificationContent?
    private var isClearEnvelope = false
    /// The relay's own content of a mail signal, delivered when nothing better is known.
    private var relayContent: UNNotificationContent?
    private let delivery = NSLock()

    override func didReceive(
        _ request: UNNotificationRequest,
        withContentHandler contentHandler: @escaping (UNNotificationContent) -> Void
    ) {
        self.contentHandler = contentHandler
        let mutable = (request.content.mutableCopy() as? UNMutableNotificationContent)
            ?? UNMutableNotificationContent()
        self.bestAttemptContent = mutable
        self.isClearEnvelope = false

        // Relay mail signals carry `ferryx.kind`; only a sealed envelope is a push of ours below.
        if let signal = request.content.userInfo["ferryx"] as? [String: Any],
           let kind = signal["kind"] as? String, kind != "sealed-envelope" {
            relayContent = request.content
            deliverMail(kind: kind, handle: signal["mailbox"] as? String, content: mutable)
            return
        }

        guard let envelope = extractEnvelope(from: request.content.userInfo) else {
            applyScrubbedFallback(to: mutable)
            contentHandler(mutable)
            return
        }

        let isClear = envelope.kind == "clear"
        self.isClearEnvelope = isClear

        guard
            let sealKey = loadSealKeyFromKeychain(grant: envelope.grant),
            let ledgerURL = sharedLedgerURL()
        else {
            if isClear {
                suppressClearContent(mutable)
            } else {
                applyScrubbedFallback(to: mutable)
            }
            contentHandler(mutable)
            return
        }

        do {
            let plaintext = try SeqLedger.withFileLock(for: ledgerURL) {
                var ledger = try SeqLedger.load(from: ledgerURL)
                let decrypted = try SealedPush.unsealWithLedger(
                    masterKey: sealKey,
                    envelope: envelope,
                    ledger: &ledger
                )
                try ledger.save(to: ledgerURL)
                return decrypted
            }

            if isClear {
                withdrawDeliveredNotifications(matching: envelope.structural_key) {
                    self.suppressClearContent(mutable)
                    contentHandler(mutable)
                }
                return
            }

            let payload = try? JSONDecoder().decode(DecryptedPushPayload.self, from: plaintext)
            mutable.title = nonEmpty(payload?.title) ?? "Ferryx"
            mutable.body = nonEmpty(payload?.body) ?? "Open Ferryx to view details."
            mutable.threadIdentifier = envelope.structural_key
            mutable.userInfo["structural_key"] = envelope.structural_key
            mutable.userInfo["ferryx_grant"] = envelope.grant
            mutable.userInfo["ferryx_id"] = envelope.id
            mutable.userInfo["ferryx_kind"] = envelope.kind
            if let url = payload?.resolvedURL {
                mutable.userInfo["url"] = url
            }
            applyLoudness(payload?.loudness, to: mutable)
            if let payload, let mailKey = payload.mail_key {
                deliverSealedMail(mailKey, payload: payload, content: mutable)
                return
            }
            contentHandler(mutable)
        } catch {
            if isClear {
                suppressClearContent(mutable)
            } else {
                applyScrubbedFallback(to: mutable)
            }
            contentHandler(mutable)
        }
    }

    override func serviceExtensionTimeWillExpire() {
        guard let handler = contentHandler, let content = bestAttemptContent else { return }
        if let relayContent {
            // Too slow: the relay's generic new-mail text stands, with no invented sender.
            finish(with: relayContent)
            return
        }
        if isClearEnvelope {
            suppressClearContent(content)
        } else {
            applyScrubbedFallback(to: content)
        }
        handler(content)
    }

    private func suppressClearContent(_ content: UNMutableNotificationContent) {
        content.title = ""
        content.body = ""
        content.subtitle = ""
        content.badge = nil
        quiet(content)
    }

    private func deliverMail(kind: String, handle: String?, content: UNMutableNotificationContent) {
        if kind == "watched-arrived", let handle {
            // The relay's text stands; the app's next sync names the message in the same slot.
            if finish(with: content) { MailAlertEnvironment.recordWatched(handle) }
            return
        }
        guard kind == "gmail-changed" || kind == "outlook-arrived", let handle else {
            finish(with: content)
            return
        }
        let filtering = Bundle.main.object(forInfoDictionaryKey: "FerryxMailFiltering") as? Bool ?? false
        DispatchQueue.global(qos: .userInitiated).async {
            let result = MailAlert.check(handle: handle, environment: .device())
            if case let .arrival(key, title, body) = result {
                content.title = title
                content.body = body
                if self.finish(with: content) { MailAlertEnvironment.recordAnnounced(key) }
            } else if MailAlert.suppresses(result, kind: kind, filtering: filtering) {
                self.finish(with: UNNotificationContent())
            } else if result == .filtered {
                // Without the entitlement something is shown: the relay's text, silently.
                self.quiet(content)
                self.finish(with: content)
            } else {
                self.finish(with: content)
            }
        }
    }

    /// A watching computer's alert follows the account's setting, and a message the phone
    /// already announced is not alerted again.
    private func deliverSealedMail(_ key: String, payload: DecryptedPushPayload, content: UNMutableNotificationContent) {
        let environment = MailAlertEnvironment.device()
        let filtering = Bundle.main.object(forInfoDictionaryKey: "FerryxMailFiltering") as? Bool ?? false
        let rule = environment.rule(payload.account ?? "")
        guard let alert = MailAlert.shown(
            rule,
            category: payload.category ?? "",
            sender: nonEmpty(payload.title) ?? "Ferryx",
            subject: payload.body ?? ""
        ) else {
            if filtering {
                finish(with: UNNotificationContent())
            } else {
                content.title = "Ferryx"
                content.body = rule.newMail
                quiet(content)
                finish(with: content)
            }
            return
        }
        content.title = alert.title
        content.body = alert.body
        let plan = MailAlert.sealedDelivery(announced: environment.isAnnounced(key), filtering: filtering)
        switch plan {
        case .announce:
            if finish(with: content) { MailAlertEnvironment.recordAnnounced(key) }
        case .withdraw:
            finish(with: UNNotificationContent())
        case .quiet:
            quiet(content)
            finish(with: content)
        }
    }

    private func quiet(_ content: UNMutableNotificationContent) {
        content.sound = nil
        if #available(iOS 15.0, macOS 12.0, *) {
            content.interruptionLevel = .passive
        }
    }

    /// Delivers once; false when the other path already did.
    @discardableResult
    private func finish(with content: UNNotificationContent) -> Bool {
        delivery.lock()
        defer { delivery.unlock() }
        guard let handler = contentHandler else { return false }
        contentHandler = nil
        handler(content)
        return true
    }

    private func applyScrubbedFallback(to content: UNMutableNotificationContent) {
        content.title = "Ferryx"
        content.body = "You have a new update. Open Ferryx to view."
    }

    private func nonEmpty(_ value: String?) -> String? {
        guard let trimmed = value?.trimmingCharacters(in: .whitespacesAndNewlines), !trimmed.isEmpty else {
            return nil
        }
        return trimmed
    }

    private func extractEnvelope(from userInfo: [AnyHashable: Any]) -> SealedEnvelope? {
        if let raw = userInfo["envelope"] as? String,
           let data = raw.data(using: .utf8),
           let env = try? JSONDecoder().decode(SealedEnvelope.self, from: data)
        {
            return env
        }
        if let dict = userInfo["envelope"] as? [String: Any],
           let data = try? JSONSerialization.data(withJSONObject: dict),
           let env = try? JSONDecoder().decode(SealedEnvelope.self, from: data)
        {
            return env
        }
        return nil
    }

    private func sharedLedgerURL() -> URL? {
        FileManager.default
            .containerURL(forSecurityApplicationGroupIdentifier: FerryxSharedConstants.appGroupIdentifier)?
            .appendingPathComponent(FerryxSharedConstants.seqLedgerRelativePath)
    }

    private func applyLoudness(_ loudness: String?, to content: UNMutableNotificationContent) {
        let normalized = nonEmpty(loudness)?.lowercased()
        switch normalized {
        case "passive":
            content.sound = nil
            if #available(iOS 15.0, macOS 12.0, *) {
                content.interruptionLevel = .passive
            }
        case "active":
            if content.sound == nil {
                content.sound = .default
            }
            if #available(iOS 15.0, macOS 12.0, *) {
                content.interruptionLevel = .active
            }
        case "timesensitive", "time-sensitive":
            if content.sound == nil {
                content.sound = .default
            }
            if #available(iOS 15.0, macOS 12.0, *) {
                content.interruptionLevel = .timeSensitive
            }
        default:
            break
        }
    }

    private func loadSealKeyFromKeychain(grant: String) -> Data? {
        let perGrantAccount = FerryxSharedConstants.sealKeyAccount(grant: grant)
        if let perGrant = loadKeychainItem(account: perGrantAccount) {
            return perGrant
        }
        if perGrantAccount != FerryxSharedConstants.keychainMasterKeyAccount {
            return loadKeychainItem(account: FerryxSharedConstants.keychainMasterKeyAccount)
        }
        return nil
    }

    private func loadKeychainItem(account: String) -> Data? {
        #if canImport(Security)
        var query: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: FerryxSharedConstants.keychainService,
            kSecAttrAccount as String: account,
            kSecReturnData as String: true,
            kSecMatchLimit as String: kSecMatchLimitOne,
        ]
        let rawPrefix = Bundle.main.object(
            forInfoDictionaryKey: FerryxSharedConstants.infoPlistAppIdentifierPrefixKey
        ) as? String
        if let accessGroup = FerryxSharedConstants.resolveKeychainAccessGroup(appIdentifierPrefix: rawPrefix) {
            query[kSecAttrAccessGroup as String] = accessGroup
        }
        var result: AnyObject?
        let status = SecItemCopyMatching(query as CFDictionary, &result)
        guard status == errSecSuccess, let data = result as? Data, data.count == SealedPush.keyLength else {
            return nil
        }
        return data
        #else
        return nil
        #endif
    }

    private func withdrawDeliveredNotifications(matching structuralKey: String, completion: @escaping () -> Void) {
        guard nonEmpty(structuralKey) != nil else {
            completion()
            return
        }
        let center = UNUserNotificationCenter.current()
        center.getDeliveredNotifications { delivered in
            let ids = delivered
                .filter { notification in
                    let userInfoKey = notification.request.content.userInfo["structural_key"] as? String
                    return notification.request.content.threadIdentifier == structuralKey
                        || userInfoKey == structuralKey
                }
                .map { $0.request.identifier }
            if !ids.isEmpty {
                center.removeDeliveredNotifications(withIdentifiers: ids)
            }
            completion()
        }
    }
}
#endif
