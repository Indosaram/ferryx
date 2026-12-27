package com.ferryx.mobile.auto

import android.content.Context
import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyProperties
import java.io.File
import java.security.KeyStore
import javax.crypto.Cipher
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey
import javax.crypto.spec.GCMParameterSpec

/**
 * Android Keystore AES-256-GCM store for Android Auto credentials and device tokens,
 * invoked over JNI by `mobile/src-tauri/src/car_bridge/jni_android.rs`.
 *
 * Stores atomic `ivLen + iv + ciphertext` blobs in `noBackupFilesDir/ferryx-car/<slot>.bin`
 * under a non-auth-gated Keystore key (`ferryx_car_credentials_v1`) so Android Auto and
 * background voice sessions can authenticate while the phone screen is locked.
 */
object CarCredentialsStore {
    private const val KEYSTORE = "AndroidKeyStore"
    private const val KEY_ALIAS = "ferryx_car_credentials_v1"
    private const val STORE_DIR = "ferryx-car"
    private const val TRANSFORMATION = "AES/GCM/NoPadding"
    private const val GCM_TAG_BITS = 128

    private val ALLOWED_SLOTS = setOf("credentials", "device-tokens")
    private val lock = Any()

    @JvmStatic
    fun load(context: Context, slot: String): ByteArray? {
        val safeSlot = requireSafeSlot(slot)
        synchronized(lock) {
            val file = blobFile(context, safeSlot)
            if (!file.exists()) return null
            val key = keyStore().getKey(KEY_ALIAS, null) as? SecretKey
                ?: throw IllegalStateException("CAR_KEY_MISSING")
            val bytes = file.readBytes()
            val ivLength = bytes.firstOrNull()?.toInt()?.and(0xFF)
                ?: throw IllegalStateException("CAR_BLOB_CORRUPT")
            if (ivLength <= 0 || bytes.size <= 1 + ivLength) {
                throw IllegalStateException("CAR_BLOB_CORRUPT")
            }
            val cipher = Cipher.getInstance(TRANSFORMATION)
            cipher.init(Cipher.DECRYPT_MODE, key, GCMParameterSpec(GCM_TAG_BITS, bytes, 1, ivLength))
            return cipher.doFinal(bytes, 1 + ivLength, bytes.size - 1 - ivLength)
        }
    }

    @JvmStatic
    fun save(context: Context, slot: String, value: ByteArray) {
        try {
            val safeSlot = requireSafeSlot(slot)
            synchronized(lock) {
                val key = keyStore().getKey(KEY_ALIAS, null) as? SecretKey ?: createKey()
                val cipher = Cipher.getInstance(TRANSFORMATION).apply {
                    init(Cipher.ENCRYPT_MODE, key)
                }
                val sealed = cipher.doFinal(value)
                val iv = cipher.iv
                val target = blobFile(context, safeSlot).apply { parentFile?.mkdirs() }
                val staging = File(target.parentFile, "${target.name}.tmp")
                staging.writeBytes(byteArrayOf(iv.size.toByte()) + iv + sealed)
                if (!staging.renameTo(target)) {
                    staging.delete()
                    throw IllegalStateException("CAR_STORE_FAILED")
                }
            }
        } finally {
            value.fill(0)
        }
    }

    @JvmStatic
    fun clear(context: Context, slot: String) {
        val safeSlot = requireSafeSlot(slot)
        synchronized(lock) {
            val target = blobFile(context, safeSlot)
            if (target.exists() && !target.delete()) {
                throw IllegalStateException("CAR_CLEAR_FAILED")
            }
            File(target.parentFile, "${target.name}.tmp").delete()
        }
    }

    private fun requireSafeSlot(slot: String): String {
        val trimmed = slot.trim()
        if (trimmed !in ALLOWED_SLOTS) {
            throw IllegalArgumentException("INVALID_CAR_SLOT")
        }
        return trimmed
    }

    private fun blobFile(context: Context, safeSlot: String): File =
        File(File(context.applicationContext.noBackupFilesDir, STORE_DIR), "$safeSlot.bin")

    private fun keyStore(): KeyStore = KeyStore.getInstance(KEYSTORE).apply { load(null) }

    private fun createKey(): SecretKey {
        val spec = KeyGenParameterSpec.Builder(
            KEY_ALIAS,
            KeyProperties.PURPOSE_ENCRYPT or KeyProperties.PURPOSE_DECRYPT,
        )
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
