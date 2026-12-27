// Run on macOS from mobile/ios-templates/extensions:
//   swiftc shared/SealedPush.swift tests/sealed_push_test.swift -o /tmp/sealed-push-tests && /tmp/sealed-push-tests ../../contracts/notification-wire-vectors.json
#if !os(iOS)
import CryptoKit
import Foundation

@main
enum SealedPushVectorTests {
    private static var passed = 0
    private static var failed = 0

    private static func expectEqual<T: Equatable>(
        _ actual: T,
        _ expected: T,
        _ name: String,
        file: String = #file,
        line: Int = #line
    ) {
        if actual == expected {
            passed += 1
        } else {
            failed += 1
            fputs("FAIL [\(name)] (\(file):\(line)): got \(actual), expected \(expected)\n", stderr)
        }
    }

    private static func expectTrue(
        _ condition: Bool,
        _ name: String,
        file: String = #file,
        line: Int = #line
    ) {
        if condition {
            passed += 1
        } else {
            failed += 1
            fputs("FAIL [\(name)] (\(file):\(line))\n", stderr)
        }
    }

    private static func resolveVectorsURL() -> URL {
        if CommandLine.arguments.count > 1 {
            return URL(fileURLWithPath: CommandLine.arguments[1])
        }
        let cwd = URL(fileURLWithPath: FileManager.default.currentDirectoryPath)
        let candidates = [
            cwd.appendingPathComponent("contracts/notification-wire-vectors.json"),
            cwd.appendingPathComponent("../../contracts/notification-wire-vectors.json"),
            cwd.appendingPathComponent("../../../contracts/notification-wire-vectors.json"),
        ]
        for candidate in candidates where FileManager.default.fileExists(atPath: candidate.path) {
            return candidate
        }
        fatalError("Could not locate contracts/notification-wire-vectors.json")
    }

    static func main() throws {
        let vectorsURL = resolveVectorsURL()
        let raw = try Data(contentsOf: vectorsURL)
        let root = try JSONSerialization.jsonObject(with: raw) as! [String: Any]
        let sealedPush = root["sealedPush"] as! [String: Any]

        let masterKeyB64 = sealedPush["masterKeyB64url"] as! String
        let expectedDerivedB64 = sealedPush["derivedKeyB64url"] as! String
        let masterKey = try SealedPush.decodeKey(masterKeyB64)
        let derivedKey = SealedPush.derivePushKey(masterKey: masterKey)
        expectEqual(SealedPush.base64URLEncode(derivedKey), expectedDerivedB64, "derivedKeyB64url matches vector")

        expectEqual(FerryxSharedConstants.keychainService, "com.ferryx.mobile.push-seal", "keychainService")
        expectEqual(FerryxSharedConstants.sealKeyAccount(grant: "dev-grant-01"), "seal-key:dev-grant-01", "per-grant account")
        expectEqual(FerryxSharedConstants.sealKeyAccount(grant: "  "), "master-key-v1", "empty grant fallback")
        expectEqual(SealedPush.sealKeyAccount(grant: "dev-grant-01"), "seal-key:dev-grant-01", "SealedPush sealKeyAccount")
        expectEqual(
            FerryxSharedConstants.resolveKeychainAccessGroup(appIdentifierPrefix: "5DUM8WPB4C."),
            "5DUM8WPB4C.com.ferryx.mobile.push-seal",
            "resolveKeychainAccessGroup trailing dot"
        )
        expectEqual(
            FerryxSharedConstants.resolveKeychainAccessGroup(appIdentifierPrefix: "5DUM8WPB4C"),
            "5DUM8WPB4C.com.ferryx.mobile.push-seal",
            "resolveKeychainAccessGroup no trailing dot"
        )
        expectEqual(
            FerryxSharedConstants.resolveKeychainAccessGroup(appIdentifierPrefix: "$(AppIdentifierPrefix)"),
            nil,
            "resolveKeychainAccessGroup unexpanded var"
        )
        expectEqual(
            FerryxSharedConstants.resolveKeychainAccessGroup(appIdentifierPrefix: nil),
            nil,
            "resolveKeychainAccessGroup nil"
        )
        expectEqual(sealedPush["iosUserInfoUrlKey"] as? String, "url", "wire vector iosUserInfoUrlKey")

        // 1. Alert vector
        let alert = sealedPush["alert"] as! [String: Any]
        let alertApns = alert["apns"] as! [String: Any]
        let alertEnvData = try JSONSerialization.data(withJSONObject: alertApns["envelope"]!)
        let alertEnvelope = try JSONDecoder().decode(SealedEnvelope.self, from: alertEnvData)
        expectEqual(
            SealedPush.aadSHA256Hex(
                version: UInt8(alertEnvelope.v),
                grant: alertEnvelope.grant,
                id: alertEnvelope.id,
                kind: alertEnvelope.kind,
                seq: alertEnvelope.seq,
                structuralKey: alertEnvelope.structural_key
            ),
            alert["aadSha256Hex"] as? String,
            "alert aadSha256Hex matches vector"
        )
        var ledger = SeqLedger()
        let alertPlaintext = try SealedPush.unsealWithLedger(masterKey: masterKey, envelope: alertEnvelope, ledger: &ledger)
        expectEqual(String(data: alertPlaintext, encoding: .utf8), alert["plaintext"] as? String, "alert plaintext matches vector")

        let decodedAlert = try JSONDecoder().decode(DecryptedPushPayload.self, from: alertPlaintext)
        expectEqual(decodedAlert.resolvedURL, alert["expectedUrl"] as? String, "DecryptedPushPayload.resolvedURL matches expectedUrl")
        expectEqual(decodedAlert.loudness, alert["expectedLoudness"] as? String, "DecryptedPushPayload.loudness matches expectedLoudness")
        expectEqual(decodedAlert.agent_name, "Claude", "DecryptedPushPayload.agent_name")
        expectEqual(decodedAlert.worktree, "feature-x", "DecryptedPushPayload.worktree")
        expectEqual(ledger.floor(for: alertEnvelope.grant), alertEnvelope.seq, "ledger floor advanced on alert")

        // 2. Legacy action_url fallback and url precedence
        let legacyPayload = try JSONDecoder().decode(
            DecryptedPushPayload.self,
            from: Data(#"{"title":"Legacy","action_url":"/?panel=session&session=mac%3As1"}"#.utf8)
        )
        expectEqual(legacyPayload.resolvedURL, "/?panel=session&session=mac%3As1", "action_url fallback")
        let bothPayload = try JSONDecoder().decode(
            DecryptedPushPayload.self,
            from: Data(#"{"url":"/?panel=decision&session=mac%3As2","action_url":"/?panel=session&session=mac%3As1"}"#.utf8)
        )
        expectEqual(bothPayload.resolvedURL, "/?panel=decision&session=mac%3As2", "url takes precedence over action_url")

        // 3. Clear vector
        let clear = sealedPush["clear"] as! [String: Any]
        let clearApns = clear["apns"] as! [String: Any]
        let clearAps = clearApns["aps"] as! [String: Any]
        expectEqual(clearAps["content-available"] as? Int, 1, "clear aps content-available")
        expectTrue(clearAps["mutable-content"] == nil, "clear aps omits mutable-content")
        let clearEnvData = try JSONSerialization.data(withJSONObject: clearApns["envelope"]!)
        let clearEnvelope = try JSONDecoder().decode(SealedEnvelope.self, from: clearEnvData)
        expectEqual(
            SealedPush.aadSHA256Hex(
                version: UInt8(clearEnvelope.v),
                grant: clearEnvelope.grant,
                id: clearEnvelope.id,
                kind: clearEnvelope.kind,
                seq: clearEnvelope.seq,
                structuralKey: clearEnvelope.structural_key
            ),
            clear["aadSha256Hex"] as? String,
            "clear aadSha256Hex matches vector"
        )
        let clearPlaintext = try SealedPush.unsealWithLedger(masterKey: masterKey, envelope: clearEnvelope, ledger: &ledger)
        expectEqual(clearEnvelope.kind, "clear", "clear envelope kind")
        expectEqual(String(data: clearPlaintext, encoding: .utf8), clear["plaintext"] as? String, "clear plaintext matches vector")
        expectEqual(ledger.floor(for: clearEnvelope.grant), clearEnvelope.seq, "ledger floor advanced on clear")

        // 4. Tampering seq, structural_key, or v fails AEAD authentication
        let tamperedSeq = SealedEnvelope(
            v: alertEnvelope.v,
            grant: alertEnvelope.grant,
            id: alertEnvelope.id,
            kind: alertEnvelope.kind,
            seq: alertEnvelope.seq + 1,
            structural_key: alertEnvelope.structural_key,
            nonce: alertEnvelope.nonce,
            ct: alertEnvelope.ct
        )
        var seqTamperFailed = false
        do {
            _ = try SealedPush.unseal(masterKey: masterKey, envelope: tamperedSeq)
        } catch PushSealError.authFailed {
            seqTamperFailed = true
        }
        expectTrue(seqTamperFailed, "tampered seq fails AEAD authentication")

        let tamperedSkey = SealedEnvelope(
            v: alertEnvelope.v,
            grant: alertEnvelope.grant,
            id: alertEnvelope.id,
            kind: alertEnvelope.kind,
            seq: alertEnvelope.seq,
            structural_key: "decision:other:tool_approval",
            nonce: alertEnvelope.nonce,
            ct: alertEnvelope.ct
        )
        var skeyTamperFailed = false
        do {
            _ = try SealedPush.unseal(masterKey: masterKey, envelope: tamperedSkey)
        } catch PushSealError.authFailed {
            skeyTamperFailed = true
        }
        expectTrue(skeyTamperFailed, "tampered structural_key fails AEAD authentication")

        let tamperedVersion = SealedEnvelope(
            v: 2,
            grant: alertEnvelope.grant,
            id: alertEnvelope.id,
            kind: alertEnvelope.kind,
            seq: alertEnvelope.seq,
            structural_key: alertEnvelope.structural_key,
            nonce: alertEnvelope.nonce,
            ct: alertEnvelope.ct
        )
        var versionTamperFailed = false
        do {
            _ = try SealedPush.unseal(masterKey: masterKey, envelope: tamperedVersion)
        } catch PushSealError.unsupportedVersion(2) {
            versionTamperFailed = true
        }
        expectTrue(versionTamperFailed, "tampered version rejected")

        // Direct AES-GCM check proving version byte is authenticated in AAD
        let nonceBytes = SealedPush.base64URLDecode(alertEnvelope.nonce)!
        let combinedCT = SealedPush.base64URLDecode(alertEnvelope.ct)!
        let box = try AES.GCM.SealedBox(
            nonce: try AES.GCM.Nonce(data: nonceBytes),
            ciphertext: combinedCT.prefix(combinedCT.count - SealedPush.tagLength),
            tag: combinedCT.suffix(SealedPush.tagLength)
        )
        let v2AAD = SealedPush.canonicalAAD(
            version: 2,
            grant: alertEnvelope.grant,
            id: alertEnvelope.id,
            kind: alertEnvelope.kind,
            seq: alertEnvelope.seq,
            structuralKey: alertEnvelope.structural_key
        )
        var v2AadFailed = false
        do {
            _ = try AES.GCM.open(box, using: SymmetricKey(data: derivedKey), authenticating: v2AAD)
        } catch {
            v2AadFailed = true
        }
        expectTrue(v2AadFailed, "tampered version byte in canonicalAAD fails AEAD authentication")

        // 5. Replay rejection
        var replayFailed = false
        do {
            _ = try SealedPush.unsealWithLedger(masterKey: masterKey, envelope: alertEnvelope, ledger: &ledger)
        } catch PushSealError.replayRejected {
            replayFailed = true
        }
        expectTrue(replayFailed, "replayed alert envelope rejected")

        // 6. File-locked ledger round-trip
        let tmpDir = FileManager.default.temporaryDirectory.appendingPathComponent("ferryx-ledger-test-\(UUID().uuidString)")
        let ledgerURL = tmpDir.appendingPathComponent("seq-ledger.json")
        defer { try? FileManager.default.removeItem(at: tmpDir) }
        try SeqLedger.withFileLock(for: ledgerURL) {
            try ledger.save(to: ledgerURL)
        }
        expectTrue(FileManager.default.fileExists(atPath: SeqLedger.lockURL(for: ledgerURL).path), "seq-ledger.lock created")
        let reloadedLedger = try SeqLedger.withFileLock(for: ledgerURL) {
            try SeqLedger.load(from: ledgerURL)
        }
        expectEqual(reloadedLedger.floor(for: alertEnvelope.grant), clearEnvelope.seq, "reloaded locked ledger floor")

        print("SealedPushVectorTests: \(passed) passed, \(failed) failed")
        if failed > 0 {
            exit(1)
        }
    }
}
#endif
