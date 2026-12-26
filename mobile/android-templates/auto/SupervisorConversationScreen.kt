package com.ferryx.mobile.auto

import android.os.Handler
import android.os.Looper
import androidx.car.app.CarContext
import androidx.car.app.Screen
import androidx.car.app.annotations.RequiresCarApi
import androidx.car.app.constraints.ConstraintManager
import androidx.car.app.messaging.model.CarMessage
import androidx.car.app.messaging.model.ConversationCallback
import androidx.car.app.messaging.model.ConversationItem
import androidx.car.app.model.Action
import androidx.car.app.model.CarText
import androidx.car.app.model.Header
import androidx.car.app.model.ItemList
import androidx.car.app.model.ListTemplate
import androidx.car.app.model.MessageTemplate
import androidx.car.app.model.Template
import androidx.core.app.Person
import androidx.lifecycle.DefaultLifecycleObserver
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleOwner
import java.util.Locale
import java.util.UUID
import java.util.concurrent.ExecutorService
import java.util.concurrent.Executors

/**
 * Primary Android Auto messaging screen for Ferryx.
 *
 * Displays:
 * 1. A sign-in [MessageTemplate] when the phone is not signed in.
 * 2. Otherwise a [ListTemplate] ("Ferryx") containing:
 *    - "Ferryx Supervisor" [ConversationItem] with up to 6 recent turns (or localized welcome copy).
 *    - One [ConversationItem] per pending decision, sorted `permission -> approval -> question`.
 *
 * All JNI / network I/O executes on a single-thread background executor; [onGetTemplate] never
 * blocks the Car main thread.
 */
@RequiresCarApi(7)
class SupervisorConversationScreen(carContext: CarContext) : Screen(carContext) {
    private data class ScreenState(
        val loading: Boolean = true,
        val status: CarBridgeStatus? = null,
        val messages: List<CarMessageRecord> = emptyList(),
        val decisions: List<CarDecisionRecord> = emptyList(),
        val readConversationIds: Set<String> = emptySet(),
    )

    private val mainHandler = Handler(Looper.getMainLooper())
    private val executor: ExecutorService = Executors.newSingleThreadExecutor { runnable ->
        Thread(runnable, "ferryx-auto-screen").apply { isDaemon = true }
    }

    @Volatile
    private var state: ScreenState = ScreenState()

    private val selfPerson: Person = Person.Builder()
        .setName("You")
        .setKey(SELF_PERSON_KEY)
        .build()

    private val supervisorPerson: Person = Person.Builder()
        .setName(SUPERVISOR_TITLE)
        .setKey(SUPERVISOR_PERSON_KEY)
        .build()

    init {
        lifecycle.addObserver(
            object : DefaultLifecycleObserver {
                override fun onStart(owner: LifecycleOwner) {
                    refreshAsync()
                }

                override fun onDestroy(owner: LifecycleOwner) {
                    executor.shutdownNow()
                }
            },
        )
    }

    override fun onGetTemplate(): Template {
        val snapshot = state
        val header = buildHeader(includeRefresh = !snapshot.loading)

        if (snapshot.loading) {
            return ListTemplate.Builder()
                .setHeader(header)
                .setLoading(true)
                .build()
        }

        val status = snapshot.status
        if (status == null || !status.signedIn) {
            val message = if (isKoreanLocale()) {
                "휴대폰에서 Ferryx에 로그인하면 Android Auto에서 수퍼바이저와 대화할 수 있습니다."
            } else {
                "Sign in to Ferryx on your phone to talk to your supervisor from Android Auto."
            }
            return MessageTemplate.Builder(message)
                .setHeader(header)
                .addAction(
                    Action.Builder()
                        .setTitle(if (isKoreanLocale()) "새로고침" else "Refresh")
                        .setOnClickListener { refreshAsync() }
                        .build(),
                )
                .build()
        }

        val maxListItems = resolveListLimit()
        val listBuilder = ItemList.Builder()
        listBuilder.addItem(buildSupervisorConversationItem(snapshot))

        val decisionSlots = (maxListItems - 1).coerceAtLeast(0)
        val orderedDecisions = CarUtteranceResolver.sortDecisions(snapshot.decisions)
        for (decision in orderedDecisions.take(decisionSlots)) {
            listBuilder.addItem(buildDecisionConversationItem(decision, snapshot.readConversationIds))
        }

        return ListTemplate.Builder()
            .setHeader(header)
            .setSingleList(listBuilder.build())
            .build()
    }

    private fun buildHeader(includeRefresh: Boolean): Header {
        val builder = Header.Builder()
            .setTitle(APP_TITLE)
            .setStartHeaderAction(Action.APP_ICON)
        if (includeRefresh) {
            builder.addEndHeaderAction(
                Action.Builder()
                    .setTitle(if (isKoreanLocale()) "새로고침" else "Refresh")
                    .setOnClickListener { refreshAsync() }
                    .build(),
            )
        }
        return builder.build()
    }

    private fun buildSupervisorConversationItem(snapshot: ScreenState): ConversationItem {
        val capped = CarConversationPolicy.capConversationMessages(
            snapshot.messages,
            CarConversationPolicy.MAX_CONVERSATION_MESSAGES,
        )
        val isMarkedRead = SUPERVISOR_CONVERSATION_ID in snapshot.readConversationIds
        val carMessages = if (capped.isEmpty()) {
            listOf(
                CarMessage.Builder()
                    .setSender(supervisorPerson)
                    .setBody(CarText.create(CarConversationPolicy.welcomeMessage(Locale.getDefault().language)))
                    .setReceivedTimeEpochMillis(System.currentTimeMillis())
                    .setRead(isMarkedRead)
                    .build(),
            )
        } else {
            capped.mapIndexed { idx, msg ->
                val sender = if (msg.isFromSelf) {
                    selfPerson
                } else {
                    Person.Builder()
                        .setName(msg.senderName.ifBlank { SUPERVISOR_TITLE })
                        .setKey(SUPERVISOR_PERSON_KEY)
                        .build()
                }
                val timestamp = if (msg.timestampMs > 0L) msg.timestampMs else System.currentTimeMillis()
                CarMessage.Builder()
                    .setSender(sender)
                    .setBody(CarText.create(msg.text))
                    .setReceivedTimeEpochMillis(timestamp)
                    .setRead(isMarkedRead || idx < capped.lastIndex || msg.isFromSelf)
                    .build()
            }
        }

        return ConversationItem.Builder()
            .setId(SUPERVISOR_CONVERSATION_ID)
            .setTitle(CarText.create(SUPERVISOR_TITLE))
            .setSelf(selfPerson)
            .setMessages(carMessages)
            .setGroupConversation(false)
            .setConversationCallback(
                object : ConversationCallback {
                    override fun onMarkAsRead() {
                        markConversationRead(SUPERVISOR_CONVERSATION_ID)
                    }

                    override fun onTextReply(replyText: String) {
                        handleSupervisorReply(replyText)
                    }
                },
            )
            .build()
    }

    private fun buildDecisionConversationItem(
        decision: CarDecisionRecord,
        readIds: Set<String>,
    ): ConversationItem {
        val itemId = decisionConversationId(decision.promptId)
        val displayTitle = decision.title.ifBlank { decision.sessionRef }
        val sender = Person.Builder()
            .setName(displayTitle)
            .setKey("ferryx-session:${decision.sessionRef}")
            .build()
        val body = CarConversationPolicy.formatDecisionBody(decision)
        val timestamp = if (decision.createdAtMs > 0L) decision.createdAtMs else System.currentTimeMillis()
        val carMessage = CarMessage.Builder()
            .setSender(sender)
            .setBody(CarText.create(body))
            .setReceivedTimeEpochMillis(timestamp)
            .setRead(itemId in readIds)
            .build()

        return ConversationItem.Builder()
            .setId(itemId)
            .setTitle(CarText.create(displayTitle))
            .setSelf(selfPerson)
            .setMessages(listOf(carMessage))
            .setGroupConversation(false)
            .setConversationCallback(
                object : ConversationCallback {
                    override fun onMarkAsRead() {
                        markConversationRead(itemId)
                    }

                    override fun onTextReply(replyText: String) {
                        handleDecisionReply(decision, replyText)
                    }
                },
            )
            .build()
    }

    private fun refreshAsync() {
        runOffMain {
            val appCtx = carContext.applicationContext
            val status = CarRustBridge.status(appCtx)
            if (!status.signedIn) {
                state = state.copy(
                    loading = false,
                    status = status,
                    messages = emptyList(),
                    decisions = emptyList(),
                )
                postInvalidate()
                return@runOffMain
            }
            val messages = CarRustBridge.listRecentMessages(
                context = appCtx,
                threadId = status.defaultThreadId,
                limit = CarConversationPolicy.MAX_CONVERSATION_MESSAGES,
            )
            val decisions = CarRustBridge.listDecisions(appCtx)
            state = state.copy(
                loading = false,
                status = status,
                messages = messages,
                decisions = CarUtteranceResolver.sortDecisions(decisions),
            )
            postInvalidate()
        }
    }

    private fun handleSupervisorReply(rawReply: String) {
        val text = rawReply.trim()
        if (text.isEmpty()) return

        runOffMain {
            val now = System.currentTimeMillis()
            val userRecord = CarMessageRecord(
                id = "local-user-${UUID.randomUUID()}",
                role = "user",
                senderName = "You",
                text = text,
                timestampMs = now,
                threadId = state.status?.defaultThreadId,
            )
            state = state.copy(
                messages = CarConversationPolicy.capConversationMessages(
                    state.messages + userRecord,
                    CarConversationPolicy.MAX_CONVERSATION_MESSAGES,
                ),
            )
            postInvalidate()

            val appCtx = carContext.applicationContext
            val outcome = CarRustBridge.sendTurn(
                context = appCtx,
                prompt = text,
                threadId = state.status?.defaultThreadId,
                locale = Locale.getDefault().toLanguageTag(),
            )
            val replyRecord = CarMessageRecord(
                id = outcome.turnId ?: "local-assistant-${UUID.randomUUID()}",
                role = "assistant",
                senderName = SUPERVISOR_TITLE,
                text = CarConversationPolicy.formatTurnReplyText(outcome),
                timestampMs = System.currentTimeMillis(),
                threadId = outcome.threadId ?: state.status?.defaultThreadId,
            )
            val updatedMessages = CarConversationPolicy.capConversationMessages(
                state.messages + replyRecord,
                CarConversationPolicy.MAX_CONVERSATION_MESSAGES,
            )
            val updatedDecisions = CarUtteranceResolver.sortDecisions(CarRustBridge.listDecisions(appCtx))
            state = state.copy(
                messages = updatedMessages,
                decisions = updatedDecisions,
                readConversationIds = state.readConversationIds - SUPERVISOR_CONVERSATION_ID,
            )
            postInvalidate()
        }
    }

    private fun handleDecisionReply(decision: CarDecisionRecord, rawReply: String) {
        val text = rawReply.trim()
        if (text.isEmpty()) return

        runOffMain {
            val appCtx = carContext.applicationContext
            val itemId = decisionConversationId(decision.promptId)
            when (val resolution = CarUtteranceResolver.resolve(text, decision.options)) {
                is UtteranceResolution.Option -> {
                    val outcome = CarRustBridge.answerDecision(
                        context = appCtx,
                        sessionRef = decision.sessionRef,
                        promptId = decision.promptId,
                        optionIndex = resolution.index,
                        screenRevision = decision.screenRevision,
                    )
                    val decisions = CarUtteranceResolver.sortDecisions(CarRustBridge.listDecisions(appCtx))
                    val choiceLabel = decision.options.getOrNull(resolution.index) ?: "#${resolution.index + 1}"
                    val ackText = if (outcome.ok) {
                        if (isKoreanLocale()) {
                            "${decision.title}: '$choiceLabel' 선택 완료."
                        } else {
                            "${decision.title}: selected '$choiceLabel'."
                        }
                    } else {
                        outcome.error ?: "Could not submit decision."
                    }
                    val ackRecord = CarMessageRecord(
                        id = "decision-ack-${UUID.randomUUID()}",
                        role = "assistant",
                        senderName = SUPERVISOR_TITLE,
                        text = ackText,
                        timestampMs = System.currentTimeMillis(),
                        threadId = state.status?.defaultThreadId,
                    )
                    state = state.copy(
                        decisions = decisions,
                        messages = CarConversationPolicy.capConversationMessages(
                            state.messages + ackRecord,
                            CarConversationPolicy.MAX_CONVERSATION_MESSAGES,
                        ),
                        readConversationIds = state.readConversationIds - SUPERVISOR_CONVERSATION_ID,
                    )
                    postInvalidate()
                }

                is UtteranceResolution.Control -> {
                    when (resolution.action) {
                        ControlAction.SKIP, ControlAction.STOP -> {
                            state = state.copy(readConversationIds = state.readConversationIds + itemId)
                            postInvalidate()
                        }
                        ControlAction.REPEAT -> {
                            state = state.copy(readConversationIds = state.readConversationIds - itemId)
                            postInvalidate()
                        }
                    }
                }

                is UtteranceResolution.Converse -> {
                    val questionText = resolution.text.ifBlank { text }
                    val outcome = CarRustBridge.sendTurn(
                        context = appCtx,
                        prompt = questionText,
                        threadId = state.status?.defaultThreadId,
                        mentions = listOf(decision.sessionRef),
                        locale = Locale.getDefault().toLanguageTag(),
                    )
                    val userRecord = CarMessageRecord(
                        id = "local-user-${UUID.randomUUID()}",
                        role = "user",
                        senderName = "You",
                        text = questionText,
                        timestampMs = System.currentTimeMillis(),
                        threadId = outcome.threadId ?: state.status?.defaultThreadId,
                    )
                    val replyRecord = CarMessageRecord(
                        id = outcome.turnId ?: "local-assistant-${UUID.randomUUID()}",
                        role = "assistant",
                        senderName = SUPERVISOR_TITLE,
                        text = CarConversationPolicy.formatTurnReplyText(outcome),
                        timestampMs = System.currentTimeMillis(),
                        threadId = outcome.threadId ?: state.status?.defaultThreadId,
                    )
                    val decisions = CarUtteranceResolver.sortDecisions(CarRustBridge.listDecisions(appCtx))
                    state = state.copy(
                        messages = CarConversationPolicy.capConversationMessages(
                            state.messages + userRecord + replyRecord,
                            CarConversationPolicy.MAX_CONVERSATION_MESSAGES,
                        ),
                        decisions = decisions,
                        readConversationIds = state.readConversationIds - SUPERVISOR_CONVERSATION_ID,
                    )
                    postInvalidate()
                }
            }
        }
    }

    private fun markConversationRead(conversationId: String) {
        state = state.copy(readConversationIds = state.readConversationIds + conversationId)
        postInvalidate()
    }

    private fun resolveListLimit(): Int = try {
        val manager = carContext.getCarService(ConstraintManager::class.java)
        manager.getContentLimit(ConstraintManager.CONTENT_LIMIT_TYPE_LIST).coerceAtLeast(1)
    } catch (_: Throwable) {
        DEFAULT_LIST_LIMIT
    }

    private fun runOffMain(block: () -> Unit) {
        if (executor.isShutdown) return
        try {
            executor.execute {
                try {
                    block()
                } catch (_: Throwable) {
                    // Never crash the Car App host from a background refresh failure.
                }
            }
        } catch (_: Throwable) {
            // Executor rejected during teardown.
        }
    }

    private fun postInvalidate() {
        mainHandler.post {
            if (lifecycle.currentState.isAtLeast(Lifecycle.State.CREATED)) {
                invalidate()
            }
        }
    }

    private fun isKoreanLocale(): Boolean =
        Locale.getDefault().language.lowercase(Locale.ROOT).startsWith("ko")

    companion object {
        private const val APP_TITLE = "Ferryx"
        private const val SUPERVISOR_TITLE = "Ferryx Supervisor"
        private const val SUPERVISOR_CONVERSATION_ID = "ferryx-supervisor-main"
        private const val SELF_PERSON_KEY = "ferryx-self"
        private const val SUPERVISOR_PERSON_KEY = "ferryx-supervisor"
        private const val DEFAULT_LIST_LIMIT = 6

        private fun decisionConversationId(promptId: String): String = "ferryx-decision:$promptId"
    }
}
