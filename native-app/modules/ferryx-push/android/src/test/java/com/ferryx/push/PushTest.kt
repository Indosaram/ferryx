package com.ferryx.push

import com.ferryx.mobile.PushPayloadDecoder
import java.io.File
import javax.crypto.Cipher
import javax.crypto.spec.GCMParameterSpec
import javax.crypto.spec.SecretKeySpec
import org.json.JSONObject
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Rule
import org.junit.Test
import org.junit.rules.TemporaryFolder

private const val GRANT = "dev-grant-01"
private const val TAG = "decision:sess-abc:tool_approval"

class PushTest {
  @get:Rule val folder = TemporaryFolder()
  private val ledger by lazy { File(folder.root, "push/ledger") }

  /** Written by Rust, which seals the alerts (contracts/notification-wire-vectors.json). */
  private val vectors = JSONObject(repositoryFile("contracts/notification-wire-vectors.json").readText()).getJSONObject("sealedPush")
  private val key = PushPayloadDecoder.base64UrlDecode(vectors.getString("masterKeyB64url"))
  private fun vector(name: String) = vectors.getJSONObject(name).getJSONObject("apns").getJSONObject("envelope")
  private fun open(envelope: JSONObject?) = Push.open(envelope?.toString(), ledger) { grant -> key.copyOf().takeIf { grant == GRANT } }

  @Test fun `an alert that Rust sealed opens with its words, its link and its loudness`() {
    val plaintext = JSONObject(vectors.getJSONObject("alert").getString("plaintext"))
    val alert = open(vector("alert")) as Push.Alert
    assertEquals(plaintext.getString("title"), alert.title)
    assertEquals(plaintext.getString("body"), alert.body)
    assertEquals(vectors.getJSONObject("alert").getString("expectedUrl"), alert.link)
    assertEquals(Push.Loudness.URGENT, alert.loudness)
    assertEquals(listOf(TAG, GRANT), listOf(alert.tag, alert.grant))
    assertEquals(alert.body, alert.conversation?.body)
  }

  @Test fun `a replayed alert shows nothing of itself, also after a restart`() {
    assertTrue(open(vector("alert")) is Push.Alert)
    assertEquals(Push.Generic(TAG), open(vector("alert")))
  }

  @Test fun `a changed envelope, another key and no envelope show nothing of it`() {
    for ((field, value) in listOf("seq" to 44, "kind" to "finished", "structural_key" to "x", "id" to "other", "ct" to vector("clear").getString("ct"))) {
      val changed = JSONObject(vector("alert").toString()).put(field, value)
      assertTrue(field, open(changed) is Push.Generic)
    }
    assertTrue(open(JSONObject(vector("alert").toString()).put("grant", "stranger")) is Push.Generic)
    assertTrue(open(null) is Push.Generic)
    assertTrue(Push.open("{not json", ledger) { key } is Push.Generic)
    // None of them may use up the number of the genuine one.
    assertTrue(open(vector("alert")) is Push.Alert)
  }

  @Test fun `an alert is not shown when the ledger cannot be stored`() {
    File(folder.root, "push").writeText("in the way")
    assertEquals(Push.Generic(TAG), open(vector("alert")))
  }

  @Test fun `only a genuine and new withdrawal takes an alert away`() {
    assertEquals(Push.Nothing, open(JSONObject(vector("clear").toString()).put("structural_key", "other")))
    assertEquals(Push.Withdraw(TAG), open(vector("clear")))
    assertEquals(Push.Nothing, open(vector("clear")))
  }

  @Test fun `mail goes to the mail feature with its key`() {
    val mail = open(seal(1, """{"title":"Ann","body":"Lunch?","mail_key":"m1","account":"a1","category":"primary"}""")) as Push.Mail
    assertEquals(SealedMailAlert("m1", "a1", "primary", "Ann", "Lunch?"), mail.alert)
  }

  @Test fun `missing words are replaced and a null is not a word`() {
    val alert = open(seal(1, """{"title":null,"body":"  ","loudness":"passive","url":null,"action_url":"/?panel=session"}""", kind = "finished")) as Push.Alert
    assertEquals(listOf("Ferryx", "Open Ferryx to view details.", "/?panel=session"), listOf(alert.title, alert.body, alert.link))
    assertEquals(Push.Loudness.PASSIVE, alert.loudness)
    assertNull(alert.conversation)
  }

  @Test fun `words that are no JSON show nothing of themselves`() {
    val shown = open(seal(1, "secret"))
    assertTrue(shown is Push.Generic)
    assertFalse(shown.toString().contains("secret"))
  }

  @Test fun `what the supervisor says is a conversation`() {
    val chat = open(seal(1, """{"title":"Supervisor","url":"/?panel=chat&thread=t1","thread_id":"t1"}""", kind = "finished")) as Push.Alert
    assertEquals("t1", chat.conversation?.threadId)
    assertEquals("s", (open(seal(2, """{"type":"SupervisorChat","agent_id":"s"}""", kind = "x")) as Push.Alert).conversation?.sessionRef)
    assertNull((open(seal(3, """{"url":"/?panel=session"}""", kind = "error")) as Push.Alert).conversation)
  }

  private fun seal(seq: Long, plaintext: String, kind: String = "decision"): JSONObject {
    val nonce = ByteArray(12) { seq.toByte() }
    val cipher = Cipher.getInstance("AES/GCM/NoPadding")
    cipher.init(Cipher.ENCRYPT_MODE, SecretKeySpec(PushPayloadDecoder.derivePushKey(key), "AES"), GCMParameterSpec(128, nonce))
    cipher.updateAAD(PushPayloadDecoder.canonicalAad(1, GRANT, "id-$seq", kind, seq, TAG))
    return JSONObject(
      mapOf(
        "v" to 1, "grant" to GRANT, "id" to "id-$seq", "kind" to kind, "seq" to seq, "structural_key" to TAG,
        "nonce" to PushPayloadDecoder.base64UrlEncode(nonce), "ct" to PushPayloadDecoder.base64UrlEncode(cipher.doFinal(plaintext.toByteArray())),
      ),
    )
  }

  private fun repositoryFile(path: String): File =
    generateSequence(File("").absoluteFile) { it.parentFile }.map { File(it, path) }.first(File::exists)
}
