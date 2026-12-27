package com.ferryx.mobile

import android.app.AlarmManager
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.net.Uri
import android.os.Build
import androidx.core.app.NotificationCompat
import org.json.JSONObject

/**
 * Local mail notifications, called by `mobile/src-tauri/src/mail/notices_android.rs`. A scheduled
 * one is an inexact alarm that can fire while idle, so it may be several minutes late. Armed
 * entries are kept in preferences: alarms are lost on reboot and re-armed from there. Nothing here
 * sends mail.
 */
object MailNoticeBridge {
    private const val PREFS = "ferryx_mail_notices"
    private const val CHANNEL_ID = "ferryx_mail"
    private const val NOTIFICATION_ID = 4200
    const val ID_EXTRA = "ferryx_mail_notice"
    private const val NEW_MAIL_CHANNEL_ID = "ferryx_new_mail"
    private const val LEDGER_PREFS = "ferryx_mail_announced"
    private const val LEDGER = "keys"
    private const val RULES_PREFS = "ferryx_mail_rules"
    private const val RULES = "rules"

    @JvmStatic
    fun permission(context: Context): Boolean = PushBridge.requestPermission(context)

    /** One armed identifier per line. */
    @JvmStatic
    fun known(context: Context): String = prefs(context).all.keys.joinToString("\n")

    @JvmStatic
    fun arm(context: Context, id: String, atMs: Long, title: String, body: String, link: String) {
        manager(context).cancel(id, NOTIFICATION_ID)
        val entry = JSONObject().put("at", atMs).put("title", title).put("body", body).put("link", link)
        check(prefs(context).edit().putString(id, entry.toString()).commit()) { "MAIL_NOTICE_STORE_FAILED" }
        setAlarm(context, id, atMs)
    }

    @JvmStatic
    fun remove(context: Context, id: String) {
        context.getSystemService(AlarmManager::class.java).cancel(alarm(context, id))
        manager(context).cancel(id, NOTIFICATION_ID)
        prefs(context).edit().remove(id).commit()
    }

    @JvmStatic
    fun show(context: Context, id: String, title: String, body: String) {
        post(context, id, title, body, null)
    }

    /** A mail watch waits for the user; the tap is read like the relay's attention notice. */
    @JvmStatic
    fun showAttention(context: Context) {
        post(
            context,
            NotificationTapBridge.ATTENTION_LINK,
            "Ferryx",
            context.getString(R.string.mail_attention_body),
            NotificationTapBridge.ATTENTION_LINK,
        )
    }

    /** The alert settings by account ID, published by `mail/alerts/rules.rs`. */
    @JvmStatic
    fun setRules(context: Context, json: String) {
        val prefs = context.getSharedPreferences(RULES_PREFS, Context.MODE_PRIVATE)
        check(prefs.edit().putString(RULES, json).commit()) { "MAIL_NOTICE_STORE_FAILED" }
    }

    /** A watching computer's alert, shown as the account's setting says. */
    fun showSealed(
        context: Context,
        key: String,
        accountId: String,
        category: String,
        sender: String,
        subject: String,
    ) {
        val stored = context.getSharedPreferences(RULES_PREFS, Context.MODE_PRIVATE).getString(RULES, null)
        val rule = stored?.let { runCatching { JSONObject(it).optJSONObject(accountId) }.getOrNull() }
        val (title, body) = MailPolicy.shown(
            rule?.optString("mode") ?: "all",
            rule?.optString("preview") ?: "sender_subject",
            rule?.optString("newMail") ?: "New mail",
            category,
            sender,
            subject,
        ) ?: return
        showNew(context, key, title, body)
    }

    /** A new message, once per key: the ledger is committed before anyone else can read it. */
    @JvmStatic
    @Synchronized
    fun showNew(context: Context, key: String, title: String, body: String) {
        val prefs = context.getSharedPreferences(LEDGER_PREFS, Context.MODE_PRIVATE)
        val ledger = MailPolicy.announce(prefs.getString(LEDGER, "").orEmpty(), key) ?: return
        post(
            context,
            key,
            title,
            body.ifEmpty { context.getString(R.string.mail_no_subject) },
            MailPolicy.MAIL_LINK,
            NEW_MAIL_CHANNEL_ID,
            context.getString(R.string.mail_new_channel),
        )
        check(prefs.edit().putString(LEDGER, ledger).commit()) { "MAIL_NOTICE_STORE_FAILED" }
    }

    /**
     * A watched mailbox signalled mail and the sync behind it failed. One per account, so a repeat
     * replaces it. An announced message removes it, and so does a later sync with nothing new
     * once [removeIfAnnounced] finds nothing left unannounced.
     */
    @JvmStatic
    fun showFallback(context: Context, id: String) {
        post(
            context,
            id,
            "Ferryx",
            context.getString(R.string.mail_new_body),
            MailPolicy.MAIL_LINK,
            NEW_MAIL_CHANNEL_ID,
            context.getString(R.string.mail_new_channel),
        )
    }

    /** When the listed notification `id` was posted, in Unix ms; 0 when none is listed. */
    @JvmStatic
    fun postedAt(context: Context, id: String): Long = manager(context).activeNotifications
        .firstOrNull { it.tag == id && it.id == NOTIFICATION_ID }
        ?.postTime ?: 0L

    /** Removes `id` when every message key of `keys` (one per line) was announced. */
    @JvmStatic
    @Synchronized
    fun removeIfAnnounced(context: Context, id: String, keys: String) {
        val ledger = context.getSharedPreferences(LEDGER_PREFS, Context.MODE_PRIVATE)
            .getString(LEDGER, "").orEmpty()
        if (MailPolicy.allAnnounced(ledger, keys)) remove(context, id)
    }

    /** The alarm of `id` fired. */
    fun fire(context: Context, id: String) {
        val entry = JSONObject(prefs(context).getString(id, null) ?: return)
        post(context, id, entry.getString("title"), entry.getString("body"), entry.getString("link"))
    }

    /** After a reboot: future entries get their alarm back, overdue ones are shown. */
    fun rearm(context: Context) {
        for (id in prefs(context).all.keys) {
            val entry = JSONObject(prefs(context).getString(id, null) ?: continue)
            val at = entry.getLong("at")
            if (at > System.currentTimeMillis()) setAlarm(context, id, at) else fire(context, id)
        }
    }

    private fun setAlarm(context: Context, id: String, atMs: Long) {
        context.getSystemService(AlarmManager::class.java)
            .setAndAllowWhileIdle(AlarmManager.RTC_WAKEUP, atMs, alarm(context, id))
    }

    private fun alarm(context: Context, id: String): PendingIntent {
        val intent = Intent(context, MailNoticeReceiver::class.java)
            // Distinct data keeps one PendingIntent per identifier.
            .setData(Uri.fromParts("ferryx-mail-notice", id, null))
            .putExtra(ID_EXTRA, id)
        return PendingIntent.getBroadcast(
            context,
            0,
            intent,
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
        )
    }

    private fun post(
        context: Context,
        id: String,
        title: String,
        body: String,
        link: String?,
        channel: String = CHANNEL_ID,
        channelName: String = context.getString(R.string.mail_channel),
    ) {
        val manager = manager(context)
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
            manager.createNotificationChannel(
                NotificationChannel(channel, channelName, NotificationManager.IMPORTANCE_HIGH),
            )
        }
        val launch = Intent(context, MainActivity::class.java)
            .setData(Uri.fromParts("ferryx-mail-notice", id, null))
            .addFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP or Intent.FLAG_ACTIVITY_CLEAR_TOP)
        if (link != null) launch.putExtra(NotificationTapBridge.DEEP_LINK_EXTRA, link)
        val open = PendingIntent.getActivity(
            context,
            0,
            launch,
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
        )
        val notification = NotificationCompat.Builder(context, channel)
            .setSmallIcon(android.R.drawable.ic_dialog_email)
            .setContentTitle(title)
            .setContentText(body)
            .setAutoCancel(true)
            .setContentIntent(open)
            .setPriority(NotificationCompat.PRIORITY_HIGH)
            .build()
        manager.notify(id, NOTIFICATION_ID, notification)
    }

    private fun prefs(context: Context) = context.getSharedPreferences(PREFS, Context.MODE_PRIVATE)

    private fun manager(context: Context) = context.getSystemService(NotificationManager::class.java)
}

/** A due alarm, or the end of a reboot. Not exported: only the system and this app reach it. */
class MailNoticeReceiver : BroadcastReceiver() {
    override fun onReceive(context: Context, intent: Intent) {
        if (intent.action == Intent.ACTION_BOOT_COMPLETED) {
            MailNoticeBridge.rearm(context)
        } else {
            MailNoticeBridge.fire(context, intent.getStringExtra(MailNoticeBridge.ID_EXTRA) ?: return)
        }
    }
}
