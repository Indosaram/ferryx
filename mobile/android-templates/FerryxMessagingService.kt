package com.ferryx.mobile

import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.Context
import android.content.Intent
import android.os.Build
import androidx.core.app.NotificationCompat
import androidx.core.app.Person
import androidx.core.app.RemoteInput
import com.google.android.gms.tasks.Tasks
import com.google.firebase.messaging.FirebaseMessaging
import com.google.firebase.messaging.FirebaseMessagingService
import com.google.firebase.messaging.RemoteMessage
import org.json.JSONObject
import java.io.File
import java.util.Locale
import java.util.concurrent.TimeUnit

/**
 * FCM push receiver for Ferryx Android.
 *
 * `firebase_messaging_auto_init_enabled` is kept `false` in `AndroidManifest.xml` until the user
 * explicitly opts into push notifications. Incoming envelopes are decrypted locally via
 * [PushPayloadDecoder] (HKDF-SHA256 + AES-256-GCM + AAD + [PushPayloadDecoder.SeqLedger]).
 * `kind == "clear"` cancels matching delivered notifications by `structural_key`.
 */
class FerryxMessagingService : FirebaseMessagingService() {
    override fun onNewToken(token: String) {
        PushBridge.newToken(this, token)
    }

    /** FCM dropped pending messages, so every account is synced. */
    override fun onDeletedMessages() {
        MailSyncWork.enqueue(this, null)
    }

    override fun onMessageReceived(message: RemoteMessage) {
        val data = message.data
        MailPeriodicWork.recordPriority(this, data["kind"], message.originalPriority, message.priority)
        when (PushRouting.route(data)) {
            PushRouting.Route.AGENT -> showAgentPush(data)
            PushRouting.Route.SEALED -> {
                showAgentPush(data)
                PushBridge.signal(this, data)
            }
            PushRouting.Route.ATTENTION -> {
                postNotification(
                    tag = "ferryx-mail-attention",
                    title = data["title"] ?: "Ferryx",
                    body = data["body"]?.takeIf { it.isNotBlank() } ?: getString(R.string.mail_attention_body),
                    deepLink = NotificationTapBridge.ATTENTION_LINK,
                    loudness = "active",
                )
                PushBridge.signal(this, data)
            }
            PushRouting.Route.SIGNAL ->
                if (MailPolicy.needsWork(data["kind"])) MailSyncWork.enqueue(this, data)
                else PushBridge.signal(this, data)
        }
    }

    private fun showAgentPush(data: Map<String, String>) {
        val rawEnvelope = data["envelope"]
        if (rawEnvelope.isNullOrBlank()) {
            showScrubbedNotification(tag = "ferryx-default")
            return
        }

        val envelope = parseEnvelope(rawEnvelope)
        if (envelope == null) {
            showScrubbedNotification(tag = "ferryx-default")
            return
        }

        val sealKey = loadSealKey(envelope.grant)
        if (sealKey == null) {
            showScrubbedNotification(tag = envelope.structuralKey.ifBlank { "ferryx-default" })
            return
        }

        val ledgerFile = File(filesDir, "push/seq-ledger.tsv")
        val ledger = PushPayloadDecoder.SeqLedger.load(ledgerFile)
        when (val result = PushPayloadDecoder.unsealWithLedger(sealKey, envelope, ledger)) {
            is PushPayloadDecoder.DecodeResult.Clear -> {
                ledger.saveAtomically(ledgerFile)
                cancelByStructuralKey(result.structuralKey)
            }
            is PushPayloadDecoder.DecodeResult.Alert -> {
                ledger.saveAtomically(ledgerFile)
                showDecodedNotification(
                    structuralKey = result.envelope.structuralKey,
                    envelopeKind = result.envelope.kind,
                    plaintextJson = result.plaintextJson,
                )
            }
            is PushPayloadDecoder.DecodeResult.Failure -> {
                showScrubbedNotification(tag = envelope.structuralKey.ifBlank { "ferryx-default" })
            }
        }
    }

    private fun parseEnvelope(raw: String): PushPayloadDecoder.SealedEnvelope? = try {
        val obj = JSONObject(raw)
        PushPayloadDecoder.SealedEnvelope(
            v = obj.getInt("v"),
            grant = obj.getString("grant"),
            id = obj.getString("id"),
            kind = obj.getString("kind"),
            seq = obj.getLong("seq"),
            structuralKey = obj.getString("structural_key"),
            nonce = obj.getString("nonce"),
            ct = obj.getString("ct"),
        )
    } catch (_: Exception) {
        null
    }

    private fun loadSealKey(grant: String): ByteArray? {
        val prefs = getSharedPreferences(PushPayloadDecoder.SEAL_KEY_PREFS, Context.MODE_PRIVATE)
        val perGrant = prefs.getString(PushPayloadDecoder.sealKeyPrefKey(grant), null)
        if (!perGrant.isNullOrBlank()) {
            try {
                return PushPayloadDecoder.decodeKeyB64(perGrant)
            } catch (_: Exception) {
                // Fall through to legacy master key if present.
            }
        }
        val legacy = prefs.getString(PushPayloadDecoder.MASTER_KEY_PREF, null) ?: return null
        return try {
            PushPayloadDecoder.decodeKeyB64(legacy)
        } catch (_: Exception) {
            null
        }
    }

    private fun cancelByStructuralKey(structuralKey: String) {
        val manager = getSystemService(Context.NOTIFICATION_SERVICE) as NotificationManager
        manager.cancel(structuralKey, NOTIFICATION_ID)
    }

    private data class DecodedAlertFields(
        val title: String,
        val body: String,
        val deepLink: String,
        val loudness: String,
        val state: String = "",
        val type: String = "",
        val sessionRef: String = "",
        val promptId: String = "",
        val threadId: String = "",
    )

    private fun showDecodedNotification(structuralKey: String, envelopeKind: String, plaintextJson: String) {
        val decoded = try {
            val obj = JSONObject(plaintextJson)
            DecodedAlertFields(
                title = obj.optString("title", "Ferryx").ifBlank { "Ferryx" },
                body = obj.optString("body", "Open Ferryx to view details.").ifBlank { "Open Ferryx to view details." },
                deepLink = PushPayloadDecoder.resolveDeepLink(
                    obj.optString("url", ""),
                    obj.optString("action_url", ""),
                ),
                loudness = obj.optString("loudness", ""),
                state = obj.optString("state", ""),
                type = obj.optString("type", ""),
                sessionRef = obj.optString("session_ref", "").ifBlank { obj.optString("agent_id", "") },
                promptId = obj.optString("prompt_id", "").ifBlank { obj.optString("promptId", "") },
                threadId = obj.optString("thread_id", "").ifBlank { obj.optString("threadId", "") },
            )
        } catch (_: Exception) {
            DecodedAlertFields("Ferryx", "You have a new update. Open Ferryx to view.", "", "")
        }
        // A watching computer's new-mail alert shares the announced ledger of the phone's sync.
        val mail = runCatching { JSONObject(plaintextJson) }.getOrNull()
        val mailKey = mail?.optString("mail_key").orEmpty()
        if (mail != null && MailPolicy.isMailAlert(mailKey)) {
            MailNoticeBridge.showSealed(
                this,
                mailKey,
                mail.optString("account"),
                mail.optString("category"),
                decoded.title,
                mail.optString("body"),
            )
            return
        }
        val autoMessaging = isSupervisorOrDecisionAlert(
            deepLink = decoded.deepLink,
            kind = envelopeKind,
            state = decoded.state,
            type = decoded.type,
        )
        postNotification(
            tag = structuralKey,
            title = decoded.title,
            body = decoded.body,
            deepLink = decoded.deepLink,
            loudness = decoded.loudness,
            autoMessaging = autoMessaging,
            sessionRef = decoded.sessionRef,
            promptId = decoded.promptId,
            threadId = decoded.threadId,
        )
    }

    private fun showScrubbedNotification(tag: String) {
        postNotification(
            tag = tag,
            title = "Ferryx",
            body = "You have a new update. Open Ferryx to view.",
            deepLink = "",
            loudness = "",
        )
    }

    private fun postNotification(
        tag: String,
        title: String,
        body: String,
        deepLink: String,
        loudness: String,
        autoMessaging: Boolean = false,
        sessionRef: String = "",
        promptId: String = "",
        threadId: String = "",
    ) {
        val manager = getSystemService(Context.NOTIFICATION_SERVICE) as NotificationManager
        ensureChannel(manager)

        val launchIntent = Intent(this, MainActivity::class.java).apply {
            flags = Intent.FLAG_ACTIVITY_SINGLE_TOP or Intent.FLAG_ACTIVITY_CLEAR_TOP
            if (deepLink.isNotBlank()) {
                putExtra(NotificationTapBridge.DEEP_LINK_EXTRA, deepLink)
            }
        }
        val pendingIntent = PendingIntent.getActivity(
            this,
            tag.hashCode(),
            launchIntent,
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
        )

        val normalizedLoudness = loudness.trim().lowercase(Locale.ROOT)
        val priority = when (normalizedLoudness) {
            "passive" -> NotificationCompat.PRIORITY_LOW
            "active" -> NotificationCompat.PRIORITY_DEFAULT
            else -> NotificationCompat.PRIORITY_HIGH
        }

        val builder = NotificationCompat.Builder(this, CHANNEL_ID)
            .setSmallIcon(android.R.drawable.ic_dialog_info)
            .setContentTitle(title)
            .setContentText(body)
            .setAutoCancel(true)
            .setContentIntent(pendingIntent)
            .setPriority(priority)

        if (autoMessaging) {
            applyAndroidAutoMessagingStyle(
                builder = builder,
                tag = tag,
                title = title,
                body = body,
                deepLink = deepLink,
                sessionRef = sessionRef,
                promptId = promptId,
                threadId = threadId,
            )
        }

        if (normalizedLoudness == "passive") {
            builder.setSound(null).setVibrate(null).setOnlyAlertOnce(true)
        }

        manager.notify(tag, NOTIFICATION_ID, builder.build())
    }

    private fun applyAndroidAutoMessagingStyle(
        builder: NotificationCompat.Builder,
        tag: String,
        title: String,
        body: String,
        deepLink: String,
        sessionRef: String,
        promptId: String,
        threadId: String,
    ) {
        val selfPerson = Person.Builder()
            .setName("You")
            .setKey("ferryx-self")
            .build()
        val senderPerson = Person.Builder()
            .setName(title)
            .setKey("ferryx-sender:$tag")
            .build()
        val style = NotificationCompat.MessagingStyle(selfPerson)
            .setConversationTitle(title)
            .addMessage(body, System.currentTimeMillis(), senderPerson)

        val replyIntent = Intent(ACTION_AUTO_REPLY).apply {
            setClassName(packageName, AUTO_REPLY_RECEIVER_CLASS)
            putExtra(EXTRA_NOTIFICATION_TAG, tag)
            putExtra(EXTRA_NOTIFICATION_ID, NOTIFICATION_ID)
            putExtra(EXTRA_CONVERSATION_TITLE, title)
            putExtra(EXTRA_ORIGINAL_BODY, body)
            if (deepLink.isNotBlank()) putExtra(EXTRA_DEEP_LINK, deepLink)
            if (sessionRef.isNotBlank()) putExtra(EXTRA_SESSION_REF, sessionRef)
            if (promptId.isNotBlank()) putExtra(EXTRA_PROMPT_ID, promptId)
            if (threadId.isNotBlank()) putExtra(EXTRA_THREAD_ID, threadId)
        }
        val replyPendingIntent = PendingIntent.getBroadcast(
            this,
            (tag.hashCode() * 31) + 1,
            replyIntent,
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_MUTABLE,
        )
        val remoteInput = RemoteInput.Builder(REMOTE_INPUT_KEY)
            .setLabel("Reply")
            .build()
        val replyAction = NotificationCompat.Action.Builder(
            android.R.drawable.ic_menu_send,
            "Reply",
            replyPendingIntent,
        )
            .addRemoteInput(remoteInput)
            .setSemanticAction(NotificationCompat.Action.SEMANTIC_ACTION_REPLY)
            .setShowsUserInterface(false)
            .setAllowGeneratedReplies(true)
            .build()

        val markReadIntent = Intent(ACTION_AUTO_MARK_READ).apply {
            setClassName(packageName, AUTO_REPLY_RECEIVER_CLASS)
            putExtra(EXTRA_NOTIFICATION_TAG, tag)
            putExtra(EXTRA_NOTIFICATION_ID, NOTIFICATION_ID)
        }
        val markReadPendingIntent = PendingIntent.getBroadcast(
            this,
            (tag.hashCode() * 31) + 2,
            markReadIntent,
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
        )
        val markReadAction = NotificationCompat.Action.Builder(
            android.R.drawable.ic_menu_close_clear_cancel,
            "Mark as read",
            markReadPendingIntent,
        )
            .setSemanticAction(NotificationCompat.Action.SEMANTIC_ACTION_MARK_AS_READ)
            .setShowsUserInterface(false)
            .build()

        builder
            .setCategory(NotificationCompat.CATEGORY_MESSAGE)
            .setStyle(style)
            .addAction(replyAction)
            .addAction(markReadAction)
    }

    private fun isSupervisorOrDecisionAlert(
        deepLink: String,
        kind: String,
        state: String,
        type: String,
    ): Boolean {
        val trimmed = deepLink.trim()
        if (
            trimmed.startsWith("/?panel=decision") ||
            trimmed.startsWith("/?panel=chat") ||
            trimmed.startsWith("/#/supervisor")
        ) {
            return true
        }
        val normKind = kind.trim().lowercase(Locale.ROOT)
        if (normKind in setOf("decision", "approval", "permission", "supervisor", "supervisor_chat", "chat")) {
            return true
        }
        val normState = state.trim().lowercase(Locale.ROOT)
        if (normState in setOf("decision", "waiting_decision", "supervisor", "chat")) {
            return true
        }
        val normType = type.trim().lowercase(Locale.ROOT)
        return normType in setOf(
            "supervisorchat",
            "supervisordecision",
            "supervisor_chat",
            "supervisor_decision",
            "decision",
        )
    }

    private fun ensureChannel(manager: NotificationManager) {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
            val channel = NotificationChannel(
                CHANNEL_ID,
                "Ferryx Alerts",
                NotificationManager.IMPORTANCE_HIGH,
            )
            manager.createNotificationChannel(channel)
        }
    }

    companion object {
        const val CHANNEL_ID = "ferryx_alerts"
        private const val NOTIFICATION_ID = 4100
        private const val AUTO_REPLY_RECEIVER_CLASS = "com.ferryx.mobile.auto.AutoReplyReceiver"
        private const val ACTION_AUTO_REPLY = "com.ferryx.mobile.auto.ACTION_AUTO_REPLY"
        private const val ACTION_AUTO_MARK_READ = "com.ferryx.mobile.auto.ACTION_AUTO_MARK_READ"
        private const val REMOTE_INPUT_KEY = "ferryx_auto_reply"
        private const val EXTRA_NOTIFICATION_TAG = "ferryx_notification_tag"
        private const val EXTRA_NOTIFICATION_ID = "ferryx_notification_id"
        private const val EXTRA_CONVERSATION_TITLE = "ferryx_conversation_title"
        private const val EXTRA_ORIGINAL_BODY = "ferryx_original_body"
        private const val EXTRA_DEEP_LINK = "ferryx_deep_link"
        private const val EXTRA_SESSION_REF = "ferryx_session_ref"
        private const val EXTRA_PROMPT_ID = "ferryx_prompt_id"
        private const val EXTRA_THREAD_ID = "ferryx_thread_id"
    }
}

/**
 * The current FCM token, loaded by class name from `mobile/src-tauri/src/push/android.rs`. Only
 * called after the user allowed notifications, which is what turns auto-init on.
 */
object FcmTokenSource {
    @JvmStatic
    fun fetch(context: Context): String {
        val messaging = FirebaseMessaging.getInstance()
        messaging.isAutoInitEnabled = true
        return Tasks.await(messaging.token, 30, TimeUnit.SECONDS)
    }
}
