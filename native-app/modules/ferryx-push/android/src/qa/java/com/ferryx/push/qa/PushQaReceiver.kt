package com.ferryx.push.qa

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import com.ferryx.mobile.NotificationTapBridge
import com.ferryx.push.MailSignal
import com.ferryx.push.PushReceiver

/** Hands a push to the app as FCM would, and stores the seal key of the shared vectors (qa/send.sh). */
class PushQaReceiver : BroadcastReceiver() {
  override fun onReceive(context: Context, intent: Intent) {
    val extras = intent.extras ?: return
    intent.getStringExtra("sealKey")?.let { key ->
      NotificationTapBridge.ensurePushSealKey(context, checkNotNull(intent.getStringExtra("grant")), key)
      return
    }
    val fields = extras.keySet().associateWith { checkNotNull(extras.getString(it)) }
    PushReceiver.received(context, MailSignal(fields, 1, 1))
  }
}
