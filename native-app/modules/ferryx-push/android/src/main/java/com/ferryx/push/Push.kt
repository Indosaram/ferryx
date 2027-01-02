package com.ferryx.push

import com.ferryx.mobile.PushPayloadDecoder
import com.ferryx.mobile.PushPayloadDecoder.DecodeResult
import java.io.File
import java.util.Locale
import org.json.JSONException
import org.json.JSONObject

/** What an incoming push turns out to be. Nothing here touches Android, so the JVM tests it. */
internal sealed class Push {
  data class Alert(
    val tag: String,
    val title: String,
    val body: String,
    val link: String,
    /** Names the computer, for the tap. */
    val grant: String,
    val loudness: Loudness,
    val conversation: ConversationAlert?,
  ) : Push()

  data class Mail(val tag: String, val alert: SealedMailAlert) : Push()

  /** Another device answered: the alert goes away. */
  data class Withdraw(val tag: String) : Push()

  /** Could not be opened or verified. It has no tag: a forged one must not replace the alert it names. */
  data object Generic : Push()

  /** Nothing to show, such as a withdrawal that is not genuine. */
  data object Nothing : Push()

  enum class Loudness { PASSIVE, ACTIVE, URGENT }

  companion object {
    const val NOTIFICATION_ID = 4100
    const val NO_TAG = "ferryx-default"

    /** Opens the sealed envelope of a push. [key] is asked for the seal key of a computer's grant. */
    fun open(envelopeJson: String?, ledgerFile: File, key: (String) -> ByteArray?): Push {
      val envelope = envelopeJson?.let(::envelope) ?: return Generic
      val tag = envelope.structuralKey.ifBlank { NO_TAG }
      val refused = if (envelope.kind == "clear") Nothing else Generic
      val sealKey = key(envelope.grant) ?: return refused
      val opened = try {
        PushPayloadDecoder.SeqLedger.withLock {
          val ledger = PushPayloadDecoder.SeqLedger.load(ledgerFile)
          // Shown only after the ledger with it is stored, so that it cannot be shown again.
          PushPayloadDecoder.unsealWithLedger(sealKey, envelope, ledger)
            .also { if (it !is DecodeResult.Failure) ledger.saveAtomically(ledgerFile) }
        }
      } catch (_: Exception) {
        return refused
      } finally {
        sealKey.fill(0)
      }
      return when (opened) {
        is DecodeResult.Failure -> refused
        is DecodeResult.Clear -> if (opened.structuralKey.isBlank()) Nothing else Withdraw(opened.structuralKey)
        is DecodeResult.Alert -> try {
          read(tag, envelope, JSONObject(opened.plaintextJson))
        } catch (_: JSONException) {
          refused
        }
      }
    }

    private fun envelope(json: String): PushPayloadDecoder.SealedEnvelope? = try {
      JSONObject(json).run {
        PushPayloadDecoder.SealedEnvelope(
          v = getInt("v"), grant = getString("grant"), id = getString("id"), kind = getString("kind"), seq = getLong("seq"),
          structuralKey = getString("structural_key"), nonce = getString("nonce"), ct = getString("ct"),
        )
      }
    } catch (_: JSONException) {
      null
    }

    private fun read(tag: String, envelope: PushPayloadDecoder.SealedEnvelope, payload: JSONObject): Push {
      // optString makes the text "null" of a null.
      fun text(vararg names: String) = names.firstNotNullOfOrNull { name -> if (payload.isNull(name)) null else payload.optString(name).trim().ifEmpty { null } }
      val title = text("title") ?: "Ferryx"
      text("mail_key")?.let { key ->
        return Mail(tag, SealedMailAlert(key, text("account").orEmpty(), text("category").orEmpty(), title, text("body").orEmpty()))
      }
      val body = text("body") ?: "Open Ferryx to view details."
      val link = PushPayloadDecoder.resolveDeepLink(text("url"), text("action_url"))
      val loudness = when (text("loudness")?.lowercase(Locale.ROOT)) {
        "passive" -> Loudness.PASSIVE
        "timesensitive", "time-sensitive" -> Loudness.URGENT
        else -> Loudness.ACTIVE
      }
      val conversation = ConversationAlert(
        tag, NOTIFICATION_ID, title, body, link, text("session_ref", "agent_id").orEmpty(), text("prompt_id", "promptId").orEmpty(),
        text("thread_id", "threadId").orEmpty(),
      ).takeIf { isConversation(link, envelope.kind, text("state"), text("type")) }
      return Alert(tag, title, body, link, envelope.grant, loudness, conversation)
    }

    /** The supervisor wrote or asks for a decision, which a car can read aloud and answer. */
    private fun isConversation(link: String, vararg names: String?): Boolean =
      CONVERSATION_LINKS.any(link::startsWith) || names.any { it?.trim()?.lowercase(Locale.ROOT) in CONVERSATIONS }

    private val CONVERSATION_LINKS = listOf("/?panel=decision", "/?panel=chat", "/#/supervisor")
    private val CONVERSATIONS = setOf(
      "decision", "waiting_decision", "approval", "permission", "supervisor", "chat", "supervisor_chat", "supervisor_decision", "supervisorchat",
      "supervisordecision",
    )
  }
}
