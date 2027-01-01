package com.ferryx.mobile

import android.content.ContextWrapper
import android.security.keystore.KeyGenParameterSpec
import com.ferryx.mobile.auto.CarCredentialsStore
import java.io.File
import java.io.InputStream
import java.io.OutputStream
import java.security.Key
import java.security.KeyStoreSpi
import java.security.Provider
import java.security.ProviderException
import java.security.SecureRandom
import java.security.Security
import java.security.UnrecoverableKeyException
import java.security.cert.Certificate
import java.security.spec.AlgorithmParameterSpec
import java.util.Collections
import java.util.Date
import javax.crypto.KeyGeneratorSpi
import javax.crypto.SecretKey
import javax.crypto.spec.SecretKeySpec
import org.junit.After
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNotEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertSame
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Before
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder

/** What the phone's keystore holds. A test JVM has none. */
private val keys = HashMap<String, Key>()
private var locked = false
/** The connection to the keystore is lost for this many requests. */
private var lost = 0
private fun isLost() = lost > 0 && lost-- > 0

class FakeKeyStore : KeyStoreSpi() {
  override fun engineLoad(stream: InputStream?, password: CharArray?) = Unit
  /** Android answers false to any error here, and up to Android 11 null to a lost connection below. */
  override fun engineContainsAlias(alias: String) = !locked && !isLost() && alias in keys
  override fun engineGetKey(alias: String, password: CharArray?): Key? =
    if (locked) throw UnrecoverableKeyException("locked") else if (isLost()) null else keys[alias]
  override fun engineAliases() = Collections.enumeration(keys.keys)
  override fun engineSize() = keys.size
  override fun engineIsKeyEntry(alias: String) = alias in keys
  override fun engineIsCertificateEntry(alias: String) = false
  override fun engineGetCertificate(alias: String): Certificate? = null
  override fun engineGetCertificateChain(alias: String): Array<Certificate>? = null
  override fun engineGetCertificateAlias(certificate: Certificate): String? = null
  override fun engineGetCreationDate(alias: String): Date? = null
  override fun engineSetKeyEntry(alias: String, key: Key, password: CharArray?, chain: Array<out Certificate>?) = Unit
  override fun engineSetKeyEntry(alias: String, key: ByteArray, chain: Array<out Certificate>?) = Unit
  override fun engineSetCertificateEntry(alias: String, certificate: Certificate) = Unit
  override fun engineDeleteEntry(alias: String) {
    keys.remove(alias)
  }
  override fun engineStore(stream: OutputStream?, password: CharArray?) = Unit
}

class FakeKeyGenerator : KeyGeneratorSpi() {
  private lateinit var alias: String
  override fun engineInit(random: SecureRandom?) = Unit
  override fun engineInit(size: Int, random: SecureRandom?) = Unit
  override fun engineInit(spec: AlgorithmParameterSpec, random: SecureRandom?) {
    alias = (spec as KeyGenParameterSpec).keystoreAlias
  }
  override fun engineGenerateKey(): SecretKey {
    if (locked || isLost()) throw ProviderException("no keystore")
    return SecretKeySpec(ByteArray(32).also(SecureRandom()::nextBytes), "AES").also { keys[alias] = it }
  }
}

/** The message of a damaged key is what `attach_bridge.rs` matches: only such a key may be replaced. */
class AttachKeyTest {
  @get:Rule val folder = TemporaryFolder()
  private val provider = object : Provider("AndroidKeyStore", 1.0, "") {
    init {
      put("KeyStore.AndroidKeyStore", FakeKeyStore::class.java.name)
      put("KeyGenerator.AES", FakeKeyGenerator::class.java.name)
    }
  }
  private val context by lazy {
    object : ContextWrapper(null) {
      override fun getNoBackupFilesDir(): File = folder.root
      override fun getApplicationContext() = this
    }
  }
  private val blob by lazy { File(folder.root, "ferryx-attach/identity.bin") }

  @Before
  fun sealKey() {
    Security.addProvider(provider)
    locked = false
    lost = 0
    keys.clear()
    keys["ferryx_attach_identity_v1"] = SecretKeySpec(ByteArray(32) { 7 }, "AES")
    NotificationTapBridge.storeDeviceKey(context, "identity".toByteArray())
  }

  @After
  fun removeKeyStore() = Security.removeProvider(provider.name)

  private fun failure() = assertThrows(Exception::class.java) { NotificationTapBridge.loadDeviceKey(context) }.message

  @Test
  fun readsWhatItStoredAndLeavesNoOtherFile() {
    assertArrayEquals("identity".toByteArray(), NotificationTapBridge.loadDeviceKey(context))
    assertEquals(listOf("identity.bin"), blob.parentFile!!.list()!!.toList())
    blob.delete()
    assertNull(NotificationTapBridge.loadDeviceKey(context))
  }

  @Test
  fun aBlobThatCanNeverBeOpenedIsDamaged() {
    val whole = blob.readBytes()
    val changed = whole.copyOf().also { it[it.size - 1] = (it[it.size - 1].toInt() xor 1).toByte() }
    for (bytes in listOf(ByteArray(0), byteArrayOf(99), whole.copyOf(14), ByteArray(whole.size), changed)) {
      blob.writeBytes(bytes)
      assertEquals("ATTACH_KEY_DAMAGED", failure())
    }
    NotificationTapBridge.storeDeviceKey(context, "new".toByteArray())
    assertArrayEquals("new".toByteArray(), NotificationTapBridge.loadDeviceKey(context))
  }

  @Test
  fun aBlobWithoutItsKeystoreKeyIsDamaged() {
    keys.clear()
    assertEquals("ATTACH_KEY_DAMAGED", failure())
    assertEquals(emptySet<String>(), keys.keys)
  }

  @Test
  fun aKeystoreThatDoesNotAnswerIsNot() {
    locked = true
    assertEquals("locked", failure())
    locked = false
    assertArrayEquals("identity".toByteArray(), NotificationTapBridge.loadDeviceKey(context))
  }

  /** Whenever the connection comes back, the answer is the key or "try again", and storing keeps the key too. */
  @Test
  fun aLostConnectionIsNotAMissingKey() {
    val key = keys["ferryx_attach_identity_v1"]
    for (requests in 1..6) {
      lost = requests
      runCatching { NotificationTapBridge.loadDeviceKey(context) }
        .onSuccess { assertArrayEquals("identity".toByteArray(), it) }
        .onFailure { assertNotEquals("ATTACH_KEY_DAMAGED", it.message) }
      lost = requests
      runCatching { NotificationTapBridge.storeDeviceKey(context, "identity".toByteArray()) }
      lost = 0
      assertSame(key, keys["ferryx_attach_identity_v1"])
      assertArrayEquals("identity".toByteArray(), NotificationTapBridge.loadDeviceKey(context))
    }
  }

  @Test
  fun aDamagedBlobIsKeptAside() {
    blob.writeBytes(byteArrayOf(99))
    NotificationTapBridge.keepDamagedDeviceKey(context)
    NotificationTapBridge.keepDamagedDeviceKey(context)
    assertNull(NotificationTapBridge.loadDeviceKey(context))
    assertArrayEquals(byteArrayOf(99), File(blob.path + ".damaged").readBytes())
  }

  /** This key wraps every mail secret: taken for missing, or made anew, it loses them. */
  @Test
  fun theMailKeyIsNotMissingWhileTheKeystoreDoesNotAnswer() {
    val wrapKey = MailKeystoreBridge::class.java.getDeclaredMethod("wrapKey").apply { isAccessible = true }
    fun read() = runCatching { wrapKey.invoke(MailKeystoreBridge) }
    assertNull(read().getOrThrow())
    val key = SecretKeySpec(ByteArray(32) { 9 }, "AES")
    keys["ferryx_mail_wrap_v1"] = key
    locked = true
    assertTrue(read().isFailure)
    locked = false
    for (requests in 1..6) {
      lost = requests
      read().onSuccess { assertSame(key, it) }
    }
    lost = 0
    assertSame(key, read().getOrThrow())
  }

  @Test
  fun theCarKeyIsNotReplacedWhileTheKeystoreDoesNotAnswer() {
    CarCredentialsStore.save(context, "credentials", "account".toByteArray())
    for (requests in 1..6) {
      lost = requests
      runCatching { CarCredentialsStore.save(context, "device-tokens", "tokens".toByteArray()) }
      lost = 0
      assertArrayEquals("account".toByteArray(), CarCredentialsStore.load(context, "credentials"))
    }
  }
}
