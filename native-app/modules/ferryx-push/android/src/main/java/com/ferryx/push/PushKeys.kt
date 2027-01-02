package com.ferryx.push

import android.content.Context
import com.ferryx.mobile.NotificationTapBridge
import com.ferryx.mobile.PushPayloadDecoder
import java.io.File
import java.io.IOException
import java.security.MessageDigest
import java.security.SecureRandom

/** The seal keys that NotificationTapBridge stores, which has no way to remove one. */
internal object PushKeys {
  /** The key of a computer. It counts its alerts from 1 for one that is new to it, so the ledger starts over too. */
  fun ensure(context: Context, grant: String): String {
    val fresh = PushPayloadDecoder.base64UrlEncode(ByteArray(PushPayloadDecoder.KEY_LEN).also(SecureRandom()::nextBytes))
    val key = NotificationTapBridge.ensurePushSealKey(context, grant, fresh)
    if (key != fresh) return key
    try {
      NotificationTapBridge.resetPushSeqLedger(context, grant)
    } catch (error: Exception) {
      // Kept, it would count as known the next time.
      forget(context, grant)
      throw error
    }
    return key
  }

  /** Older installs hold one key for every computer, which would still open alerts of this one. */
  fun forget(context: Context, grant: String) {
    for (name in listOf(PushPayloadDecoder.sealKeyPrefKey(grant), PushPayloadDecoder.MASTER_KEY_PREF)) {
      context.getSharedPreferences(PushPayloadDecoder.SEAL_KEY_PREFS, Context.MODE_PRIVATE).edit().remove(name).apply()
      val digest = MessageDigest.getInstance("SHA-256").digest(name.toByteArray()).joinToString("") { "%02x".format(it) }
      val file = File(context.noBackupFilesDir, "ferryx-push-seal/$digest.bin")
      if (file.exists() && !file.delete()) throw IOException("a seal key could not be removed")
    }
  }
}
