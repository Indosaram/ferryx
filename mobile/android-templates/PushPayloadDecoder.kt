package com.ferryx.mobile

import java.io.File
import java.nio.ByteBuffer
import java.nio.ByteOrder
import java.nio.charset.StandardCharsets
import java.security.MessageDigest
import javax.crypto.Cipher
import javax.crypto.Mac
import javax.crypto.spec.GCMParameterSpec
import javax.crypto.spec.SecretKeySpec

/**
 * Pure-JVM mirror of `src-tauri/src/remote/push_seal.rs`.
 *
 * Uses RFC 5869 HKDF-SHA256 (`info = "ferryx-push-seal-v1"`) + AES-256-GCM
 * (`AES/GCM/NoPadding`, 128-bit tag, 96-bit nonce) with canonical binary AAD
 * binding `(v, grant, id, kind, seq, structural_key)` and per-grant monotonic [SeqLedger].
 */
object PushPayloadDecoder {
    const val SEAL_VERSION = 1
    const val MAX_SEALED_BYTES = 2048
    const val KEY_LEN = 32
    const val NONCE_LEN = 12
    const val GCM_TAG_BITS = 128
    const val MAX_RECENT_IDS = 128
    const val SEAL_KEY_PREFS = "ferryx_push_seal"
    const val MASTER_KEY_PREF = "master_key_b64url"
    const val SEAL_KEY_PREF_PREFIX = "seal_key_"
    const val SEQ_LEDGER_RELATIVE_PATH = "push/seq-ledger.tsv"
    val PUSH_SEAL_INFO: ByteArray = "ferryx-push-seal-v1".toByteArray(StandardCharsets.UTF_8)
    private const val BASE64URL_ALPHABET =
        "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_"

    fun sealKeyPrefKey(grant: String): String {
        val trimmed = grant.trim()
        return if (trimmed.isEmpty()) MASTER_KEY_PREF else "$SEAL_KEY_PREF_PREFIX$trimmed"
    }

    fun resolveDeepLink(url: String?, actionUrl: String?): String {
        val primary = url?.trim().orEmpty()
        if (primary.isNotEmpty()) return primary
        return actionUrl?.trim().orEmpty()
    }

    data class SealedEnvelope(
        val v: Int,
        val grant: String,
        val id: String,
        val kind: String,
        val seq: Long,
        val structuralKey: String,
        val nonce: String,
        val ct: String,
    )

    sealed class DecodeResult {
        data class Clear(val structuralKey: String, val grant: String, val id: String, val seq: Long) : DecodeResult()
        data class Alert(
            val envelope: SealedEnvelope,
            val plaintextJson: String,
        ) : DecodeResult()
        data class Failure(val reason: String) : DecodeResult()
    }

    class PushSealException(message: String) : RuntimeException(message)

    fun hmacSha256(key: ByteArray, message: ByteArray): ByteArray {
        val mac = Mac.getInstance("HmacSHA256")
        mac.init(SecretKeySpec(key, "HmacSHA256"))
        return mac.doFinal(message)
    }

    /** RFC 5869 HKDF-SHA256 extract-then-expand (single 32-byte block T(1)). */
    fun derivePushKey(
        masterKey: ByteArray,
        salt: ByteArray = ByteArray(0),
        info: ByteArray = PUSH_SEAL_INFO,
    ): ByteArray {
        val effectiveSalt = if (salt.isEmpty()) ByteArray(32) else salt
        val prk = hmacSha256(effectiveSalt, masterKey)
        val expandInput = ByteArray(info.size + 1)
        System.arraycopy(info, 0, expandInput, 0, info.size)
        expandInput[info.size] = 0x01
        return hmacSha256(prk, expandInput)
    }

    /**
     * Canonical binary AAD:
     * `[version: u8] || len_be32(grant) || grant_utf8 || len_be32(id) || id_utf8 || len_be32(kind) || kind_utf8 || seq_be64 || len_be32(structural_key) || structural_key_utf8`.
     */
    fun canonicalAad(
        version: Int,
        grant: String,
        id: String,
        kind: String,
        seq: Long,
        structuralKey: String,
    ): ByteArray {
        val grantBytes = grant.toByteArray(StandardCharsets.UTF_8)
        val idBytes = id.toByteArray(StandardCharsets.UTF_8)
        val kindBytes = kind.toByteArray(StandardCharsets.UTF_8)
        val skeyBytes = structuralKey.toByteArray(StandardCharsets.UTF_8)
        val buf = ByteBuffer.allocate(
            1 + 4 + grantBytes.size + 4 + idBytes.size + 4 + kindBytes.size + 8 + 4 + skeyBytes.size,
        ).order(ByteOrder.BIG_ENDIAN)
        buf.put((version and 0xFF).toByte())
        buf.putInt(grantBytes.size)
        buf.put(grantBytes)
        buf.putInt(idBytes.size)
        buf.put(idBytes)
        buf.putInt(kindBytes.size)
        buf.put(kindBytes)
        buf.putLong(seq)
        buf.putInt(skeyBytes.size)
        buf.put(skeyBytes)
        return buf.array()
    }

    fun aadSha256Hex(
        version: Int,
        grant: String,
        id: String,
        kind: String,
        seq: Long,
        structuralKey: String,
    ): String {
        val digest = MessageDigest.getInstance("SHA-256")
            .digest(canonicalAad(version, grant, id, kind, seq, structuralKey))
        val hex = CharArray(digest.size * 2)
        val digits = "0123456789abcdef"
        for (i in digest.indices) {
            val b = digest[i].toInt() and 0xFF
            hex[i * 2] = digits[b ushr 4]
            hex[i * 2 + 1] = digits[b and 0x0F]
        }
        return String(hex)
    }

    /** Pure-Kotlin RFC 4648 base64url (no-pad) encoder (compatible with Android API 24+ and JVM). */
    fun base64UrlEncode(bytes: ByteArray): String {
        if (bytes.isEmpty()) return ""
        val out = StringBuilder(((bytes.size + 2) / 3) * 4)
        var i = 0
        while (i < bytes.size) {
            val b0 = bytes[i].toInt() and 0xFF
            val rem = bytes.size - i
            if (rem >= 3) {
                val b1 = bytes[i + 1].toInt() and 0xFF
                val b2 = bytes[i + 2].toInt() and 0xFF
                val triple = (b0 shl 16) or (b1 shl 8) or b2
                out.append(BASE64URL_ALPHABET[(triple ushr 18) and 0x3F])
                out.append(BASE64URL_ALPHABET[(triple ushr 12) and 0x3F])
                out.append(BASE64URL_ALPHABET[(triple ushr 6) and 0x3F])
                out.append(BASE64URL_ALPHABET[triple and 0x3F])
                i += 3
            } else if (rem == 2) {
                val b1 = bytes[i + 1].toInt() and 0xFF
                val pair = (b0 shl 8) or b1
                out.append(BASE64URL_ALPHABET[(pair ushr 10) and 0x3F])
                out.append(BASE64URL_ALPHABET[(pair ushr 4) and 0x3F])
                out.append(BASE64URL_ALPHABET[(pair shl 2) and 0x3F])
                i += 2
            } else {
                out.append(BASE64URL_ALPHABET[(b0 ushr 2) and 0x3F])
                out.append(BASE64URL_ALPHABET[(b0 shl 4) and 0x3F])
                i += 1
            }
        }
        return out.toString()
    }

    private fun decodeBase64Char(ch: Char, urlSafe: Boolean): Int = when (ch) {
        in 'A'..'Z' -> ch.code - 'A'.code
        in 'a'..'z' -> ch.code - 'a'.code + 26
        in '0'..'9' -> ch.code - '0'.code + 52
        '-' -> if (urlSafe) 62 else -1
        '_' -> if (urlSafe) 63 else -1
        '+' -> if (!urlSafe) 62 else -1
        '/' -> if (!urlSafe) 63 else -1
        else -> -1
    }

    private fun decodeBase64Internal(encoded: String, urlSafe: Boolean): ByteArray {
        val trimmed = encoded.trim()
        if (trimmed.isEmpty()) return ByteArray(0)
        val body = when {
            trimmed.endsWith("==") -> {
                if (trimmed.length % 4 != 0) {
                    throw IllegalArgumentException("invalid base64 padding length")
                }
                trimmed.substring(0, trimmed.length - 2)
            }
            trimmed.endsWith("=") -> {
                if (trimmed.length % 4 != 0) {
                    throw IllegalArgumentException("invalid base64 padding length")
                }
                trimmed.substring(0, trimmed.length - 1)
            }
            else -> trimmed
        }
        val rem = body.length % 4
        if (rem == 1) {
            throw IllegalArgumentException("invalid base64 length: ${body.length}")
        }
        val outLen = (body.length / 4) * 3 + when (rem) {
            0 -> 0
            2 -> 1
            3 -> 2
            else -> throw IllegalArgumentException("invalid base64 length")
        }
        val out = ByteArray(outLen)
        var src = 0
        var dst = 0
        val fullGroups = (body.length / 4) * 4
        while (src < fullGroups) {
            val v0 = decodeBase64Char(body[src], urlSafe)
            val v1 = decodeBase64Char(body[src + 1], urlSafe)
            val v2 = decodeBase64Char(body[src + 2], urlSafe)
            val v3 = decodeBase64Char(body[src + 3], urlSafe)
            if (v0 < 0 || v1 < 0 || v2 < 0 || v3 < 0) {
                throw IllegalArgumentException("invalid base64 character")
            }
            out[dst++] = ((v0 shl 2) or (v1 ushr 4)).toByte()
            out[dst++] = (((v1 and 0x0F) shl 4) or (v2 ushr 2)).toByte()
            out[dst++] = (((v2 and 0x03) shl 6) or v3).toByte()
            src += 4
        }
        if (rem == 2) {
            val v0 = decodeBase64Char(body[src], urlSafe)
            val v1 = decodeBase64Char(body[src + 1], urlSafe)
            if (v0 < 0 || v1 < 0) {
                throw IllegalArgumentException("invalid base64 character")
            }
            if ((v1 and 0x0F) != 0) {
                throw IllegalArgumentException("non-zero trailing base64 bits")
            }
            out[dst] = ((v0 shl 2) or (v1 ushr 4)).toByte()
        } else if (rem == 3) {
            val v0 = decodeBase64Char(body[src], urlSafe)
            val v1 = decodeBase64Char(body[src + 1], urlSafe)
            val v2 = decodeBase64Char(body[src + 2], urlSafe)
            if (v0 < 0 || v1 < 0 || v2 < 0) {
                throw IllegalArgumentException("invalid base64 character")
            }
            if ((v2 and 0x03) != 0) {
                throw IllegalArgumentException("non-zero trailing base64 bits")
            }
            out[dst++] = ((v0 shl 2) or (v1 ushr 4)).toByte()
            out[dst] = (((v1 and 0x0F) shl 4) or (v2 ushr 2)).toByte()
        }
        return out
    }

    /** Pure-Kotlin RFC 4648 base64url decoder (unpadded or padded, API 24+ compatible). */
    fun base64UrlDecode(encoded: String): ByteArray = decodeBase64Internal(encoded, urlSafe = true)

    /** Pure-Kotlin RFC 4648 standard base64 decoder (API 24+ compatible). */
    fun base64StandardDecode(encoded: String): ByteArray = decodeBase64Internal(encoded, urlSafe = false)

    fun decodeKeyB64(encoded: String): ByteArray {
        val bytes = try {
            base64UrlDecode(encoded)
        } catch (_: IllegalArgumentException) {
            try {
                base64StandardDecode(encoded)
            } catch (e: IllegalArgumentException) {
                throw PushSealException("invalid push seal key encoding: ${e.message}")
            }
        }
        if (bytes.size != KEY_LEN) {
            throw PushSealException("invalid push seal key length: ${bytes.size}")
        }
        return bytes
    }

    fun unseal(masterKey: ByteArray, envelope: SealedEnvelope): ByteArray {
        if (envelope.v != SEAL_VERSION) {
            throw PushSealException("unsupported sealed push version: ${envelope.v}")
        }
        if (masterKey.size != KEY_LEN) {
            throw PushSealException("invalid push seal key length: ${masterKey.size}")
        }
        val nonceBytes = try {
            base64UrlDecode(envelope.nonce)
        } catch (e: IllegalArgumentException) {
            throw PushSealException("invalid nonce base64url: ${e.message}")
        }
        if (nonceBytes.size != NONCE_LEN) {
            throw PushSealException("invalid nonce length: ${nonceBytes.size}")
        }
        val ctBytes = try {
            base64UrlDecode(envelope.ct)
        } catch (e: IllegalArgumentException) {
            throw PushSealException("invalid ct base64url: ${e.message}")
        }

        val derivedKey = derivePushKey(masterKey)
        val cipher = Cipher.getInstance("AES/GCM/NoPadding")
        val spec = GCMParameterSpec(GCM_TAG_BITS, nonceBytes)
        cipher.init(Cipher.DECRYPT_MODE, SecretKeySpec(derivedKey, "AES"), spec)
        cipher.updateAAD(
            canonicalAad(
                envelope.v,
                envelope.grant,
                envelope.id,
                envelope.kind,
                envelope.seq,
                envelope.structuralKey,
            ),
        )
        val plaintext = try {
            cipher.doFinal(ctBytes)
        } catch (e: Exception) {
            throw PushSealException("AEAD authentication failed")
        }
        if (plaintext.size > MAX_SEALED_BYTES) {
            throw PushSealException("push payload exceeds MAX_SEALED_BYTES: ${plaintext.size}")
        }
        return plaintext
    }

    fun unsealWithLedger(
        masterKey: ByteArray,
        envelope: SealedEnvelope,
        ledger: SeqLedger,
    ): DecodeResult {
        return try {
            ledger.check(envelope.grant, envelope.seq, envelope.id)
            val plaintext = unseal(masterKey, envelope)
            ledger.record(envelope.grant, envelope.seq, envelope.id)
            if (envelope.kind == "clear") {
                DecodeResult.Clear(
                    structuralKey = envelope.structuralKey,
                    grant = envelope.grant,
                    id = envelope.id,
                    seq = envelope.seq,
                )
            } else {
                DecodeResult.Alert(
                    envelope = envelope,
                    plaintextJson = String(plaintext, StandardCharsets.UTF_8),
                )
            }
        } catch (e: PushSealException) {
            DecodeResult.Failure(e.message ?: "decode failed")
        }
    }

    /** Per-grant monotonic sequence floor + bounded recent-ID set for replay protection. */
    class SeqLedger {
        data class GrantState(
            var floor: Long = 0L,
            val recentIds: ArrayDeque<String> = ArrayDeque(),
            val recentSet: MutableSet<String> = linkedSetOf(),
        )

        private val grants: MutableMap<String, GrantState> = linkedMapOf()

        fun check(grant: String, seq: Long, id: String) {
            if (seq <= 0L) {
                throw PushSealException("replayed or invalid seq: grant=$grant seq=$seq id=$id")
            }
            val state = grants[grant] ?: return
            if (seq <= state.floor || state.recentSet.contains(id)) {
                throw PushSealException("replayed or out-of-order push: grant=$grant seq=$seq id=$id")
            }
        }

        fun record(grant: String, seq: Long, id: String) {
            val state = grants.getOrPut(grant) { GrantState() }
            if (seq > state.floor) {
                state.floor = seq
            }
            if (state.recentSet.add(id)) {
                state.recentIds.addLast(id)
                while (state.recentIds.size > MAX_RECENT_IDS) {
                    val removed = state.recentIds.removeFirst()
                    state.recentSet.remove(removed)
                }
            }
        }

        fun floor(grant: String): Long = grants[grant]?.floor ?: 0L

        fun resetGrant(grant: String) {
            grants.remove(grant)
        }

        fun serialize(): String {
            val sb = StringBuilder()
            for ((grant, state) in grants) {
                val ids = state.recentIds.joinToString(",")
                sb.append("$grant\t${state.floor}\t$ids\n")
            }
            return sb.toString()
        }

        fun saveAtomically(file: File) {
            file.parentFile?.mkdirs()
            val tmp = File(
                file.parentFile,
                "${file.name}.${System.nanoTime()}.${Thread.currentThread().id}.tmp",
            )
            try {
                tmp.writeText(serialize(), StandardCharsets.UTF_8)
                if (!tmp.renameTo(file)) {
                    tmp.copyTo(file, overwrite = true)
                    tmp.delete()
                }
            } catch (e: Exception) {
                tmp.delete()
                throw e
            }
        }

        companion object {
            private val ledgerLock = Any()

            /** Serializes ledger load-modify-save across FCM delivery and JNI reset calls. */
            fun <T> withLock(block: () -> T): T = synchronized(ledgerLock) { block() }

            fun load(file: File): SeqLedger {
                val ledger = SeqLedger()
                if (!file.exists()) return ledger
                file.readLines(StandardCharsets.UTF_8).forEach { line ->
                    if (line.isBlank()) return@forEach
                    val parts = line.split("\t", limit = 3)
                    if (parts.size < 2) return@forEach
                    val grant = parts[0]
                    val floor = parts[1].toLongOrNull() ?: 0L
                    val ids = if (parts.size == 3 && parts[2].isNotEmpty()) parts[2].split(",") else emptyList()
                    val state = GrantState(floor = floor)
                    for (id in ids) {
                        if (state.recentSet.add(id)) {
                            state.recentIds.addLast(id)
                        }
                    }
                    ledger.grants[grant] = state
                }
                return ledger
            }
        }
    }
}
