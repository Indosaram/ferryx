package com.ferryx.mail

import android.content.Context
import com.ferryx.mobile.MailNoticeBridge
import com.ferryx.mobile.MailPeriodicWork
import com.ferryx.mobile.MailPolicy
import com.ferryx.mobile.MailSyncWork
import com.ferryx.mobile.PushBridge
import com.ferryx.push.MailPushHandler
import com.ferryx.push.MailSignal
import com.ferryx.push.SealedMailAlert

/** Named in the manifest; ferryx-push makes one for each push, also with no app process running. */
class MailPush : MailPushHandler {
  /** New mail is fetched by a worker, which may outlive FCM's 20 seconds; Rust answers the rest here. */
  override fun onSignal(context: Context, signal: MailSignal) {
    val kind = signal.fields["kind"]
    MailPeriodicWork.recordPriority(context, kind, signal.originalPriority, signal.priority)
    if (MailPolicy.needsWork(kind)) MailSyncWork.enqueue(context, signal.fields) else PushBridge.signal(context, signal.fields)
  }

  override fun onSealed(context: Context, alert: SealedMailAlert) =
    MailNoticeBridge.showSealed(context, alert.key, alert.accountId, alert.category, alert.sender, alert.subject)

  override fun onDeletedMessages(context: Context) = MailSyncWork.enqueue(context, null)

  override fun onNewToken(context: Context, token: String) = PushBridge.newToken(context, token)
}
