package com.ferryx.mail

import android.content.Context
import android.media.AudioAttributes
import android.media.Ringtone
import android.media.RingtoneManager
import com.ferryx.mobile.MailAttachmentBridge
import expo.modules.kotlin.exception.CodedException
import expo.modules.kotlin.exception.Exceptions
import expo.modules.kotlin.modules.Module
import expo.modules.kotlin.modules.ModuleDefinition
import java.io.File

/** Attachments for JavaScript; the file is copied, so the caller may delete it afterwards. */
class FerryxMailModule : Module() {
  private var newMailSound: Ringtone? = null

  override fun definition() = ModuleDefinition {
    Name("FerryxMail")

    Function("playNewMailSound") {
      newMailSound?.stop()
      // Null on a phone without a sound for notices.
      newMailSound = RingtoneManager.getRingtone(context(), RingtoneManager.getDefaultUri(RingtoneManager.TYPE_NOTIFICATION))?.apply {
        audioAttributes = AudioAttributes.Builder().setUsage(AudioAttributes.USAGE_NOTIFICATION).build()
        play()
      }
    }

    AsyncFunction("handOff") { path: String, name: String, action: String -> handOff(path, name, action) }

    AsyncFunction("handOffBytes") { bytes: ByteArray, name: String, action: String ->
      val file = File.createTempFile("mail-download", null, context().cacheDir)
      try {
        file.writeBytes(bytes)
        handOff(file.path, name, action)
      } finally {
        file.delete()
      }
    }
  }

  private fun context(): Context = appContext.reactContext ?: throw Exceptions.ReactContextLost()

  private fun handOff(path: String, name: String, action: String): Boolean =
    try {
      when (action) {
        "open" -> MailAttachmentBridge.open(context(), path, name)
        "save" -> MailAttachmentBridge.save(context(), path, name)
        else -> MailAttachmentBridge.share(context(), path, name)
      }
    } catch (error: Exception) {
      // The bridge's own refusals are codes; anything else is a failed copy.
      val code = error.message?.takeIf { it.startsWith("ATTACHMENT_") } ?: "ATTACHMENT_FAILED"
      throw CodedException(code, error.message ?: code, error)
    }
}
