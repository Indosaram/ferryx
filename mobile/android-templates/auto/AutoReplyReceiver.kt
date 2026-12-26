package com.ferryx.mobile.auto

import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.os.Build
import androidx.core.app.NotificationCompat
import androidx.core.app.Person
import androidx.core.app.RemoteInput
import java.util.Locale
import java.util.concurrent.ExecutorService
import java.util.concurrent.Executors

/**
 * Handles Android Auto inline voice replies (`RemoteInput`) and mark-as-read actions from
 * Ferryx supervisor & decision [NotificationCompat.MessagingStyle] notifications.
 *
 * Uses [goAsync] and a dedicated single-thread executor so replies never block the main thread,
 * then re-posts the updated [NotificationCompat.MessagingStyle] conversation so Android Auto
 * reads the supervisor's answer aloud.
 */
class AutoReplyReceiver : BroadcastReceiver() {
    override fun onReceive(context: Context, intent: Intent?) {
        val action = intent?.action ?: return
        val appContext = context.applicationContext
        val tag = intent.getStringExtra(EXTRA_NOTIFICATION_TAG)?.ifBlank { DEFAULT_TAG } ?: DEFAULT_TAG
        val notificationId = intent.getIntExtra(EXTRA_NOTIFICATION_ID, DEFAULT_NOTIFICATION_ID)

        when (action) {
            ACTION_AUTO_MARK_READ -> {
                val manager = appContext.getSystemService(Context.NOTIFICATION_SERVICE) as NotificationManager
                manager.cancel(tag, notificationId)
            }

            ACTION_AUTO_REPLY -> {
                val replyText = RemoteInput.getResultsFromIntent(intent)
                    ?.getCharSequence(REMOTE_INPUT_KEY)
                    ?.toString()
                    ?.trim()
                    .orEmpty()
                if (replyText.isEmpty()) return

                val title = intent.getStringExtra(EXTRA_CONVERSATION_TITLE)?.ifBlank { "Ferryx Supervisor" }
                    ?: "Ferryx Supervisor"
                val originalBody = intent.getStringExtra(EXTRA_ORIGINAL_BODY).orEmpty()
                val deepLink = intent.getStringExtra(EXTRA_DEEP_LINK).orEmpty()
                val sessionRef = intent.getStringExtra(EXTRA_SESSION_REF)
                    ?.takeIf { it.isNotBlank() }
                    ?: CarConversationPolicy.extractDecisionSessionRef(deepLink)
                val promptId = intent.getStringExtra(EXTRA_PROMPT_ID)?.takeIf { it.isNotBlank() }
                val threadId = intent.getStringExtra(EXTRA_THREAD_ID)
                    ?.takeIf { it.isNotBlank() }
                    ?: CarConversationPolicy.extractChatThreadId(deepLink)

                val pendingResult = goAsync()
                executor.execute {
                    try {
                        val responseText = processReply(
                            context = appContext,
                            replyText = replyText,
                            sessionRef = sessionRef,
                            promptId = promptId,
                            threadId = threadId,
                        )
                        postUpdatedMessagingNotification(
                            context = appContext,
                            tag = tag,
                            notificationId = notificationId,
                            title = title,
                            originalBody = originalBody,
                            userReply = replyText,
                            supervisorReply = responseText,
                            deepLink = deepLink,
                            sessionRef = sessionRef,
                            promptId = promptId,
                            threadId = threadId,
                        )
                    } finally {
                        pendingResult.finish()
                    }
                }
            }
        }
    }

    private fun processReply(
        context: Context,
        replyText: String,
        sessionRef: String?,
        promptId: String?,
        threadId: String?,
    ): String {
        val localeTag = Locale.getDefault().toLanguageTag()

        if (!sessionRef.isNullOrBlank()) {
            val decisions = CarRustBridge.listDecisions(context)
            val matched = decisions.firstOrNull { d ->
                (!promptId.isNullOrBlank() && d.promptId == promptId) ||
                    (promptId.isNullOrBlank() && d.sessionRef == sessionRef)
            }
            if (matched != null) {
                return when (val resolution = CarUtteranceResolver.resolve(replyText, matched.options)) {
                    is UtteranceResolution.Option -> {
                        val answer = CarRustBridge.answerDecision(
                            context = context,
                            sessionRef = matched.sessionRef,
                            promptId = matched.promptId,
                            optionIndex = resolution.index,
                            screenRevision = matched.screenRevision,
                        )
                        if (answer.ok) {
                            val chosen = matched.options.getOrNull(resolution.index) ?: "#${resolution.index + 1}"
                            if (isKoreanLocale()) "'$chosen' 선택 완료했습니다." else "Done. Selected '$chosen'."
                        } else {
                            answer.error ?: "Could not submit your decision."
                        }
                    }

                    is UtteranceResolution.Control -> {
                        when (resolution.action) {
                            ControlAction.REPEAT -> CarConversationPolicy.formatDecisionBody(matched)
                            ControlAction.SKIP, ControlAction.STOP -> {
                                if (isKoreanLocale()) {
                                    "휴대폰에 요청을 남겨두었습니다."
                                } else {
                                    "Left the request open on your phone."
                                }
                            }
                        }
                    }

                    is UtteranceResolution.Converse -> {
                        val outcome = CarRustBridge.sendTurn(
                            context = context,
                            prompt = resolution.text.ifBlank { replyText },
                            threadId = threadId,
                            mentions = listOf(matched.sessionRef),
                            surface = "android_auto_notification",
                            locale = localeTag,
                        )
                        CarConversationPolicy.formatTurnReplyText(outcome)
                    }
                }
            }
        }

        val outcome = CarRustBridge.sendTurn(
            context = context,
            prompt = replyText,
            threadId = threadId,
            mentions = if (!sessionRef.isNullOrBlank()) listOf(sessionRef) else emptyList(),
            surface = "android_auto_notification",
            locale = localeTag,
        )
        return CarConversationPolicy.formatTurnReplyText(outcome)
    }

    private fun postUpdatedMessagingNotification(
        context: Context,
        tag: String,
        notificationId: Int,
        title: String,
        originalBody: String,
        userReply: String,
        supervisorReply: String,
        deepLink: String,
        sessionRef: String?,
        promptId: String?,
        threadId: String?,
    ) {
        val manager = context.getSystemService(Context.NOTIFICATION_SERVICE) as NotificationManager
        ensureChannel(manager)

        val now = System.currentTimeMillis()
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
        if (originalBody.isNotBlank()) {
            style.addMessage(originalBody, (now - 2_000L).coerceAtLeast(1L), senderPerson)
        }
        style.addMessage(userReply, (now - 1_000L).coerceAtLeast(1L), selfPerson)
        style.addMessage(supervisorReply, now, senderPerson)

        val launchIntent = Intent().apply {
            setClassName(context.packageName, MAIN_ACTIVITY_CLASS)
            flags = Intent.FLAG_ACTIVITY_SINGLE_TOP or Intent.FLAG_ACTIVITY_CLEAR_TOP
            if (deepLink.isNotBlank()) {
                putExtra(DEEP_LINK_EXTRA, deepLink)
            }
        }
        val contentIntent = PendingIntent.getActivity(
            context,
            tag.hashCode(),
            launchIntent,
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
        )

        val replyIntent = Intent(context, AutoReplyReceiver::class.java).apply {
            action = ACTION_AUTO_REPLY
            putExtra(EXTRA_NOTIFICATION_TAG, tag)
            putExtra(EXTRA_NOTIFICATION_ID, notificationId)
            putExtra(EXTRA_CONVERSATION_TITLE, title)
            putExtra(EXTRA_ORIGINAL_BODY, supervisorReply)
            if (deepLink.isNotBlank()) putExtra(EXTRA_DEEP_LINK, deepLink)
            if (!sessionRef.isNullOrBlank()) putExtra(EXTRA_SESSION_REF, sessionRef)
            if (!promptId.isNullOrBlank()) putExtra(EXTRA_PROMPT_ID, promptId)
            if (!threadId.isNullOrBlank()) putExtra(EXTRA_THREAD_ID, threadId)
        }
        val replyPendingIntent = PendingIntent.getBroadcast(
            context,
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

        val markReadIntent = Intent(context, AutoReplyReceiver::class.java).apply {
            action = ACTION_AUTO_MARK_READ
            putExtra(EXTRA_NOTIFICATION_TAG, tag)
            putExtra(EXTRA_NOTIFICATION_ID, notificationId)
        }
        val markReadPendingIntent = PendingIntent.getBroadcast(
            context,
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

        val notification = NotificationCompat.Builder(context, CHANNEL_ID)
            .setSmallIcon(android.R.drawable.ic_dialog_info)
            .setContentTitle(title)
            .setContentText(supervisorReply)
            .setCategory(NotificationCompat.CATEGORY_MESSAGE)
            .setStyle(style)
            .setAutoCancel(true)
            .setContentIntent(contentIntent)
            .setPriority(NotificationCompat.PRIORITY_HIGH)
            .addAction(replyAction)
            .addAction(markReadAction)
            .build()

        manager.notify(tag, notificationId, notification)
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

    private fun isKoreanLocale(): Boolean =
        Locale.getDefault().language.lowercase(Locale.ROOT).startsWith("ko")

    companion object {
        const val ACTION_AUTO_REPLY = "com.ferryx.mobile.auto.ACTION_AUTO_REPLY"
        const val ACTION_AUTO_MARK_READ = "com.ferryx.mobile.auto.ACTION_AUTO_MARK_READ"
        const val REMOTE_INPUT_KEY = "ferryx_auto_reply"

        const val EXTRA_NOTIFICATION_TAG = "ferryx_notification_tag"
        const val EXTRA_NOTIFICATION_ID = "ferryx_notification_id"
        const val EXTRA_CONVERSATION_TITLE = "ferryx_conversation_title"
        const val EXTRA_ORIGINAL_BODY = "ferryx_original_body"
        const val EXTRA_DEEP_LINK = "ferryx_deep_link"
        const val EXTRA_SESSION_REF = "ferryx_session_ref"
        const val EXTRA_PROMPT_ID = "ferryx_prompt_id"
        const val EXTRA_THREAD_ID = "ferryx_thread_id"

        const val CHANNEL_ID = "ferryx_alerts"
        const val DEFAULT_NOTIFICATION_ID = 4100
        private const val DEFAULT_TAG = "ferryx-default"
        private const val MAIN_ACTIVITY_CLASS = "com.ferryx.mobile.MainActivity"
        private const val DEEP_LINK_EXTRA = "ferryx_deep_link"

        private val executor: ExecutorService = Executors.newSingleThreadExecutor { runnable ->
            Thread(runnable, "ferryx-auto-reply").apply { isDaemon = true }
        }
    }
}
