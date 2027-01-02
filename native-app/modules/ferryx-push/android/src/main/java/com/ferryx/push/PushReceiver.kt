package com.ferryx.push

import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.os.Build
import android.util.Log
import androidx.core.app.NotificationCompat
import com.ferryx.mobile.NotificationTapBridge
import com.ferryx.mobile.PushPayloadDecoder
import java.io.File

/** Shows what a push says. Works in a process without an activity and without JavaScript. */
internal object PushReceiver {
  private const val TAG = "ferryx-push"
  private const val ATTENTION_TAG = "ferryx-mail-attention"
  private const val GENERIC_TITLE = "Ferryx"
  private const val GENERIC_BODY = "You have a new update. Open Ferryx to view."
  /** The signals that say new mail came; the others keep the connection to the mail relay alive. */
  private val ARRIVALS = setOf("gmail-changed", "outlook-arrived", "watched-arrived")

  /** Told of another token while the app runs. */
  @Volatile var onToken: (() -> Unit)? = null

  fun received(context: Context, signal: MailSignal) {
    val kind = signal.fields["kind"]
    // A computer seals its alerts and names no kind; the relay names the kind, also of one it passes on.
    if (kind == null || kind == "sealed-envelope") sealed(context, signal.fields["envelope"])
    if (kind == null) return
    if (kind == "attention-notice") {
      post(context, ATTENTION_TAG, signal.fields["title"] ?: GENERIC_TITLE, signal.fields["body"]?.ifBlank { null } ?: GENERIC_BODY, NotificationTapBridge.ATTENTION_LINK)
    }
    val mail = mail(context)
    if (mail != null) mail.onSignal(context.applicationContext, signal)
    else if (kind in ARRIVALS) post(context, kind, GENERIC_TITLE, GENERIC_BODY)
  }

  fun newToken(context: Context, token: String) {
    onToken?.invoke()
    try {
      mail(context)?.onNewToken(context.applicationContext, token)
    } catch (error: Exception) {
      // It would end the process, before the computers hear of the token. Mail asks for it at its next start.
      Log.e(TAG, "mail did not take the new token", error)
    }
  }

  private fun sealed(context: Context, envelope: String?) {
    val ledger = File(context.filesDir, PushPayloadDecoder.SEQ_LEDGER_RELATIVE_PATH)
    when (val push = Push.open(envelope, ledger) { grant -> sealKey(context, grant) }) {
      is Push.Alert -> post(context, push.tag, push.title, push.body, push.link, push.grant, push.loudness, push.conversation)
      is Push.Mail -> mail(context)?.onSealed(context.applicationContext, push.alert) ?: post(context, push.tag, GENERIC_TITLE, GENERIC_BODY)
      Push.Generic -> post(context, Push.NO_TAG, GENERIC_TITLE, GENERIC_BODY)
      is Push.Withdraw -> manager(context).cancel(push.tag, Push.NOTIFICATION_ID)
      Push.Nothing -> Unit
    }
  }

  private fun sealKey(context: Context, grant: String): ByteArray? = try {
    NotificationTapBridge.loadPushSealKey(context, grant)
  } catch (error: Exception) {
    // The keystore can refuse; the alert is then shown without its text.
    Log.w(TAG, "the seal key could not be read", error)
    null
  }

  fun mail(context: Context): MailPushHandler? = handler(context, "com.ferryx.push.MAIL_HANDLER")

  private fun car(context: Context): CarPushHandler? = handler(context, "com.ferryx.push.CAR_HANDLER")

  /** Made for each push: a handler keeps nothing between two. */
  private inline fun <reified T> handler(context: Context, name: String): T? {
    val application = context.packageManager.getApplicationInfo(context.packageName, PackageManager.GET_META_DATA)
    val className = application.metaData?.getString(name) ?: return null
    return Class.forName(className).getDeclaredConstructor().newInstance() as T
  }

  private fun post(
    context: Context,
    tag: String,
    title: String,
    body: String,
    link: String = "",
    grant: String = "",
    loudness: Push.Loudness = Push.Loudness.ACTIVE,
    conversation: ConversationAlert? = null,
  ) {
    val manager = manager(context)
    createChannels(manager)
    val notification = NotificationCompat.Builder(context, channelOf(loudness))
      .setSmallIcon(R.drawable.ferryx_push_icon)
      .setContentTitle(title)
      .setContentText(body)
      .setStyle(NotificationCompat.BigTextStyle().bigText(body))
      .setAutoCancel(true)
      .setContentIntent(opening(context, tag, link, grant))
      .setPriority(
        when (loudness) {
          Push.Loudness.PASSIVE -> NotificationCompat.PRIORITY_LOW
          Push.Loudness.ACTIVE -> NotificationCompat.PRIORITY_DEFAULT
          Push.Loudness.URGENT -> NotificationCompat.PRIORITY_HIGH
        },
      )
      .setOnlyAlertOnce(loudness == Push.Loudness.PASSIVE)
    if (conversation != null) car(context)?.asConversation(context, conversation, notification)
    manager.notify(tag, Push.NOTIFICATION_ID, notification.build())
  }

  /** Opens the app's own activity, which also gets the intent while it runs. */
  private fun opening(context: Context, tag: String, link: String, grant: String): PendingIntent {
    val launcher = checkNotNull(context.packageManager.getLaunchIntentForPackage(context.packageName)?.component) { "the app has no launcher activity" }
    val intent = Intent().setComponent(launcher)
      .setFlags(Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_SINGLE_TOP or Intent.FLAG_ACTIVITY_CLEAR_TOP)
      .putExtra(PushTap.LINK, link)
      .putExtra(PushTap.GRANT, grant)
    return PendingIntent.getActivity(context, tag.hashCode(), intent, PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE)
  }

  private fun manager(context: Context) = context.getSystemService(NotificationManager::class.java)

  private fun channelOf(loudness: Push.Loudness) = when (loudness) {
    Push.Loudness.PASSIVE -> "ferryx_alerts_passive"
    Push.Loudness.ACTIVE -> "ferryx_alerts_active"
    Push.Loudness.URGENT -> "ferryx_alerts_urgent"
  }

  /** The ids of the current app, so that what the person set for each stays. */
  fun createChannels(manager: NotificationManager) {
    if (Build.VERSION.SDK_INT < Build.VERSION_CODES.O) return
    val quiet = NotificationChannel(channelOf(Push.Loudness.PASSIVE), "Ferryx Quiet Updates", NotificationManager.IMPORTANCE_LOW).apply {
      setSound(null, null)
      enableVibration(false)
    }
    manager.createNotificationChannels(
      listOf(
        quiet,
        NotificationChannel(channelOf(Push.Loudness.ACTIVE), "Ferryx Alerts", NotificationManager.IMPORTANCE_DEFAULT),
        NotificationChannel(channelOf(Push.Loudness.URGENT), "Ferryx Urgent Decisions", NotificationManager.IMPORTANCE_HIGH),
      ),
    )
  }
}
