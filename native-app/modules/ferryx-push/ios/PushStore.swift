import Foundation
import Security
import UserNotifications

/// The seal keys and the replay ledger of this install, compiled into the app and into its notify
/// extension (a link in targets/notify), which share them through the keychain group and the App
/// Group.
struct PushStore {
    let ledgerURL: URL?
    let key: (_ grant: String) -> Data?

    /// Without the App Group the extension has no ledger, so it opens nothing. The app then keeps its
    /// own, which the silent withdrawals need.
    static func device(ownLedger: Bool) -> PushStore {
        let container = FileManager.default.containerURL(forSecurityApplicationGroupIdentifier: FerryxSharedConstants.appGroupIdentifier)
            ?? (ownLedger ? FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask).first : nil)
        return PushStore(ledgerURL: container?.appendingPathComponent(FerryxSharedConstants.seqLedgerRelativePath), key: loadKey)
    }

    static func envelope(in userInfo: [AnyHashable: Any]) -> SealedEnvelope? {
        let data: Data?
        switch userInfo["envelope"] {
        case let text as String: data = text.data(using: .utf8)
        case let object as [String: Any]: data = try? JSONSerialization.data(withJSONObject: object)
        default: data = nil
        }
        return data.flatMap { try? JSONDecoder().decode(SealedEnvelope.self, from: $0) }
    }

    /// The plaintext, once: it counts as shown only after the ledger with it is stored.
    func open(_ envelope: SealedEnvelope) throws -> Data {
        guard let ledgerURL else { throw PushSealError.storage("no App Group") }
        guard let key = key(envelope.grant) else { throw PushSealError.invalidKey }
        return try SeqLedger.withFileLock(for: ledgerURL) {
            var ledger = try SeqLedger.load(from: ledgerURL)
            let plaintext = try SealedPush.unsealWithLedger(masterKey: key, envelope: envelope, ledger: &ledger)
            try ledger.save(to: ledgerURL)
            return plaintext
        }
    }

    /// For a key the computer did not know before: it counts from 1 again.
    func resetLedger(grant: String) throws {
        guard let ledgerURL else { throw PushSealError.storage("no place for the replay ledger") }
        try SeqLedger.withFileLock(for: ledgerURL) {
            var ledger = try SeqLedger.load(from: ledgerURL)
            ledger.grants[grant] = nil
            try ledger.save(to: ledgerURL)
        }
    }

    /// Takes an alert back that another device answered.
    static func withdraw(_ structuralKey: String, done: @escaping () -> Void) {
        guard !structuralKey.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else { return done() }
        let center = UNUserNotificationCenter.current()
        center.getDeliveredNotifications { delivered in
            let ids = delivered.map(\.request).filter { request in
                request.content.threadIdentifier == structuralKey
                    || request.content.userInfo["structural_key"] as? String == structuralKey
            }.map(\.identifier)
            center.removeDeliveredNotifications(withIdentifiers: ids)
            done()
        }
    }

    // The keychain. Older installs hold one key for every computer, under the master account.

    private static func query(_ account: String) -> [String: Any] {
        var query: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: FerryxSharedConstants.keychainService,
            kSecAttrAccount as String: account,
        ]
        let prefix = Bundle.main.object(forInfoDictionaryKey: FerryxSharedConstants.infoPlistAppIdentifierPrefixKey) as? String
        if let group = FerryxSharedConstants.resolveKeychainAccessGroup(appIdentifierPrefix: prefix) {
            query[kSecAttrAccessGroup as String] = group
        }
        return query
    }

    private static func read(_ account: String) throws -> Data? {
        var query = query(account)
        query[kSecReturnData as String] = true
        query[kSecMatchLimit as String] = kSecMatchLimitOne
        var result: AnyObject?
        let status = SecItemCopyMatching(query as CFDictionary, &result)
        guard status == errSecSuccess || status == errSecItemNotFound else {
            throw PushSealError.storage("keychain \(status)")
        }
        return (result as? Data).flatMap { $0.count == SealedPush.keyLength ? $0 : nil }
    }

    private static func loadKey(_ grant: String) -> Data? {
        (try? read(FerryxSharedConstants.sealKeyAccount(grant: grant)))
            ?? (try? read(FerryxSharedConstants.keychainMasterKeyAccount))
    }

    /// The key the computer of `grant` seals with, made on first use. The computer counts its alerts
    /// from 1 for a new one, so the ledger starts over first.
    func ensureKey(grant: String) throws -> Data {
        let account = FerryxSharedConstants.sealKeyAccount(grant: grant)
        if let known = try Self.read(account) { return known }
        try resetLedger(grant: grant)
        var key = Data(count: SealedPush.keyLength)
        let random = key.withUnsafeMutableBytes { SecRandomCopyBytes(kSecRandomDefault, $0.count, $0.baseAddress!) }
        guard random == errSecSuccess else { throw PushSealError.invalidKey }
        // One of another length cannot be used and would be in the way.
        SecItemDelete(Self.query(account) as CFDictionary)
        var item = Self.query(account)
        item[kSecValueData as String] = key
        // The extension runs while the phone is locked.
        item[kSecAttrAccessible as String] = kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly
        let status = SecItemAdd(item as CFDictionary, nil)
        guard status == errSecSuccess else { throw PushSealError.storage("keychain \(status)") }
        return key
    }

    /// The one key of older installs goes too: it would still open alerts of this computer.
    static func forgetKey(grant: String) throws {
        for account in [FerryxSharedConstants.sealKeyAccount(grant: grant), FerryxSharedConstants.keychainMasterKeyAccount] {
            let status = SecItemDelete(query(account) as CFDictionary)
            guard status == errSecSuccess || status == errSecItemNotFound else {
                throw PushSealError.storage("keychain \(status)")
            }
        }
    }
}
