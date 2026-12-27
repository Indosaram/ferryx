import CryptoKit
#if canImport(Darwin)
import Darwin

// `Darwin.flock` is shadowed by `struct flock` from `<sys/fcntl.h>` in Swift; bind the BSD
// `flock(2)` symbol directly so Swift uses the exact same advisory lock mechanism as Rust's
// `std::fs::File::lock`.
@_silgen_name("flock")
private func darwinFlock(_ fd: Int32, _ operation: Int32) -> Int32
#endif
import Foundation

/// Shared constants for the Ferryx iOS app and its app extensions.
public enum FerryxSharedConstants {
    public static let appGroupIdentifier = "group.com.ferryx.mobile"
    public static let keychainService = "com.ferryx.mobile.push-seal"
    public static let keychainAccessGroupSuffix = "com.ferryx.mobile.push-seal"
    public static let infoPlistAppIdentifierPrefixKey = "FerryxAppIdentifierPrefix"
    public static let keychainMasterKeyAccount = "master-key-v1"
    public static let keychainSealKeyAccountPrefix = "seal-key:"
    public static let urlScheme = "ferryx"
    public static let seqLedgerRelativePath = "push/seq-ledger.json"
    public static let shareInboxRelativePath = "share-inbox"
    public static let intentActionsRelativePath = "intent-actions"

    public static func sealKeyAccount(grant: String) -> String {
        let trimmed = grant.trimmingCharacters(in: .whitespacesAndNewlines)
        if trimmed.isEmpty {
            return keychainMasterKeyAccount
        }
        return "\(keychainSealKeyAccountPrefix)\(trimmed)"
    }

    /// Resolves the explicit shared Keychain access group (`<TeamID>.com.ferryx.mobile.push-seal`)
    /// from an `Info.plist` `FerryxAppIdentifierPrefix` value. Returns `nil` when absent, blank,
    /// or an unexpanded Xcode variable (`$(...)`).
    public static func resolveKeychainAccessGroup(appIdentifierPrefix rawPrefix: String?) -> String? {
        guard
            let trimmed = rawPrefix?.trimmingCharacters(in: .whitespacesAndNewlines),
            !trimmed.isEmpty,
            !trimmed.contains("$(")
        else {
            return nil
        }
        if trimmed.hasSuffix(".") {
            return "\(trimmed)\(keychainAccessGroupSuffix)"
        }
        return "\(trimmed).\(keychainAccessGroupSuffix)"
    }
}

/// Errors produced by sealed push decoding and replay ledger validation.
public enum PushSealError: Error, Equatable, CustomStringConvertible {
    case payloadTooLarge(size: Int)
    case unsupportedVersion(Int)
    case invalidKey
    case invalidNonce
    case invalidEncoding(String)
    case authFailed
    case replayRejected(grant: String, seq: UInt64, id: String)
    case storage(String)

    public var description: String {
        switch self {
        case .payloadTooLarge(let size):
            return "push payload exceeds MAX_SEALED_BYTES (\(size) > \(SealedPush.maxSealedBytes))"
        case .unsupportedVersion(let v):
            return "unsupported sealed push version: \(v)"
        case .invalidKey:
            return "invalid push seal key length or encoding"
        case .invalidNonce:
            return "invalid nonce length or encoding"
        case .invalidEncoding(let msg):
            return "invalid base64url encoding: \(msg)"
        case .authFailed:
            return "AEAD authentication failed"
        case .replayRejected(let grant, let seq, let id):
            return "replayed or out-of-order push envelope (grant=\(grant), seq=\(seq), id=\(id))"
        case .storage(let msg):
            return "seq ledger storage error: \(msg)"
        }
    }
}

/// Wire envelope carried inside an E2EE sealed push notification.
public struct SealedEnvelope: Codable, Equatable {
    public let v: Int
    public let grant: String
    public let id: String
    public let kind: String
    public let seq: UInt64
    public let structural_key: String
    public let nonce: String
    public let ct: String

    public init(
        v: Int,
        grant: String,
        id: String,
        kind: String,
        seq: UInt64,
        structural_key: String,
        nonce: String,
        ct: String
    ) {
        self.v = v
        self.grant = grant
        self.id = id
        self.kind = kind
        self.seq = seq
        self.structural_key = structural_key
        self.nonce = nonce
        self.ct = ct
    }
}

/// Decrypted push payload JSON fields consumed by `FerryxNotify`.
public struct DecryptedPushPayload: Codable, Equatable {
    public let agent_id: String?
    public let agent_name: String?
    public let worktree: String?
    public let state: String?
    public let title: String?
    public let body: String?
    public let url: String?
    public let action_url: String?
    public let loudness: String?
    /// A new-mail alert of a watching computer: the announced-ledger key of the message.
    public let mail_key: String?
    /// With `mail_key`: this phone's ID of the account and the message's Smart Inbox class.
    public let account: String?
    public let category: String?

    public init(
        agent_id: String? = nil,
        agent_name: String? = nil,
        worktree: String? = nil,
        state: String? = nil,
        title: String? = nil,
        body: String? = nil,
        url: String? = nil,
        action_url: String? = nil,
        loudness: String? = nil,
        mail_key: String? = nil,
        account: String? = nil,
        category: String? = nil
    ) {
        self.agent_id = agent_id
        self.agent_name = agent_name
        self.worktree = worktree
        self.state = state
        self.title = title
        self.body = body
        self.url = url
        self.action_url = action_url
        self.loudness = loudness
        self.mail_key = mail_key
        self.account = account
        self.category = category
    }

    /// Canonical `"url"` primary, falling back to legacy `"action_url"`.
    public var resolvedURL: String? {
        if let primary = url?.trimmingCharacters(in: .whitespacesAndNewlines), !primary.isEmpty {
            return primary
        }
        if let fallback = action_url?.trimmingCharacters(in: .whitespacesAndNewlines), !fallback.isEmpty {
            return fallback
        }
        return nil
    }
}

/// Swift mirror of `src-tauri/src/remote/push_seal.rs`.
/// Uses RFC 5869 HKDF-SHA256 (`info = "ferryx-push-seal-v1"`) + AES-256-GCM
/// with canonical binary AAD binding `(v, grant, id, kind, seq, structural_key)`.
public enum SealedPush {
    public static let sealVersion = 1
    public static let maxSealedBytes = 2048
    public static let keyLength = 32
    public static let nonceLength = 12
    public static let tagLength = 16
    public static let maxRecentIds = 128
    public static let pushSealInfo = Data("ferryx-push-seal-v1".utf8)

    public static func sealKeyAccount(grant: String) -> String {
        FerryxSharedConstants.sealKeyAccount(grant: grant)
    }

    public static func hmacSHA256(key: Data, message: Data) -> Data {
        let symKey = SymmetricKey(data: key)
        let mac = HMAC<SHA256>.authenticationCode(for: message, using: symKey)
        return Data(mac)
    }

    /// RFC 5869 HKDF-SHA256 extract-then-expand (single 32-byte block T(1)).
    public static func derivePushKey(masterKey: Data, salt: Data = Data(), info: Data = pushSealInfo) -> Data {
        let effectiveSalt = salt.isEmpty ? Data(repeating: 0, count: 32) : salt
        let prk = hmacSHA256(key: effectiveSalt, message: masterKey)
        var expandInput = Data(info)
        expandInput.append(0x01)
        return hmacSHA256(key: prk, message: expandInput)
    }

    private static func appendBE32(_ value: UInt32, to data: inout Data) {
        var bigEndian = value.bigEndian
        withUnsafeBytes(of: &bigEndian) { data.append(contentsOf: $0) }
    }

    private static func appendBE64(_ value: UInt64, to data: inout Data) {
        var bigEndian = value.bigEndian
        withUnsafeBytes(of: &bigEndian) { data.append(contentsOf: $0) }
    }

    private static func appendLengthPrefixedUTF8(_ value: String, to data: inout Data) {
        let bytes = Data(value.utf8)
        appendBE32(UInt32(bytes.count), to: &data)
        data.append(bytes)
    }

    /// Canonical binary AAD:
    /// `[version: u8] || len_be32(grant) || grant_utf8 || len_be32(id) || id_utf8 || len_be32(kind) || kind_utf8 || seq_be64 || len_be32(structural_key) || structural_key_utf8`.
    public static func canonicalAAD(
        version: UInt8,
        grant: String,
        id: String,
        kind: String,
        seq: UInt64,
        structuralKey: String
    ) -> Data {
        var data = Data()
        data.append(version)
        appendLengthPrefixedUTF8(grant, to: &data)
        appendLengthPrefixedUTF8(id, to: &data)
        appendLengthPrefixedUTF8(kind, to: &data)
        appendBE64(seq, to: &data)
        appendLengthPrefixedUTF8(structuralKey, to: &data)
        return data
    }

    public static func aadSHA256Hex(
        version: UInt8,
        grant: String,
        id: String,
        kind: String,
        seq: UInt64,
        structuralKey: String
    ) -> String {
        let digest = SHA256.hash(data: canonicalAAD(
            version: version,
            grant: grant,
            id: id,
            kind: kind,
            seq: seq,
            structuralKey: structuralKey
        ))
        return digest.map { String(format: "%02x", $0) }.joined()
    }

    public static func structuralKey(kind: String, sessionId: String, actionType: String) -> String {
        func clean(_ input: String) -> String {
            String(input.unicodeScalars.filter { scalar in
                let v = scalar.value
                let isAlnum = (v >= 48 && v <= 57) || (v >= 65 && v <= 90) || (v >= 97 && v <= 122)
                return isAlnum || scalar == "-" || scalar == "_" || scalar == "."
            })
        }
        return "\(clean(kind)):\(clean(sessionId)):\(clean(actionType))"
    }

    public static func base64URLEncode(_ data: Data) -> String {
        data.base64EncodedString()
            .replacingOccurrences(of: "+", with: "-")
            .replacingOccurrences(of: "/", with: "_")
            .replacingOccurrences(of: "=", with: "")
    }

    public static func base64URLDecode(_ input: String) -> Data? {
        var padded = input.trimmingCharacters(in: .whitespacesAndNewlines)
            .replacingOccurrences(of: "-", with: "+")
            .replacingOccurrences(of: "_", with: "/")
        let remainder = padded.count % 4
        if remainder > 0 {
            padded += String(repeating: "=", count: 4 - remainder)
        }
        return Data(base64Encoded: padded)
    }

    public static func decodeKey(_ encoded: String) throws -> Data {
        guard let decoded = base64URLDecode(encoded), decoded.count == keyLength else {
            throw PushSealError.invalidKey
        }
        return decoded
    }

    /// Verifies envelope version, AAD, and AES-256-GCM authentication tag.
    public static func unseal(masterKey: Data, envelope: SealedEnvelope) throws -> Data {
        guard envelope.v == sealVersion else {
            throw PushSealError.unsupportedVersion(envelope.v)
        }
        guard masterKey.count == keyLength else {
            throw PushSealError.invalidKey
        }
        guard let nonceBytes = base64URLDecode(envelope.nonce) else {
            throw PushSealError.invalidEncoding("nonce")
        }
        guard nonceBytes.count == nonceLength else {
            throw PushSealError.invalidNonce
        }
        guard let combinedCT = base64URLDecode(envelope.ct) else {
            throw PushSealError.invalidEncoding("ct")
        }
        guard combinedCT.count >= tagLength else {
            throw PushSealError.authFailed
        }

        let derivedKey = SymmetricKey(data: derivePushKey(masterKey: masterKey))
        let aad = canonicalAAD(
            version: UInt8(envelope.v),
            grant: envelope.grant,
            id: envelope.id,
            kind: envelope.kind,
            seq: envelope.seq,
            structuralKey: envelope.structural_key
        )
        let ciphertext = combinedCT.prefix(combinedCT.count - tagLength)
        let tag = combinedCT.suffix(tagLength)

        let nonce: AES.GCM.Nonce
        do {
            nonce = try AES.GCM.Nonce(data: nonceBytes)
        } catch {
            throw PushSealError.invalidNonce
        }

        let sealedBox: AES.GCM.SealedBox
        do {
            sealedBox = try AES.GCM.SealedBox(nonce: nonce, ciphertext: ciphertext, tag: tag)
        } catch {
            throw PushSealError.authFailed
        }

        let plaintext: Data
        do {
            plaintext = try AES.GCM.open(sealedBox, using: derivedKey, authenticating: aad)
        } catch {
            throw PushSealError.authFailed
        }

        guard plaintext.count <= maxSealedBytes else {
            throw PushSealError.payloadTooLarge(size: plaintext.count)
        }
        return plaintext
    }

    /// Authenticates and decrypts `envelope`, rejecting replays and advancing `ledger` only after
    /// AEAD authentication succeeds.
    public static func unsealWithLedger(
        masterKey: Data,
        envelope: SealedEnvelope,
        ledger: inout SeqLedger
    ) throws -> Data {
        try ledger.check(grant: envelope.grant, seq: envelope.seq, id: envelope.id)
        let plaintext = try unseal(masterKey: masterKey, envelope: envelope)
        ledger.record(grant: envelope.grant, seq: envelope.seq, id: envelope.id)
        return plaintext
    }
}

/// Persisted per-grant monotonic sequence floor and bounded recent-ID set for replay protection.
public struct SeqLedger: Codable, Equatable {
    public struct GrantState: Codable, Equatable {
        public var floor: UInt64
        public var recent_ids: [String]

        public init(floor: UInt64 = 0, recent_ids: [String] = []) {
            self.floor = floor
            self.recent_ids = recent_ids
        }
    }

    public var grants: [String: GrantState]

    public init(grants: [String: GrantState] = [:]) {
        self.grants = grants
    }

    public func check(grant: String, seq: UInt64, id: String) throws {
        if seq == 0 {
            throw PushSealError.replayRejected(grant: grant, seq: seq, id: id)
        }
        if let state = grants[grant] {
            if seq <= state.floor || state.recent_ids.contains(id) {
                throw PushSealError.replayRejected(grant: grant, seq: seq, id: id)
            }
        }
    }

    public mutating func record(grant: String, seq: UInt64, id: String) {
        var state = grants[grant] ?? GrantState()
        if seq > state.floor {
            state.floor = seq
        }
        if !state.recent_ids.contains(id) {
            state.recent_ids.append(id)
            while state.recent_ids.count > SealedPush.maxRecentIds {
                state.recent_ids.removeFirst()
            }
        }
        grants[grant] = state
    }

    public func floor(for grant: String) -> UInt64 {
        grants[grant]?.floor ?? 0
    }

    public mutating func resetGrant(_ grant: String) {
        grants.removeValue(forKey: grant)
    }

    public static func lockURL(for url: URL) -> URL {
        url.deletingPathExtension().appendingPathExtension("lock")
    }

    /// Acquires an exclusive advisory `flock` on the sibling `seq-ledger.lock` file while
    /// running `body`, serializing ledger mutations between `FerryxNotify` and the main app.
    public static func withFileLock<T>(for url: URL, _ body: () throws -> T) throws -> T {
        let fm = FileManager.default
        let lockFileURL = lockURL(for: url)
        let dir = lockFileURL.deletingLastPathComponent()
        do {
            try fm.createDirectory(at: dir, withIntermediateDirectories: true)
        } catch {
            throw PushSealError.storage(error.localizedDescription)
        }
        #if canImport(Darwin)
        let fd = Darwin.open(lockFileURL.path, O_CREAT | O_RDWR, mode_t(S_IRUSR | S_IWUSR))
        guard fd >= 0 else {
            throw PushSealError.storage("failed to open ledger lock file (errno=\(errno))")
        }
        #if os(iOS) || os(tvOS) || os(watchOS)
        try? fm.setAttributes(
            [.protectionKey: FileProtectionType.completeUntilFirstUserAuthentication],
            ofItemAtPath: lockFileURL.path
        )
        #endif
        defer {
            _ = darwinFlock(fd, LOCK_UN)
            Darwin.close(fd)
        }
        while darwinFlock(fd, LOCK_EX) != 0 {
            if errno == EINTR {
                continue
            }
            throw PushSealError.storage("failed to lock ledger file (errno=\(errno))")
        }
        return try body()
        #else
        return try body()
        #endif
    }

    public static func load(from url: URL) throws -> SeqLedger {
        let fm = FileManager.default
        guard fm.fileExists(atPath: url.path) else {
            return SeqLedger()
        }
        do {
            let data = try Data(contentsOf: url)
            return try JSONDecoder().decode(SeqLedger.self, from: data)
        } catch {
            throw PushSealError.storage(error.localizedDescription)
        }
    }

    /// Atomically persists the ledger via temp file + rename, applying
    /// `.completeFileProtectionUntilFirstUserAuthentication` on Apple mobile platforms.
    public func save(to url: URL) throws {
        let fm = FileManager.default
        let dir = url.deletingLastPathComponent()
        let tmpURL = dir.appendingPathComponent(".\(url.lastPathComponent).tmp.\(UUID().uuidString)")
        var moved = false
        defer {
            if !moved {
                try? fm.removeItem(at: tmpURL)
            }
        }
        do {
            try fm.createDirectory(at: dir, withIntermediateDirectories: true)
            let data = try JSONEncoder().encode(self)
            #if os(iOS) || os(tvOS) || os(watchOS)
            try data.write(to: tmpURL, options: [.completeFileProtectionUntilFirstUserAuthentication])
            #else
            try data.write(to: tmpURL, options: [])
            #endif
            if fm.fileExists(atPath: url.path) {
                _ = try fm.replaceItemAt(url, withItemAt: tmpURL)
            } else {
                try fm.moveItem(at: tmpURL, to: url)
            }
            moved = true
        } catch {
            throw PushSealError.storage(error.localizedDescription)
        }
    }
}
