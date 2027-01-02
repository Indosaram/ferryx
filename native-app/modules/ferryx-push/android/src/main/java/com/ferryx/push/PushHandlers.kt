package com.ferryx.push

import android.content.Context
import androidx.core.app.NotificationCompat

/**
 * What another module adds to the alerts of this one. FCM may start the process without an
 * activity and without JavaScript, so a handler is named in the manifest of the module that
 * implements it and made on the first push:
 *
 *     <application>
 *       <meta-data android:name="com.ferryx.push.MAIL_HANDLER" android:value="com.ferryx.mail.MailPush"/>
 *     </application>
 *
 * The class needs a public constructor without arguments, and its module depends on
 * `project(':ferryx-push')`. Every call comes on FCM's worker thread and has to return within its 20
 * seconds. An app without a handler shows the generic text.
 */
interface MailPushHandler {
  /** A relay signal, which has a `kind` (crates/ferryx-push/fixtures) and never the text of a mail. */
  fun onSignal(context: Context, signal: MailSignal)

  /** A new-mail alert of a watching computer, unsealed and not a replay. */
  fun onSealed(context: Context, alert: SealedMailAlert)

  /** FCM dropped pending messages, so any account may have changed. */
  fun onDeletedMessages(context: Context)

  /** FCM gave this install another token. */
  fun onNewToken(context: Context, token: String)
}

/** `priority` below `originalPriority`: Android throttles this app. */
data class MailSignal(val fields: Map<String, String>, val originalPriority: Int, val priority: Int)

/** `key` names the message in the ledger of announced mail; `accountId` is this phone's id. */
data class SealedMailAlert(
  val key: String,
  val accountId: String,
  val category: String,
  val sender: String,
  val subject: String,
)

/** Android Auto, named in the manifest as `com.ferryx.push.CAR_HANDLER`. */
interface CarPushHandler {
  /**
   * Makes an alert of the supervisor or about a decision a conversation the car reads aloud and
   * answers. The builder already has the text, channel and tap of the alert on the phone.
   */
  fun asConversation(context: Context, alert: ConversationAlert, notification: NotificationCompat.Builder)
}

/** `tag` and `notificationId` name the posted notification; a field the computer did not send is empty. */
data class ConversationAlert(
  val tag: String,
  val notificationId: Int,
  val title: String,
  val body: String,
  val link: String,
  val sessionRef: String,
  val promptId: String,
  val threadId: String,
)
