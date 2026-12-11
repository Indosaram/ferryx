package com.ferryx.mobile

import android.content.Context
import android.os.Build
import android.os.Looper
import android.security.keystore.KeyGenParameterSpec
import android.security.keystore.KeyPermanentlyInvalidatedException
import android.security.keystore.KeyProperties
import androidx.biometric.BiometricManager
import androidx.biometric.BiometricManager.Authenticators.BIOMETRIC_STRONG
import androidx.biometric.BiometricPrompt
import androidx.core.content.ContextCompat
import androidx.fragment.app.FragmentActivity
import java.io.File
import java.lang.ref.WeakReference
import java.security.KeyStore
import java.util.concurrent.CountDownLatch
import javax.crypto.Cipher
import javax.crypto.KeyGenerator
import javax.crypto.SecretKey
import javax.crypto.spec.GCMParameterSpec
import org.json.JSONArray

/** A typed refusal; the message is the code the Rust side maps (`biometric/android.rs`). */
class BiometricBridgeException(code: String) : Exception(code)

/**
 * The Android half of the biometric secret store, called over JNI from
 * `mobile/src-tauri/src/biometric/android.rs`. Each secret is an AES-256-GCM blob in no-backup
 * app storage; its Keystore key needs BIOMETRIC_STRONG authentication for every use, so a read
 * always shows a fresh BiometricPrompt. Calls block their (native worker) thread until the prompt
 * on the main thread settles. Plaintext is returned once to Rust, which seals it immediately.
 */
object BiometricSecretBridge {
  private const val KEYSTORE = "AndroidKeyStore"
  private const val KEY_PREFIX = "ferryx.secret."
  private const val STORE_DIR = "ferryx-secrets"
  private const val TRANSFORMATION = "AES/GCM/NoPadding"
  private val NAME = Regex("^[A-Za-z0-9_.-]{1,200}$")

  @Volatile private var activity: WeakReference<FragmentActivity>? = null

  /** Called from MainActivity.onCreate: BiometricPrompt needs the live FragmentActivity. */
  @JvmStatic
  fun attach(host: FragmentActivity) {
    activity = WeakReference(host)
  }

  @JvmStatic
  fun listNames(context: Context): String {
    val names = storeDir(context).listFiles().orEmpty()
      .map { it.name }
      .filter { it.endsWith(".bin") }
      .map { it.removeSuffix(".bin") }
      .filter { NAME.matches(it) }
      .sorted()
    return JSONArray(names).toString()
  }

  @JvmStatic
  fun save(context: Context, name: String, value: ByteArray) {
    try {
      checkName(name)
      requireBiometry(context)
      val cipher = Cipher.getInstance(TRANSFORMATION).apply { init(Cipher.ENCRYPT_MODE, createKey(name)) }
      val unlocked = authenticate(cipher, "Save $name on this device", "Only your biometrics can unlock it")
      val sealed = unlocked.doFinal(value)
      val iv = unlocked.iv
      writeAtomically(blob(context, name), byteArrayOf(iv.size.toByte()) + iv + sealed)
    } finally {
      value.fill(0)
    }
  }

  @JvmStatic
  fun delete(context: Context, name: String) {
    checkName(name)
    val file = blob(context, name)
    if (!file.exists()) throw BiometricBridgeException("SECRET_NOT_FOUND")
    file.delete()
    keyStore().deleteEntry(KEY_PREFIX + name)
  }

  @JvmStatic
  fun readForSealing(context: Context, name: String, reason: String): ByteArray {
    checkName(name)
    requireBiometry(context)
    val file = blob(context, name)
    val key = keyStore().getKey(KEY_PREFIX + name, null) as? SecretKey
    if (!file.exists() || key == null) throw BiometricBridgeException("SECRET_NOT_FOUND")
    val bytes = file.readBytes()
    val ivLength = bytes.firstOrNull()?.toInt() ?: throw BiometricBridgeException("SECRET_STORE_FAILED")
    if (ivLength <= 0 || bytes.size <= 1 + ivLength) throw BiometricBridgeException("SECRET_STORE_FAILED")
    val cipher = Cipher.getInstance(TRANSFORMATION)
    try {
      cipher.init(Cipher.DECRYPT_MODE, key, GCMParameterSpec(128, bytes, 1, ivLength))
    } catch (invalidated: KeyPermanentlyInvalidatedException) {
      // Enrolled biometrics changed: the key is gone for good, so is the secret.
      throw BiometricBridgeException("SECRET_NOT_FOUND")
    }
    val unlocked = authenticate(cipher, reason, null)
    return unlocked.doFinal(bytes, 1 + ivLength, bytes.size - 1 - ivLength)
  }

  private fun checkName(name: String) {
    if (!NAME.matches(name)) throw BiometricBridgeException("INVALID_SECRET_NAME")
  }

  private fun storeDir(context: Context) = File(context.noBackupFilesDir, STORE_DIR).apply { mkdirs() }

  private fun blob(context: Context, name: String) = File(storeDir(context), "$name.bin")

  private fun keyStore(): KeyStore = KeyStore.getInstance(KEYSTORE).apply { load(null) }

  private fun requireBiometry(context: Context) {
    if (BiometricManager.from(context).canAuthenticate(BIOMETRIC_STRONG) != BiometricManager.BIOMETRIC_SUCCESS) {
      throw BiometricBridgeException("BIOMETRIC_UNAVAILABLE")
    }
  }

  private fun createKey(name: String): SecretKey {
    val spec = KeyGenParameterSpec.Builder(KEY_PREFIX + name, KeyProperties.PURPOSE_ENCRYPT or KeyProperties.PURPOSE_DECRYPT)
      .setBlockModes(KeyProperties.BLOCK_MODE_GCM)
      .setEncryptionPaddings(KeyProperties.ENCRYPTION_PADDING_NONE)
      .setKeySize(256)
      .setUserAuthenticationRequired(true)
      .setInvalidatedByBiometricEnrollment(true)
    if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
      spec.setUserAuthenticationParameters(0, KeyProperties.AUTH_BIOMETRIC_STRONG)
    } else {
      @Suppress("DEPRECATION")
      spec.setUserAuthenticationValidityDurationSeconds(-1)
    }
    return KeyGenerator.getInstance(KeyProperties.KEY_ALGORITHM_AES, KEYSTORE).run {
      init(spec.build())
      generateKey()
    }
  }

  private fun writeAtomically(target: File, bytes: ByteArray) {
    val staging = File(target.parentFile, "${target.name}.tmp")
    staging.writeBytes(bytes)
    if (!staging.renameTo(target)) {
      staging.delete()
      throw BiometricBridgeException("SECRET_STORE_FAILED")
    }
  }

  /** Shows a BiometricPrompt bound to `cipher` on the main thread and waits for it. */
  private fun authenticate(cipher: Cipher, title: String, subtitle: String?): Cipher {
    val host = activity?.get() ?: throw BiometricBridgeException("BIOMETRIC_UNAVAILABLE")
    if (Looper.myLooper() == Looper.getMainLooper()) throw BiometricBridgeException("BIOMETRIC_UNAVAILABLE")
    val done = CountDownLatch(1)
    var unlocked: Cipher? = null
    var failure = "SECRET_STORE_FAILED"
    val mainExecutor = ContextCompat.getMainExecutor(host)
    mainExecutor.execute {
      val callback = object : BiometricPrompt.AuthenticationCallback() {
        override fun onAuthenticationSucceeded(result: BiometricPrompt.AuthenticationResult) {
          unlocked = result.cryptoObject?.cipher
          done.countDown()
        }

        override fun onAuthenticationError(errorCode: Int, errString: CharSequence) {
          failure = when (errorCode) {
            BiometricPrompt.ERROR_USER_CANCELED, BiometricPrompt.ERROR_NEGATIVE_BUTTON, BiometricPrompt.ERROR_CANCELED -> "USER_CANCELLED"
            BiometricPrompt.ERROR_LOCKOUT, BiometricPrompt.ERROR_LOCKOUT_PERMANENT -> "BIOMETRY_LOCKED"
            BiometricPrompt.ERROR_NO_BIOMETRICS, BiometricPrompt.ERROR_HW_NOT_PRESENT, BiometricPrompt.ERROR_HW_UNAVAILABLE -> "BIOMETRIC_UNAVAILABLE"
            else -> "SECRET_STORE_FAILED"
          }
          done.countDown()
        }
      }
      val info = BiometricPrompt.PromptInfo.Builder()
        .setTitle(title)
        .apply { subtitle?.let { setSubtitle(it) } }
        .setAllowedAuthenticators(BIOMETRIC_STRONG)
        .setNegativeButtonText("Cancel")
        .setConfirmationRequired(true)
        .build()
      BiometricPrompt(host, mainExecutor, callback).authenticate(info, BiometricPrompt.CryptoObject(cipher))
    }
    done.await()
    return unlocked ?: throw BiometricBridgeException(failure)
  }
}
