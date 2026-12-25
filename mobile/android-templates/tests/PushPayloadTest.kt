package com.ferryx.mobile

import java.io.File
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

fun main(args: Array<String>) {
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

    println("PushPayloadTest: PASS (5 core checks)")

    // 6. Wire vector verification against contracts/notification-wire-vectors.json
    val vectorsFile = resolveVectorsFile(args)
    val vectorsJson = vectorsFile.readText(StandardCharsets.UTF_8)
    verifyWireVectors(vectorsJson)
}

private fun resolveVectorsFile(args: Array<String>): File {
    if (args.isNotEmpty()) {
        val candidate = File(args[0])
        if (candidate.exists()) return candidate
    }
    val candidates = listOf(
        File("contracts/notification-wire-vectors.json"),
        File("../contracts/notification-wire-vectors.json"),
        File("../../contracts/notification-wire-vectors.json"),
        File("../../../contracts/notification-wire-vectors.json"),
    )
    return candidates.firstOrNull { it.exists() }
        ?: throw AssertionError("Could not locate contracts/notification-wire-vectors.json")
}

private class MiniJson(private val src: String) {
    private var pos = 0

    fun parseValue(): Any? {
        skipWs()
        if (pos >= src.length) throw AssertionError("unexpected EOF")
        return when (src[pos]) {
            '{' -> parseObject()
            '[' -> parseArray()
            '"' -> parseString()
            't', 'f' -> parseBoolean()
            'n' -> { pos += 4; null }
            else -> parseNumber()
        }
    }

    private fun skipWs() {
        while (pos < src.length && src[pos].isWhitespace()) pos++
    }

    private fun parseObject(): Map<String, Any?> {
        pos++ // '{'
        val map = linkedMapOf<String, Any?>()
        skipWs()
        if (src[pos] == '}') { pos++; return map }
        while (true) {
            skipWs()
            val key = parseString()
            skipWs()
            if (src[pos] != ':') throw AssertionError("expected ':' at $pos")
            pos++
            map[key] = parseValue()
            skipWs()
            when (src[pos]) {
                ',' -> pos++
                '}' -> { pos++; return map }
                else -> throw AssertionError("expected ',' or '}' at $pos")
            }
        }
    }

    private fun parseArray(): List<Any?> {
        pos++ // '['
        val list = mutableListOf<Any?>()
        skipWs()
        if (src[pos] == ']') { pos++; return list }
        while (true) {
            list.add(parseValue())
            skipWs()
            when (src[pos]) {
                ',' -> pos++
                ']' -> { pos++; return list }
                else -> throw AssertionError("expected ',' or ']' at $pos")
            }
        }
    }

    private fun parseString(): String {
        pos++ // '"'
        val sb = StringBuilder()
        while (pos < src.length) {
            val ch = src[pos++]
            if (ch == '"') return sb.toString()
            if (ch == '\\') {
                val esc = src[pos++]
                when (esc) {
                    '"', '\\', '/' -> sb.append(esc)
                    'b' -> sb.append('\b')
                    'f' -> sb.append('\u000C')
                    'n' -> sb.append('\n')
                    'r' -> sb.append('\r')
                    't' -> sb.append('\t')
                    'u' -> {
                        val hex = src.substring(pos, pos + 4)
                        pos += 4
                        sb.append(hex.toInt(16).toChar())
                    }
                    else -> throw AssertionError("invalid escape \\$esc")
                }
            } else {
                sb.append(ch)
            }
        }
        throw AssertionError("unterminated string")
    }

    private fun parseBoolean(): Boolean {
        return if (src.startsWith("true", pos)) {
            pos += 4; true
        } else {
            pos += 5; false
        }
    }

    private fun parseNumber(): Number {
        val start = pos
        while (pos < src.length && (src[pos].isDigit() || src[pos] in "-+.eE")) pos++
        val raw = src.substring(start, pos)
        return if (raw.contains('.') || raw.contains('e') || raw.contains('E')) raw.toDouble() else raw.toLong()
    }
}

@Suppress("UNCHECKED_CAST")
private fun verifyWireVectors(vectorsJson: String) {
    val root = MiniJson(vectorsJson).parseValue() as Map<String, Any?>
    val sealedPush = root["sealedPush"] as Map<String, Any?>

    val masterKeyB64 = sealedPush["masterKeyB64url"] as String
    val expectedDerivedB64 = sealedPush["derivedKeyB64url"] as String
    val masterKey = PushPayloadDecoder.decodeKeyB64(masterKeyB64)
    val derived = PushPayloadDecoder.derivePushKey(masterKey)
    assertEq(PushPayloadDecoder.base64UrlEncode(derived), expectedDerivedB64, "wire vector derivedKeyB64url")
    assertEq(sealedPush["androidDeepLinkExtra"] as String, "ferryx_deep_link", "wire vector androidDeepLinkExtra")

    // Per-grant key naming + url/action_url resolution
    assertEq(PushPayloadDecoder.sealKeyPrefKey("dev-grant-01"), "seal_key_dev-grant-01", "sealKeyPrefKey")
    assertEq(PushPayloadDecoder.sealKeyPrefKey("  "), "master_key_b64url", "sealKeyPrefKey blank fallback")
    assertEq(
        PushPayloadDecoder.resolveDeepLink("/?panel=decision&session=mac%3As1", "/?panel=session&session=mac%3As2"),
        "/?panel=decision&session=mac%3As1",
        "resolveDeepLink prefers url",
    )
    assertEq(
        PushPayloadDecoder.resolveDeepLink("", "/?panel=session&session=mac%3As2"),
        "/?panel=session&session=mac%3As2",
        "resolveDeepLink falls back to action_url",
    )

    fun toEnvelope(map: Map<String, Any?>): PushPayloadDecoder.SealedEnvelope =
        PushPayloadDecoder.SealedEnvelope(
            v = (map["v"] as Number).toInt(),
            grant = map["grant"] as String,
            id = map["id"] as String,
            kind = map["kind"] as String,
            seq = (map["seq"] as Number).toLong(),
            structuralKey = map["structural_key"] as String,
            nonce = map["nonce"] as String,
            ct = map["ct"] as String,
        )

    val ledger = PushPayloadDecoder.SeqLedger()

    // Alert golden vector
    val alert = sealedPush["alert"] as Map<String, Any?>
    val alertApns = alert["apns"] as Map<String, Any?>
    val alertEnv = toEnvelope(alertApns["envelope"] as Map<String, Any?>)
    val alertResult = PushPayloadDecoder.unsealWithLedger(masterKey, alertEnv, ledger)
    assertTrue(alertResult is PushPayloadDecoder.DecodeResult.Alert, "wire alert decodes as Alert")
    val alertPlaintext = (alertResult as PushPayloadDecoder.DecodeResult.Alert).plaintextJson
    assertEq(alertPlaintext, alert["plaintext"] as String, "wire alert plaintext")
    val alertPayload = MiniJson(alertPlaintext).parseValue() as Map<String, Any?>
    assertEq(
        PushPayloadDecoder.resolveDeepLink(alertPayload["url"] as? String, alertPayload["action_url"] as? String),
        alert["expectedUrl"] as String,
        "wire alert expectedUrl",
    )
    assertEq(alertPayload["loudness"] as? String, alert["expectedLoudness"] as String, "wire alert expectedLoudness")

    // Clear golden vector
    val clear = sealedPush["clear"] as Map<String, Any?>
    val clearApns = clear["apns"] as Map<String, Any?>
    val clearEnv = toEnvelope(clearApns["envelope"] as Map<String, Any?>)
    val clearResult = PushPayloadDecoder.unsealWithLedger(masterKey, clearEnv, ledger)
    assertTrue(clearResult is PushPayloadDecoder.DecodeResult.Clear, "wire clear decodes as Clear")
    assertEq((clearResult as PushPayloadDecoder.DecodeResult.Clear).structuralKey, clearEnv.structuralKey, "wire clear structuralKey")

    println("PushPayloadTest: PASS (wire vectors verified)")
}
