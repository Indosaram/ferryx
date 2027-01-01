package com.ferryx.mobile

import android.content.ContextWrapper
import java.io.File
import java.io.InputStream
import java.io.OutputStream
import java.security.Key
import java.security.KeyStoreSpi
import java.security.Provider
import java.security.Security
import java.security.UnrecoverableKeyException
import java.security.cert.Certificate
import java.util.Collections
import java.util.Date
import javax.crypto.spec.SecretKeySpec
import org.junit.After
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertThrows
import org.junit.Before
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder

/** What the phone's keystore holds. A test JVM has none. */
private val keys = HashMap<String, Key>()
private var locked = false

class FakeKeyStore : KeyStoreSpi() {
  override fun engineLoad(stream: InputStream?, password: CharArray?) = Unit
  override fun engineContainsAlias(alias: String) = alias in keys
  override fun engineGetKey(alias: String, password: CharArray?): Key? =
    if (locked) throw UnrecoverableKeyException("locked") else keys[alias]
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
  override fun engineDeleteEntry(alias: String) = Unit
  override fun engineStore(stream: OutputStream?, password: CharArray?) = Unit
}

/** The message of a damaged key is what `attach_bridge.rs` matches: only such a key may be replaced. */
class AttachKeyTest {
  @get:Rule val folder = TemporaryFolder()
  private val provider = object : Provider("TestKeyStore", 1.0, "") {
    init { put("KeyStore.AndroidKeyStore", FakeKeyStore::class.java.name) }
  }
  private val context by lazy {
    object : ContextWrapper(null) {
      override fun getNoBackupFilesDir(): File = folder.root
    }
  }
  private val blob by lazy { File(folder.root, "ferryx-attach/identity.bin") }

  @Before
  fun sealKey() {
    Security.addProvider(provider)
    locked = false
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
  }

  @Test
  fun aKeystoreThatDoesNotAnswerIsNot() {
    locked = true
    assertEquals("locked", failure())
  }
}
