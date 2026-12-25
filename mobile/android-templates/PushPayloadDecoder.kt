package com.ferryx.mobile

import java.io.File
import java.nio.charset.StandardCharsets
import java.util.Base64
import javax.crypto.Cipher
import javax.crypto.Mac
import javax.crypto.spec.GCMParameterSpec
import javax.crypto.spec.SecretKeySpec

/**
 * Pure-JVM mirror of `src-tauri/src/remote/push_seal.rs`.
 *
 * Uses RFC 5869 HKDF-SHA256 (`info = "ferryx-push-seal-v1"`) + AES-256-GCM
 * (`AES/GCM/NoPadding`, 128-bit tag, 96-bit nonce) with canonical AAD
 * `"{grant}\u0000{id}\u0000{kind}"` and per-grant monotonic [SeqLedger].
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
    val PUSH_SEAL_INFO: ByteArray = "ferryx-push-seal-v1".toByteArray(StandardCharsets.UTF_8)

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

    fun canonicalAad(grant: String, id: String, kind: String): ByteArray =
        "$grant\u0000$id\u0000$kind".toByteArray(StandardCharsets.UTF_8)

    fun base64UrlEncode(bytes: ByteArray): String =
        Base64.getUrlEncoder().withoutPadding().encodeToString(bytes)

    fun base64UrlDecode(encoded: String): ByteArray {
        val trimmed = encoded.trim()
        return Base64.getUrlDecoder().decode(trimmed)
    }

    fun decodeKeyB64(encoded: String): ByteArray {
        val bytes = try {
            base64UrlDecode(encoded)
        } catch (_: IllegalArgumentException) {
            Base64.getDecoder().decode(encoded.trim())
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
        cipher.updateAAD(canonicalAad(envelope.grant, envelope.id, envelope.kind))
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
            val tmp = File(file.parentFile, "${file.name}.tmp")
            tmp.writeText(serialize(), StandardCharsets.UTF_8)
            if (!tmp.renameTo(file)) {
                tmp.copyTo(file, overwrite = true)
                tmp.delete()
            }
        }

        companion object {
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
