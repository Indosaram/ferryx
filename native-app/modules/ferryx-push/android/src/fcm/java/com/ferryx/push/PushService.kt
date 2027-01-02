package com.ferryx.push

import com.google.firebase.messaging.FirebaseMessagingService
import com.google.firebase.messaging.RemoteMessage

/** Runs also while the app is closed. Everything it does is in [PushReceiver], which knows no Firebase. */
class PushService : FirebaseMessagingService() {
  override fun onMessageReceived(message: RemoteMessage) =
    PushReceiver.received(this, MailSignal(message.data, message.originalPriority, message.priority))

  override fun onNewToken(token: String) = PushReceiver.newToken(this, token)

  override fun onDeletedMessages() {
    PushReceiver.mail(this)?.onDeletedMessages(applicationContext)
  }
}
