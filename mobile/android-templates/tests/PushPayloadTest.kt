package com.ferryx.mobile

import java.nio.charset.StandardCharsets
import java.nio.file.Files
import javax.crypto.Cipher
import javax.crypto.spec.GCMParameterSpec
import javax.crypto.spec.SecretKeySpec

private fun assertEq(actual: Any?, expected: Any?, label: String) {
    if (actual != expected) {
        throw AssertionError("$label failed: expected=<$expected> actual=<$actual>")
    }
}

private fun assertTrue(condition: Boolean, label: String) {
    if (!condition) throw AssertionError("$label failed")
}

private fun sealDeterministic(
    masterKey: ByteArray,
    grant: String,
    id: String,
    kind: String,
    seq: Long,
    structuralKey: String,
    nonce: ByteArray,
    plaintext: String,
): PushPayloadDecoder.SealedEnvelope {
    val derived = PushPayloadDecoder.derivePushKey(masterKey)
    val cipher = Cipher.getInstance("AES/GCM/NoPadding")
    cipher.init(Cipher.ENCRYPT_MODE, SecretKeySpec(derived, "AES"), GCMParameterSpec(128, nonce))
    cipher.updateAAD(PushPayloadDecoder.canonicalAad(grant, id, kind))
    val ct = cipher.doFinal(plaintext.toByteArray(StandardCharsets.UTF_8))
    return PushPayloadDecoder.SealedEnvelope(
        v = 1,
        grant = grant,
        id = id,
        kind = kind,
        seq = seq,
        structuralKey = structuralKey,
        nonce = PushPayloadDecoder.base64UrlEncode(nonce),
        ct = PushPayloadDecoder.base64UrlEncode(ct),
    )
}

fun main() {
    // 1. Task 7 exact Rust deterministic vector verification
    val masterKey = ByteArray(32) { it.toByte() }
    val nonce = ByteArray(12) { it.toByte() }
    val expectedDerivedB64 = "tBY7fMdiwMfUND8ke2DvroDfhcWNL0-v8OFqs2V_zRk"
    val expectedCtB64 = "MbjVKG3m4CJDMnfFb3zV0npqopaCprvgRNyWAsDsb-LqsizrMexpNC299PUeaKxSam8dHx2iEQm69ixKsg4CS4ql0H_QkaDzBGiTHS7pM4h_M9GorKC2YDtsYtkLk1mD8YNKwdJ6UL5SkbDdBQmz4NBp"
    val expectedPlaintext = """{"agent_id":"sess-abc","state":"decision","title":"Decision needed","body":"Agent needs approval"}"""

    val derived = PushPayloadDecoder.derivePushKey(masterKey)
    assertEq(PushPayloadDecoder.base64UrlEncode(derived), expectedDerivedB64, "derived_key_b64url")

    val vectorEnv = PushPayloadDecoder.SealedEnvelope(
        v = 1,
        grant = "dev-grant-01",
        id = "notif-0001",
        kind = "decision",
        seq = 42L,
        structuralKey = "decision:sess-abc:tool_approval",
        nonce = PushPayloadDecoder.base64UrlEncode(nonce),
        ct = expectedCtB64,
    )
    val ledger = PushPayloadDecoder.SeqLedger()
    val decoded = PushPayloadDecoder.unsealWithLedger(masterKey, vectorEnv, ledger)
    assertTrue(decoded is PushPayloadDecoder.DecodeResult.Alert, "vector decode is Alert")
    assertEq((decoded as PushPayloadDecoder.DecodeResult.Alert).plaintextJson, expectedPlaintext, "vector plaintext")
    assertEq(ledger.floor("dev-grant-01"), 42L, "ledger floor advanced")

    // 2. Replayed seq and duplicate id rejected
    val replaySameSeq = PushPayloadDecoder.unsealWithLedger(masterKey, vectorEnv, ledger)
    assertTrue(replaySameSeq is PushPayloadDecoder.DecodeResult.Failure, "replay same seq rejected")

    val lowerSeqEnv = vectorEnv.copy(seq = 41L, id = "notif-0000")
    val replayLower = PushPayloadDecoder.unsealWithLedger(masterKey, lowerSeqEnv, ledger)
    assertTrue(replayLower is PushPayloadDecoder.DecodeResult.Failure, "replay lower seq rejected")

    val dupIdEnv = sealDeterministic(masterKey, "dev-grant-01", "notif-0001", "decision", 43L, "decision:sess-abc:tool_approval", nonce, expectedPlaintext)
    val replayDupId = PushPayloadDecoder.unsealWithLedger(masterKey, dupIdEnv, ledger)
    assertTrue(replayDupId is PushPayloadDecoder.DecodeResult.Failure, "duplicate id rejected")

    // 3. Tampered AAD rejected
    val tamperedKind = vectorEnv.copy(kind = "finished", seq = 50L, id = "notif-0050")
    val tamperedResult = PushPayloadDecoder.unsealWithLedger(masterKey, tamperedKind, ledger)
    assertTrue(tamperedResult is PushPayloadDecoder.DecodeResult.Failure, "tampered AAD kind rejected")
    assertEq(ledger.floor("dev-grant-01"), 42L, "ledger floor unchanged on auth failure")

    // 4. kind == "clear" returns Clear result and advances ledger
    val clearEnv = sealDeterministic(
        masterKey = masterKey,
        grant = "dev-grant-01",
        id = "notif-clear-1",
        kind = "clear",
        seq = 44L,
        structuralKey = "decision:sess-abc:tool_approval",
        nonce = nonce,
        plaintext = """{"state":"clear"}""",
    )
    val clearResult = PushPayloadDecoder.unsealWithLedger(masterKey, clearEnv, ledger)
    assertTrue(clearResult is PushPayloadDecoder.DecodeResult.Clear, "clear kind returns Clear")
    assertEq((clearResult as PushPayloadDecoder.DecodeResult.Clear).structuralKey, "decision:sess-abc:tool_approval", "clear structural_key")
    assertEq(ledger.floor("dev-grant-01"), 44L, "ledger floor advanced on clear")

    // 5. Persistence round-trip + resetGrant
    val tmpFile = Files.createTempFile("ferryx-ledger-", ".tsv").toFile()
    try {
        ledger.saveAtomically(tmpFile)
        val reloaded = PushPayloadDecoder.SeqLedger.load(tmpFile)
        assertEq(reloaded.floor("dev-grant-01"), 44L, "reloaded floor")
        reloaded.resetGrant("dev-grant-01")
        assertEq(reloaded.floor("dev-grant-01"), 0L, "resetGrant clears floor")
    } finally {
        tmpFile.delete()
    }

    println("PushPayloadTest: PASS (5 checks)")
}
