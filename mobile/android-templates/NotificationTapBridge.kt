package com.ferryx.mobile

import android.content.Context
import android.content.Intent
import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyProperties
import java.io.File
import java.io.FileOutputStream
import java.nio.charset.StandardCharsets
import java.security.KeyStore
import java.security.MessageDigest
import javax.crypto.AEADBadTagException
import javax.crypto.Cipher
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey
import javax.crypto.spec.GCMParameterSpec

/**
 * Forwards a tapped Ferryx notification's deep link to Rust (`mobile/src-tauri/src/android_notify.rs`).
 * MainActivity calls [handleIntent] from `onCreate` (cold launch) and `onNewIntent` (warm resume).
 * Rust validates the link against the canonical relative forms; nothing here trusts it.
 *
 * It also seals the device attach identity for `mobile/src-tauri/src/attach_bridge.rs`
 * ([loadDeviceKey] / [storeDeviceKey]): an AES-256-GCM blob in no-backup storage under a Keystore
 * key that needs no user authentication, so a background reconnect never prompts. Any failure
 * throws, and never falls back to plaintext. Only [ATTACH_KEY_DAMAGED] lets Rust replace the identity.
 */
object NotificationTapBridge {
  const val DEEP_LINK_EXTRA = "ferryx_deep_link"
  /** Marks a tap of the mail attention notice; Rust checks in instead of opening a link. */
  const val ATTENTION_LINK = "ferryx-mail-attention"
  private const val ATTACH_KEY_ALIAS = "ferryx_attach_identity_v1"
  private const val ATTACH_BLOB = "ferryx-attach/identity.bin"
  /** The message for a blob that can never be opened again; `attach_bridge.rs` matches it. */
  private const val ATTACH_KEY_DAMAGED = "ATTACH_KEY_DAMAGED"
  private const val GCM_IV_LENGTH = 12
  private const val GCM_TAG_LENGTH = 16
  private const val PUSH_SEAL_KEY_ALIAS = "ferryx_push_seal_wrap_v1"
  private const val PUSH_SEAL_DIR = "ferryx-push-seal"
  private const val TRANSFORMATION = "AES/GCM/NoPadding"
  private val pushSealStoreLock = Any()

  @JvmStatic
  fun handleIntent(intent: Intent?) {
    val url = intent?.getStringExtra(DEEP_LINK_EXTRA) ?: return
    // Consume the extra so a configuration change or a re-delivered intent does not replay it.
    intent.removeExtra(DEEP_LINK_EXTRA)
    try {
      nativeOnTap(url)
    } catch (_: UnsatisfiedLinkError) {
      // The Rust library is not loaded yet; the tap is lost rather than crashing the launch.
    }
  }

  @JvmStatic
  external fun nativeOnTap(url: String)

  /**
   * Returns an existing valid 32-byte base64url seal key for [grant] from Android Keystore-sealed
   * no-backup storage (migrating and deleting any legacy plaintext `SharedPreferences` entry), or
   * seals and persists [candidateKeyB64] synchronously so upload + FCM decryption stay aligned.
   */
  @JvmStatic
  fun ensurePushSealKey(context: Context, grant: String, candidateKeyB64: String): String {
    val trimmedGrant = grant.trim()
    if (trimmedGrant.isEmpty()) {
      throw IllegalArgumentException("INVALID_GRANT")
    }
    synchronized(pushSealStoreLock) {
      val prefKey = PushPayloadDecoder.sealKeyPrefKey(trimmedGrant)
      val existing = loadOrMigratePushSealKeyLocked(context, prefKey)
      if (existing != null) {
        try {
          return PushPayloadDecoder.base64UrlEncode(existing)
        } finally {
          existing.fill(0)
        }
      }
      val candidateBytes = PushPayloadDecoder.decodeKeyB64(candidateKeyB64)
      try {
        storeEncryptedPushSealKey(context, prefKey, candidateBytes.copyOf())
        return PushPayloadDecoder.base64UrlEncode(candidateBytes)
      } finally {
        candidateBytes.fill(0)
      }
    }
  }

  /**
   * Loads the 32-byte push seal key for [grant] from Android Keystore-sealed no-backup storage
   * (falling back to the legacy master key account and migrating any plaintext preference entry).
   */
  @JvmStatic
  fun loadPushSealKey(context: Context, grant: String): ByteArray? {
    synchronized(pushSealStoreLock) {
      val prefKey = PushPayloadDecoder.sealKeyPrefKey(grant)
      loadOrMigratePushSealKeyLocked(context, prefKey)?.let { return it }
      if (prefKey != PushPayloadDecoder.MASTER_KEY_PREF) {
        loadOrMigratePushSealKeyLocked(context, PushPayloadDecoder.MASTER_KEY_PREF)?.let { return it }
      }
      return null
    }
  }

  /**
   * Resets the persisted replay-protection sequence ledger for [grant] under the shared ledger
   * lock so fresh `seq = 1` envelopes are accepted after key rotation or device re-pair.
   */
  @JvmStatic
  fun resetPushSeqLedger(context: Context, grant: String) {
    val trimmedGrant = grant.trim()
    if (trimmedGrant.isEmpty()) {
      throw IllegalArgumentException("INVALID_GRANT")
    }
    val ledgerFile = File(context.filesDir, PushPayloadDecoder.SEQ_LEDGER_RELATIVE_PATH)
    PushPayloadDecoder.SeqLedger.withLock {
      val ledger = PushPayloadDecoder.SeqLedger.load(ledgerFile)
      ledger.resetGrant(trimmedGrant)
      ledger.saveAtomically(ledgerFile)
    }
  }

  private fun loadOrMigratePushSealKeyLocked(context: Context, prefKey: String): ByteArray? {
    val encrypted = try {
      loadEncryptedPushSealKey(context, prefKey)
    } catch (_: Exception) {
      null
    }
    if (encrypted != null) {
      if (encrypted.size == PushPayloadDecoder.KEY_LEN) {
        removeLegacyPushSealPref(context, prefKey)
        return encrypted
      }
      encrypted.fill(0)
    }
    val prefs = context.getSharedPreferences(PushPayloadDecoder.SEAL_KEY_PREFS, Context.MODE_PRIVATE)
    val legacy = prefs.getString(prefKey, null)?.trim()
    if (legacy.isNullOrEmpty()) return null
    val decoded = try {
      PushPayloadDecoder.decodeKeyB64(legacy)
    } catch (_: Exception) {
      prefs.edit().remove(prefKey).commit()
      return null
    }
    try {
      storeEncryptedPushSealKey(context, prefKey, decoded.copyOf())
      prefs.edit().remove(prefKey).commit()
      return decoded
    } catch (e: Exception) {
      decoded.fill(0)
      throw e
    }
  }

  private fun removeLegacyPushSealPref(context: Context, prefKey: String) {
    val prefs = context.getSharedPreferences(PushPayloadDecoder.SEAL_KEY_PREFS, Context.MODE_PRIVATE)
    if (prefs.contains(prefKey)) {
      prefs.edit().remove(prefKey).commit()
    }
  }

  private fun pushSealBlobFile(context: Context, prefKey: String): File {
    val digest = MessageDigest.getInstance("SHA-256")
      .digest(prefKey.toByteArray(StandardCharsets.UTF_8))
    val digits = "0123456789abcdef"
    val hex = CharArray(digest.size * 2)
    for (i in digest.indices) {
      val b = digest[i].toInt() and 0xFF
      hex[i * 2] = digits[b ushr 4]
      hex[i * 2 + 1] = digits[b and 0x0F]
    }
    return File(File(context.noBackupFilesDir, PUSH_SEAL_DIR), "${String(hex)}.bin")
  }

  private fun loadEncryptedPushSealKey(context: Context, prefKey: String): ByteArray? {
    val file = pushSealBlobFile(context, prefKey)
    if (!file.exists()) return null
    val key = KeystoreKeys.find(PUSH_SEAL_KEY_ALIAS)
      ?: throw IllegalStateException("PUSH_SEAL_KEY_MISSING")
    val bytes = file.readBytes()
    val ivLength = bytes.firstOrNull()?.toInt()?.and(0xFF)
      ?: throw IllegalStateException("PUSH_SEAL_BLOB_CORRUPT")
    if (ivLength <= 0 || bytes.size <= 1 + ivLength) {
      throw IllegalStateException("PUSH_SEAL_BLOB_CORRUPT")
    }
    val cipher = Cipher.getInstance(TRANSFORMATION)
    cipher.init(Cipher.DECRYPT_MODE, key, GCMParameterSpec(128, bytes, 1, ivLength))
    return cipher.doFinal(bytes, 1 + ivLength, bytes.size - 1 - ivLength)
  }

  private fun storeEncryptedPushSealKey(context: Context, prefKey: String, rawKey: ByteArray) {
    try {
      val key = KeystoreKeys.find(PUSH_SEAL_KEY_ALIAS) ?: KeystoreKeys.create(PUSH_SEAL_KEY_ALIAS)
      val cipher = Cipher.getInstance(TRANSFORMATION).apply { init(Cipher.ENCRYPT_MODE, key) }
      val sealed = cipher.doFinal(rawKey)
      val iv = cipher.iv
      val target = pushSealBlobFile(context, prefKey).apply { parentFile?.mkdirs() }
      val staging = File(
        target.parentFile,
        "${target.name}.${System.nanoTime()}.${Thread.currentThread().id}.tmp",
      )
      try {
        replaceDurably(target, staging, byteArrayOf(iv.size.toByte()) + iv + sealed)
      } catch (e: Exception) {
        staging.delete()
        throw e
      }
    } finally {
      rawKey.fill(0)
    }
  }

  /** The unsealed attach identity, or null before the first [storeDeviceKey]. */
  @JvmStatic
  fun loadDeviceKey(context: Context): ByteArray? {
    val file = File(context.noBackupFilesDir, ATTACH_BLOB)
    if (!file.exists()) return null
    val key = checkNotNull(KeystoreKeys.find(ATTACH_KEY_ALIAS)) { ATTACH_KEY_DAMAGED }
    val bytes = file.readBytes()
    val start = 1 + GCM_IV_LENGTH
    check(bytes.size >= start + GCM_TAG_LENGTH && bytes[0].toInt() == GCM_IV_LENGTH) { ATTACH_KEY_DAMAGED }
    val cipher = Cipher.getInstance(TRANSFORMATION)
    cipher.init(Cipher.DECRYPT_MODE, key, GCMParameterSpec(128, bytes, 1, GCM_IV_LENGTH))
    return try {
      cipher.doFinal(bytes, start, bytes.size - start)
    } catch (_: AEADBadTagException) {
      throw IllegalStateException(ATTACH_KEY_DAMAGED)
    }
  }

  /** Moves a damaged blob aside before a new identity takes its place. */
  @JvmStatic
  fun keepDamagedDeviceKey(context: Context) {
    val file = File(context.noBackupFilesDir, ATTACH_BLOB)
    check(!file.exists() || file.renameTo(File(file.path + ".damaged"))) { "KEY_STORE_FAILED" }
  }

  /** Seals and atomically replaces the attach identity; zeroes [value] either way. */
  @JvmStatic
  fun storeDeviceKey(context: Context, value: ByteArray) {
    try {
      val key = KeystoreKeys.find(ATTACH_KEY_ALIAS) ?: KeystoreKeys.create(ATTACH_KEY_ALIAS)
      val cipher = Cipher.getInstance(TRANSFORMATION).apply { init(Cipher.ENCRYPT_MODE, key) }
      val sealed = cipher.doFinal(value)
      val iv = cipher.iv
      val target = File(context.noBackupFilesDir, ATTACH_BLOB).apply { parentFile?.mkdirs() }
      val staging = File(target.parentFile, "${target.name}.tmp")
      replaceDurably(target, staging, byteArrayOf(iv.size.toByte()) + iv + sealed)
    } finally {
      value.fill(0)
    }
  }

  /** Synced before the rename, so a power cut leaves the old file or the new one and never an empty one. */
  private fun replaceDurably(target: File, staging: File, bytes: ByteArray) {
    FileOutputStream(staging).use {
      it.write(bytes)
      it.fd.sync()
    }
    if (!staging.renameTo(target)) {
      staging.delete()
      throw IllegalStateException("KEY_STORE_FAILED")
    }
  }
}

/** The AES keys this app wraps its secrets with. Generating over one loses everything it wrapped. */
internal object KeystoreKeys {
  private const val KEYSTORE = "AndroidKeyStore"
  private const val PROBE_ALIAS = "ferryx_probe"

  /**
   * The key, or null only when the keystore has none; any failure throws. `containsAlias` is false for
   * every error, and up to Android 11 `getKey` is null for a lost connection too. Generating a key throws
   * then, so the second null counts only after the keystore has made one.
   */
  @Synchronized
  fun find(alias: String): SecretKey? = read(alias) ?: run {
    create(PROBE_ALIAS)
    read(alias).also { open().deleteEntry(PROBE_ALIAS) }
  }

  private fun open(): KeyStore = KeyStore.getInstance(KEYSTORE).apply { load(null) }

  private fun read(alias: String) = open().getKey(alias, null) as SecretKey?

  fun create(alias: String): SecretKey {
    val spec = KeyGenParameterSpec.Builder(alias, KeyProperties.PURPOSE_ENCRYPT or KeyProperties.PURPOSE_DECRYPT)
      .setBlockModes(KeyProperties.BLOCK_MODE_GCM)
      .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE)
      .setKeySize(256)
      .setUserAuthenticationRequired(false)
      .build()
    return KeyGenerator.getInstance(KeyProperties.KEY_ALGORITHM_AES, KEYSTORE).run {
      init(spec)
      generateKey()
    }
  }
}
