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

    override func didReceive(
        _ request: UNNotificationRequest,
        withContentHandler contentHandler: @escaping (UNNotificationContent) -> Void
    ) {
        self.contentHandler = contentHandler
        let mutable = (request.content.mutableCopy() as? UNMutableNotificationContent)
            ?? UNMutableNotificationContent()
        self.bestAttemptContent = mutable

        guard
            let envelope = extractEnvelope(from: request.content.userInfo),
            let sealKey = loadSealKeyFromKeychain(grant: envelope.grant),
            let ledgerURL = sharedLedgerURL()
        else {
            applyScrubbedFallback(to: mutable)
            contentHandler(mutable)
            return
        }

        do {
            var ledger = try SeqLedger.load(from: ledgerURL)
            let plaintext = try SealedPush.unsealWithLedger(
                masterKey: sealKey,
                envelope: envelope,
                ledger: &ledger
            )
            try ledger.save(to: ledgerURL)

            if envelope.kind == "clear" {
                withdrawDeliveredNotifications(matching: envelope.structural_key) {
                    mutable.title = ""
                    mutable.body = ""
                    mutable.sound = nil
                    mutable.badge = nil
                    if #available(iOS 15.0, macOS 12.0, *) {
                        mutable.interruptionLevel = .passive
                    }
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
            contentHandler(mutable)
        } catch {
            applyScrubbedFallback(to: mutable)
            contentHandler(mutable)
        }
    }

    override func serviceExtensionTimeWillExpire() {
        guard let handler = contentHandler, let content = bestAttemptContent else { return }
        applyScrubbedFallback(to: content)
        handler(content)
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
        let query: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: FerryxSharedConstants.keychainService,
            kSecAttrAccount as String: account,
            kSecReturnData as String: true,
            kSecMatchLimit as String: kSecMatchLimitOne,
        ]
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
