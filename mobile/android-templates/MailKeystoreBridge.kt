package com.ferryx.mobile

import android.content.Context
import android.os.UserManager
import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyPermanentlyInvalidatedException
import android.security.keystore.KeyProperties
import java.io.File
import java.io.FileOutputStream
import java.security.KeyStore
import javax.crypto.AEADBadTagException
import javax.crypto.Cipher
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey
import javax.crypto.spec.GCMParameterSpec

/** A blob that can never be unwrapped; the message is what `mail/keystore/android.rs` matches. */
class MailKeyException : Exception("MAIL_KEY_MALFORMED")

/**
 * The Android half of the mail keystore, called over JNI from
 * `mobile/src-tauri/src/mail/keystore/android.rs`. Each secret is an AES-256-GCM blob, bound to its
 * name, wrapped by one non-exportable Android Keystore key that needs no user authentication (a
 * background sync must not prompt). Everything lives in no-backup storage, which neither cloud
 * backup nor device transfer copies; that includes the mail directory Rust creates under [dataDir].
 *
 * That storage is unreadable until the first unlock after a boot, when an existing blob looks
 * absent. Every entry point therefore fails instead of answering then, and a wrapping key that
 * exists but cannot be fetched fails too: only a real absence may read as "missing".
 */
object MailKeystoreBridge {
  private const val KEYSTORE = "AndroidKeyStore"
  private const val WRAP_KEY_ALIAS = "ferryx_mail_wrap_v1"
  private const val STORE_DIR = "ferryx-mail-keys"
  private const val TRANSFORMATION = "AES/GCM/NoPadding"
  private val NAME = Regex("^[A-Za-z0-9_.-]{1,200}$")

  @JvmStatic
  fun dataDir(context: Context): String = context.noBackupFilesDir.absolutePath.also { requireUnlocked(context) }

  /** The unwrapped secret, or null when the blob or the wrapping key is gone. */
  @JvmStatic
  fun load(context: Context, name: String): ByteArray? {
    val file = blob(context, name)
    if (!file.exists()) return null
    val key = wrapKey() ?: return null
    val bytes = file.readBytes()
    val ivLength = bytes.firstOrNull()?.toInt() ?: throw MailKeyException()
    if (ivLength <= 0 || bytes.size <= 1 + ivLength) throw MailKeyException()
    val cipher = Cipher.getInstance(TRANSFORMATION)
    try {
      cipher.init(Cipher.DECRYPT_MODE, key, GCMParameterSpec(128, bytes, 1, ivLength))
    } catch (invalidated: KeyPermanentlyInvalidatedException) {
      return null
    }
    cipher.updateAAD(name.toByteArray())
    return try {
      cipher.doFinal(bytes, 1 + ivLength, bytes.size - 1 - ivLength)
    } catch (tampered: AEADBadTagException) {
      throw MailKeyException()
    }
  }

  /** Wraps [value] and atomically writes it; zeroes [value] either way. */
  @JvmStatic
  fun store(context: Context, name: String, value: ByteArray) {
    try {
      val target = blob(context, name)
      val key = wrapKey() ?: createWrapKey()
      val cipher = Cipher.getInstance(TRANSFORMATION).apply { init(Cipher.ENCRYPT_MODE, key) }
      cipher.updateAAD(name.toByteArray())
      val sealed = cipher.doFinal(value)
      val iv = cipher.iv
      val staging = File(target.parentFile, "${target.name}.tmp")
      FileOutputStream(staging).use {
        it.write(byteArrayOf(iv.size.toByte()) + iv + sealed)
        it.fd.sync()
      }
      if (!staging.renameTo(target)) {
        staging.delete()
        throw IllegalStateException("MAIL_KEY_STORE_FAILED")
      }
    } finally {
      value.fill(0)
    }
  }

  /** Removes one secret. The wrapping key stays: other secrets use it. */
  @JvmStatic
  fun delete(context: Context, name: String) {
    val file = blob(context, name)
    if (file.exists() && !file.delete()) throw IllegalStateException("MAIL_KEY_DELETE_FAILED")
  }

  private fun blob(context: Context, name: String): File {
    require(NAME.matches(name)) { "MAIL_KEY_NAME" }
    requireUnlocked(context)
    val dir = File(context.noBackupFilesDir, STORE_DIR).apply { mkdirs() }
    return File(dir, "$name.bin")
  }

  private fun requireUnlocked(context: Context) {
    check(context.getSystemService(UserManager::class.java).isUserUnlocked) { "MAIL_KEY_LOCKED" }
  }

  private fun keyStore(): KeyStore = KeyStore.getInstance(KEYSTORE).apply { load(null) }

  /** The wrapping key, or null only when the keystore has none; generating over one would lose it. */
  private fun wrapKey(): SecretKey? {
    val store = keyStore()
    if (!store.containsAlias(WRAP_KEY_ALIAS)) return null
    return checkNotNull(store.getKey(WRAP_KEY_ALIAS, null) as? SecretKey) { "MAIL_KEY_UNREADABLE" }
  }

  private fun createWrapKey(): SecretKey {
    val spec = KeyGenParameterSpec.Builder(WRAP_KEY_ALIAS, KeyProperties.PURPOSE_ENCRYPT or KeyProperties.PURPOSE_DECRYPT)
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
