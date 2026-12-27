package com.ferryx.mobile

import android.content.Context
import android.content.Intent
import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyProperties
import java.io.File
import java.security.KeyStore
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
 * throws; Rust treats it as a store error and never falls back to plaintext.
 */
object NotificationTapBridge {
  const val DEEP_LINK_EXTRA = "ferryx_deep_link"
  /** Marks a tap of the mail attention notice; Rust checks in instead of opening a link. */
  const val ATTENTION_LINK = "ferryx-mail-attention"
  private const val KEYSTORE = "AndroidKeyStore"
  private const val ATTACH_KEY_ALIAS = "ferryx_attach_identity_v1"
  private const val ATTACH_BLOB = "ferryx-attach/identity.bin"
  private const val TRANSFORMATION = "AES/GCM/NoPadding"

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
   * Returns an existing valid 32-byte base64url seal key for [grant] from private storage, or
   * persists and returns [candidateKeyB64] synchronously so upload + FCM decryption stay aligned.
   */
  @JvmStatic
  fun ensurePushSealKey(context: Context, grant: String, candidateKeyB64: String): String {
    val trimmedGrant = grant.trim()
    if (trimmedGrant.isEmpty()) {
      throw IllegalArgumentException("INVALID_GRANT")
    }
    val prefs = context.getSharedPreferences(PushPayloadDecoder.SEAL_KEY_PREFS, Context.MODE_PRIVATE)
    val prefKey = PushPayloadDecoder.sealKeyPrefKey(trimmedGrant)
    val existing = prefs.getString(prefKey, null)?.trim()
    if (!existing.isNullOrEmpty()) {
      try {
        PushPayloadDecoder.decodeKeyB64(existing)
        return existing
      } catch (_: Exception) {
        // Corrupt entry; replace with fresh candidate key below.
      }
    }
    PushPayloadDecoder.decodeKeyB64(candidateKeyB64)
    val normalized = candidateKeyB64.trim()
    if (!prefs.edit().putString(prefKey, normalized).commit()) {
      throw IllegalStateException("SEAL_KEY_STORE_FAILED")
    }
    return normalized
  }

  /** The unsealed attach identity, or null before the first [storeDeviceKey]. */
  @JvmStatic
  fun loadDeviceKey(context: Context): ByteArray? {
    val file = File(context.noBackupFilesDir, ATTACH_BLOB)
    if (!file.exists()) return null
    val key = attachKeyStore().getKey(ATTACH_KEY_ALIAS, null) as? SecretKey
      ?: throw IllegalStateException("ATTACH_KEY_MISSING")
    val bytes = file.readBytes()
    val ivLength = bytes.firstOrNull()?.toInt() ?: throw IllegalStateException("ATTACH_BLOB_CORRUPT")
    if (ivLength <= 0 || bytes.size <= 1 + ivLength) throw IllegalStateException("ATTACH_BLOB_CORRUPT")
    val cipher = Cipher.getInstance(TRANSFORMATION)
    cipher.init(Cipher.DECRYPT_MODE, key, GCMParameterSpec(128, bytes, 1, ivLength))
    return cipher.doFinal(bytes, 1 + ivLength, bytes.size - 1 - ivLength)
  }

  /** Seals and atomically replaces the attach identity; zeroes [value] either way. */
  @JvmStatic
  fun storeDeviceKey(context: Context, value: ByteArray) {
    try {
      val key = attachKeyStore().getKey(ATTACH_KEY_ALIAS, null) as? SecretKey ?: createAttachKey()
      val cipher = Cipher.getInstance(TRANSFORMATION).apply { init(Cipher.ENCRYPT_MODE, key) }
      val sealed = cipher.doFinal(value)
      val iv = cipher.iv
      val target = File(context.noBackupFilesDir, ATTACH_BLOB).apply { parentFile?.mkdirs() }
      val staging = File(target.parentFile, "${target.name}.tmp")
      staging.writeBytes(byteArrayOf(iv.size.toByte()) + iv + sealed)
      if (!staging.renameTo(target)) {
        staging.delete()
        throw IllegalStateException("ATTACH_STORE_FAILED")
      }
    } finally {
      value.fill(0)
    }
  }

  private fun attachKeyStore(): KeyStore = KeyStore.getInstance(KEYSTORE).apply { load(null) }

  private fun createAttachKey(): SecretKey {
    val spec = KeyGenParameterSpec.Builder(ATTACH_KEY_ALIAS, KeyProperties.PURPOSE_ENCRYPT or KeyProperties.PURPOSE_DECRYPT)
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
