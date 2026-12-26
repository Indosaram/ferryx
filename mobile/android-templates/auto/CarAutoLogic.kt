package com.ferryx.mobile.auto

import java.net.URLDecoder
import java.nio.charset.StandardCharsets
import java.util.Locale

/**
 * Pure-JVM models, JSON codec, Korean + English utterance resolver, and Android Auto
 * conversation policy shared by [CarRustBridge], [SupervisorConversationScreen],
 * [AutoReplyReceiver], and [LiveVoiceForegroundService].
 *
 * Keeps zero `android.*` or `org.json.*` imports so `CarAutoTest.kt` runs standalone on the JVM.
 */
data class CarBridgeStatus(
    val signedIn: Boolean,
    val baseUrl: String? = null,
    val activeHostId: String? = null,
    val activeHostLabel: String? = null,
    val defaultThreadId: String? = null,
    val liveVoiceAvailable: Boolean = false,
    val liveVoiceProvider: String? = null,
    val pendingDecisionCount: Int = 0,
    val error: String? = null,
)

data class CarMessageRecord(
    val id: String,
    val role: String,
    val senderName: String,
    val text: String,
    val timestampMs: Long,
    val threadId: String? = null,
) {
    val isFromSelf: Boolean
        get() = role.equals("user", ignoreCase = true) || role.equals("self", ignoreCase = true)
}

data class CarDecisionRecord(
    val sessionRef: String,
    val title: String,
    val kind: String,
    val question: String,
    val command: String? = null,
    val promptId: String,
    val screenRevision: String? = null,
    val options: List<String> = emptyList(),
    val createdAtMs: Long = 0L,
    val recommendedIndex: Int? = null,
    val reason: String? = null,
)

data class CarTurnOutcome(
    val status: String,
    val replyText: String? = null,
    val threadId: String? = null,
    val turnId: String? = null,
    val error: String? = null,
    val holderLabel: String? = null,
) {
    val isOk: Boolean
        get() = status == "completed" || status == "queued" || status == "running"
}

data class CarAnswerDecisionOutcome(
    val ok: Boolean,
    val status: String,
    val error: String? = null,
)

data class CarLiveStartOutcome(
    val ok: Boolean,
    val sessionId: String? = null,
    val provider: String? = null,
    val sampleRateInHz: Int = 16_000,
    val sampleRateOutHz: Int = 24_000,
    val pendingDecisionCount: Int = 0,
    val error: String? = null,
)

enum class ControlAction {
    REPEAT,
    SKIP,
    STOP,
}

sealed class UtteranceResolution {
    data class Option(val index: Int) : UtteranceResolution()
    data class Control(val action: ControlAction) : UtteranceResolution()
    data class Converse(val text: String) : UtteranceResolution()
}

/**
 * Korean + English voice reply resolver for pending decision conversations.
 *
 * Strictly avoids guessing on ambiguous prompts (e.g., multiple affirmative options like
 * `["Allow once", "Allow always", "Deny"]` or non-binary choices like `["Postgres", "SQLite"]`),
 * falling back to [UtteranceResolution.Converse] so the utterance goes to the supervisor instead
 * of approving blindly.
 */
object CarUtteranceResolver {
    private val repeatWords: Set<String> = setOf(
        "again", "repeat", "say again", "pardon",
        "다시", "다시 말해", "다시 말해줘", "다시 읽어", "다시 읽어줘", "뭐라고",
    )

    private val skipWords: Set<String> = setOf(
        "skip", "next", "not now", "later", "pass",
        "넘겨", "넘어가", "스킵", "다음", "나중에", "패스", "일단 넘겨",
    )

    private val stopWords: Set<String> = setOf(
        "stop", "never mind", "nevermind", "cancel", "quit",
        "그만", "중지", "멈춰", "취소", "됐어",
    )

    private val affirmativeUtterances: Set<String> = setOf(
        "approve", "approved", "allow", "yes", "yeah", "yep", "accept", "confirm",
        "proceed", "ok", "okay", "sure", "go ahead", "grant", "permit", "do it",
        "승인", "승인해", "승인해줘", "승인합니다",
        "허용", "허용해", "허용해줘", "허용합니다", "허가",
        "네", "예", "응", "좋아", "좋아요", "그래",
        "진행", "진행해", "진행해줘", "오케이", "확인", "동의", "해줘",
    )

    private val negativeUtterances: Set<String> = setOf(
        "deny", "denied", "reject", "rejected", "no", "nope", "decline", "refuse",
        "disallow", "block", "dont", "don t", "do not",
        "거절", "거절해", "거절해줘", "거절합니다",
        "거부", "거부해", "거부해줘", "거부합니다",
        "아니", "아니오", "아니요", "안돼", "안 돼",
        "하지마", "하지 마", "막아", "불허", "반대", "싫어",
    )

    private val affirmativeOptionRoots: Set<String> = setOf(
        "approve", "approved", "allow", "yes", "accept", "confirm", "proceed", "grant", "permit", "ok",
        "승인", "허용", "허가", "예", "네", "확인", "진행", "동의",
    )

    private val negativeOptionRoots: Set<String> = setOf(
        "deny", "denied", "reject", "rejected", "no", "decline", "refuse", "disallow", "block", "abort", "cancel",
        "거절", "거부", "불허", "아니", "아니오", "아니요", "취소", "중단", "차단",
    )

    private val negationModifiers: Set<String> = setOf(
        "not", "dont", "do", "never", "cannot", "cant", "no", "without",
        "안", "안함", "않", "않음", "하지", "말", "금지", "불가", "안돼",
    )

    fun normalize(raw: String): String {
        val lower = raw.lowercase(Locale.ROOT)
        val sb = StringBuilder(lower.length)
        for (ch in lower) {
            when {
                Character.isLetterOrDigit(ch) -> sb.append(ch)
                ch.isWhitespace() || ch == '-' || ch == '/' || ch == '_' -> sb.append(' ')
                else -> Unit
            }
        }
        return sb.toString()
            .trim()
            .split(Regex("\\s+"))
            .filter { it.isNotEmpty() }
            .joinToString(" ")
    }

    fun resolve(raw: String, options: List<String>): UtteranceResolution {
        val trimmed = raw.trim()
        val normalized = normalize(trimmed)
        if (normalized.isEmpty()) {
            return UtteranceResolution.Converse("")
        }

        val normalizedOptions = options.map(::normalize)

        // 1. Exact option label match always wins when unique.
        val exactOptionMatches = normalizedOptions.mapIndexedNotNull { idx, label ->
            if (label.isNotEmpty() && label == normalized) idx else null
        }
        if (exactOptionMatches.size == 1) {
            return UtteranceResolution.Option(exactOptionMatches[0])
        }

        // 2. Control utterances (repeat / skip / stop).
        if (normalized in repeatWords) return UtteranceResolution.Control(ControlAction.REPEAT)
        if (normalized in skipWords) return UtteranceResolution.Control(ControlAction.SKIP)
        if (normalized in stopWords) return UtteranceResolution.Control(ControlAction.STOP)

        // 3. Polarity matching against option labels — never guesses if 0 or >1 options match.
        if (normalized in affirmativeUtterances) {
            val idx = matchOptionFamily(
                positiveRoots = affirmativeOptionRoots,
                oppositeRoots = negativeOptionRoots,
                normalizedOptions = normalizedOptions,
                checkNegationModifiers = true,
            )
            if (idx != null) return UtteranceResolution.Option(idx)
        } else if (normalized in negativeUtterances) {
            val idx = matchOptionFamily(
                positiveRoots = negativeOptionRoots,
                oppositeRoots = affirmativeOptionRoots,
                normalizedOptions = normalizedOptions,
                checkNegationModifiers = false,
            )
            if (idx != null) return UtteranceResolution.Option(idx)
        }

        // 4. Anything ambiguous or conversational goes to the supervisor.
        return UtteranceResolution.Converse(trimmed)
    }

    private fun matchOptionFamily(
        positiveRoots: Set<String>,
        oppositeRoots: Set<String>,
        normalizedOptions: List<String>,
        checkNegationModifiers: Boolean,
    ): Int? {
        if (normalizedOptions.isEmpty()) return null

        val exactMatches = normalizedOptions.mapIndexedNotNull { idx, label ->
            if (label.isNotEmpty() && label in positiveRoots) idx else null
        }
        if (exactMatches.size == 1) return exactMatches[0]
        if (exactMatches.size > 1) return null

        val tokenMatches = normalizedOptions.mapIndexedNotNull { idx, label ->
            if (label.isEmpty()) return@mapIndexedNotNull null
            val tokens = label.split(' ').filter { it.isNotEmpty() }
            val hasPositive = tokens.any { tokenMatchesRoot(it, positiveRoots) }
            if (!hasPositive) return@mapIndexedNotNull null
            val hasOpposite = tokens.any { tokenMatchesRoot(it, oppositeRoots) }
            if (hasOpposite) return@mapIndexedNotNull null
            if (checkNegationModifiers && tokens.any { it in negationModifiers }) {
                return@mapIndexedNotNull null
            }
            idx
        }
        if (tokenMatches.size == 1) return tokenMatches[0]
        return null
    }

    private fun tokenMatchesRoot(token: String, roots: Set<String>): Boolean {
        if (token in roots) return true
        // Support Korean inflected option labels like "허용하기", "승인함", "거절하기".
        return roots.any { root ->
            root.length >= 2 && root[0].code >= 0xAC00 && token.startsWith(root)
        }
    }

    fun riskRank(kind: String): Int = when (kind.trim().lowercase(Locale.ROOT)) {
        "permission" -> 0
        "approval" -> 1
        "question" -> 2
        else -> 3
    }

    fun sortDecisions(decisions: List<CarDecisionRecord>): List<CarDecisionRecord> =
        decisions.sortedWith(
            compareBy<CarDecisionRecord>(
                { riskRank(it.kind) },
                { it.title.lowercase(Locale.ROOT) },
                { it.sessionRef },
            ),
        )
}

object CarConversationPolicy {
    const val MAX_CONVERSATION_MESSAGES = 6
    const val WELCOME_KO = "말씀하시면 수퍼바이저에게 전달됩니다."
    const val WELCOME_EN = "Reply by voice to talk to your supervisor."

    fun welcomeMessage(languageTag: String = "en"): String =
        if (languageTag.lowercase(Locale.ROOT).startsWith("ko")) WELCOME_KO else WELCOME_EN

    /**
     * Caps conversation history to [maxItems] (default 6) in chronological order (oldest -> newest).
     * Automatically normalizes reverse-chronological feeds when timestamps are descending.
     */
    fun capConversationMessages(
        messages: List<CarMessageRecord>,
        maxItems: Int = MAX_CONVERSATION_MESSAGES,
    ): List<CarMessageRecord> {
        val nonBlank = messages.filter { it.text.isNotBlank() }
        if (nonBlank.isEmpty()) return emptyList()
        val ordered = if (
            nonBlank.size >= 2 &&
            nonBlank.all { it.timestampMs > 0L } &&
            nonBlank.first().timestampMs > nonBlank.last().timestampMs
        ) {
            nonBlank.reversed()
        } else {
            nonBlank
        }
        return ordered.takeLast(maxItems.coerceAtLeast(1))
    }

    fun formatDecisionBody(decision: CarDecisionRecord): String {
        val parts = mutableListOf<String>()
        val cleanCommand = decision.command?.trim().orEmpty()
        val cleanQuestion = decision.question.trim()
        if (cleanCommand.isNotEmpty() && !cleanQuestion.contains(cleanCommand)) {
            parts.add("Command: $cleanCommand")
        }
        if (cleanQuestion.isNotEmpty()) {
            parts.add(cleanQuestion)
        }
        if (decision.options.isNotEmpty()) {
            parts.add("Options: ${decision.options.joinToString(" / ")}")
        }
        return parts.joinToString("\n").ifBlank { decision.title.ifBlank { decision.sessionRef } }
    }

    fun formatTurnReplyText(outcome: CarTurnOutcome): String {
        val text = outcome.replyText?.trim().orEmpty()
        if (text.isNotEmpty()) return text
        return when (outcome.status.lowercase(Locale.ROOT)) {
            "queued" -> "Queued. Your supervisor will run this when your host is reachable."
            "running" -> "Your supervisor is working on it. The reply will arrive shortly."
            "standby" -> "Your supervisor runs on ${outcome.holderLabel ?: "another computer"}."
            else -> outcome.error?.takeIf { it.isNotBlank() }
                ?: "Your supervisor could not answer right now."
        }
    }

    fun isSupervisorOrDecisionAlert(
        deepLink: String,
        kind: String? = null,
        state: String? = null,
        type: String? = null,
    ): Boolean {
        val trimmedLink = deepLink.trim()
        if (
            trimmedLink.startsWith("/?panel=decision") ||
            trimmedLink.startsWith("/?panel=chat") ||
            trimmedLink.startsWith("/#/supervisor")
        ) {
            return true
        }
        val normalizedKind = kind?.trim()?.lowercase(Locale.ROOT).orEmpty()
        if (normalizedKind in setOf("decision", "approval", "permission", "supervisor", "supervisor_chat", "chat")) {
            return true
        }
        val normalizedState = state?.trim()?.lowercase(Locale.ROOT).orEmpty()
        if (normalizedState in setOf("decision", "waiting_decision", "supervisor", "chat")) {
            return true
        }
        val normalizedType = type?.trim()?.lowercase(Locale.ROOT).orEmpty()
        if (normalizedType in setOf("supervisorchat", "supervisordecision", "supervisor_chat", "supervisor_decision", "decision")) {
            return true
        }
        return false
    }

    fun extractDecisionSessionRef(deepLink: String): String? {
        val trimmed = deepLink.trim()
        if (!trimmed.startsWith("/?panel=decision") && !trimmed.startsWith("/#/supervisor")) {
            return null
        }
        return extractQueryParam(trimmed, "session")?.takeIf { it.isNotBlank() }
    }

    fun extractChatThreadId(deepLink: String): String? {
        val trimmed = deepLink.trim()
        if (!trimmed.startsWith("/?panel=chat")) return null
        return extractQueryParam(trimmed, "thread")?.takeIf { it.isNotBlank() }
    }

    private fun extractQueryParam(url: String, key: String): String? {
        val qIdx = url.indexOf('?')
        if (qIdx < 0 || qIdx + 1 >= url.length) return null
        val query = url.substring(qIdx + 1)
        for (pair in query.split('&')) {
            val eqIdx = pair.indexOf('=')
            if (eqIdx <= 0) continue
            val k = pair.substring(0, eqIdx)
            if (k == key) {
                val rawVal = pair.substring(eqIdx + 1)
                return try {
                    URLDecoder.decode(rawVal, StandardCharsets.UTF_8.name())
                } catch (_: Exception) {
                    rawVal
                }
            }
        }
        return null
    }
}

/**
 * Pure-JVM JSON serializer & parser for [CarRustBridge] payloads.
 * Accepts both camelCase and snake_case keys and optional `data` wrapper envelopes.
 */
object CarBridgeJson {
    fun encodeSendTurnRequest(
        prompt: String,
        threadId: String? = null,
        requestId: String? = null,
        mentions: List<String> = emptyList(),
        surface: String = "android_auto",
        locale: String? = null,
    ): String {
        val fields = linkedMapOf<String, Any?>("prompt" to prompt, "surface" to surface)
        if (!threadId.isNullOrBlank()) fields["threadId"] = threadId
        if (!requestId.isNullOrBlank()) fields["requestId"] = requestId
        if (mentions.isNotEmpty()) fields["mentions"] = mentions
        if (!locale.isNullOrBlank()) fields["locale"] = locale
        return writeValue(fields)
    }

    fun encodeListMessagesRequest(
        threadId: String? = null,
        limit: Int = CarConversationPolicy.MAX_CONVERSATION_MESSAGES,
    ): String {
        val fields = linkedMapOf<String, Any?>("limit" to limit.coerceAtLeast(1))
        if (!threadId.isNullOrBlank()) fields["threadId"] = threadId
        return writeValue(fields)
    }

    fun encodeAnswerDecisionRequest(
        sessionRef: String,
        promptId: String,
        optionIndex: Int,
        screenRevision: String? = null,
    ): String {
        val fields = linkedMapOf<String, Any?>(
            "sessionRef" to sessionRef,
            "promptId" to promptId,
            "optionIndex" to optionIndex,
        )
        if (!screenRevision.isNullOrBlank()) fields["screenRevision"] = screenRevision
        return writeValue(fields)
    }

    fun encodeLiveStartRequest(
        provider: String? = null,
        transport: String = "pcm_ws",
        threadId: String? = null,
        threadTitle: String? = null,
        voice: String? = null,
        model: String? = null,
        locale: String? = null,
        includePendingDecisions: Boolean = true,
    ): String {
        val fields = linkedMapOf<String, Any?>(
            "transport" to transport,
            "includePendingDecisions" to includePendingDecisions,
        )
        if (!provider.isNullOrBlank()) fields["provider"] = provider
        if (!threadId.isNullOrBlank()) fields["threadId"] = threadId
        if (!threadTitle.isNullOrBlank()) fields["threadTitle"] = threadTitle
        if (!voice.isNullOrBlank()) fields["voice"] = voice
        if (!model.isNullOrBlank()) fields["model"] = model
        if (!locale.isNullOrBlank()) fields["locale"] = locale
        return writeValue(fields)
    }

    fun parseStatus(rawJson: String): CarBridgeStatus {
        val root = parseObjectOrNull(rawJson)
            ?: return CarBridgeStatus(signedIn = false, error = "INVALID_STATUS_JSON")
        val obj = unwrapData(root)
        val err = extractError(root) ?: extractError(obj)
        return CarBridgeStatus(
            signedIn = obj.boolAny("signedIn", "signed_in", "authenticated") ?: false,
            baseUrl = obj.stringAny("baseUrl", "base_url", "baseURL"),
            activeHostId = obj.stringAny("activeHostId", "active_host_id", "hostId", "host_id"),
            activeHostLabel = obj.stringAny("activeHostLabel", "active_host_label", "hostLabel", "host_label"),
            defaultThreadId = obj.stringAny("defaultThreadId", "default_thread_id", "threadId", "thread_id"),
            liveVoiceAvailable = obj.boolAny("liveVoiceAvailable", "live_voice_available") ?: false,
            liveVoiceProvider = obj.stringAny("liveVoiceProvider", "live_voice_provider", "defaultProvider", "default_provider"),
            pendingDecisionCount = obj.intAny("pendingDecisionCount", "pending_decision_count") ?: 0,
            error = err,
        )
    }

    fun parseRecentMessages(
        rawJson: String,
        maxItems: Int = CarConversationPolicy.MAX_CONVERSATION_MESSAGES,
    ): List<CarMessageRecord> {
        val parsed = parseValueOrNull(rawJson) ?: return emptyList()
        val list: List<*> = when (parsed) {
            is List<*> -> parsed
            is Map<*, *> -> {
                val obj = unwrapData(asStringMap(parsed))
                (obj["messages"] as? List<*>)
                    ?: (obj["turns"] as? List<*>)
                    ?: (obj["items"] as? List<*>)
                    ?: emptyList<Any>()
            }
            else -> emptyList<Any>()
        }
        val records = list.mapIndexedNotNull { idx, item ->
            val m = item as? Map<*, *> ?: return@mapIndexedNotNull null
            val map = asStringMap(m)
            val text = map.stringAny("text", "content", "body")?.trim().orEmpty()
            if (text.isEmpty()) return@mapIndexedNotNull null
            val role = map.stringAny("role", "senderRole", "sender_role") ?: "assistant"
            val isSelf = role.equals("user", ignoreCase = true) || role.equals("self", ignoreCase = true)
            val senderName = map.stringAny("senderName", "sender_name", "author")
                ?: if (isSelf) "You" else "Ferryx Supervisor"
            val id = map.stringAny("id", "turnId", "turn_id", "messageId", "message_id")
                ?: "msg-$idx"
            val ts = map.longAny("timestampMs", "timestamp_ms", "createdAtMs", "created_at_ms", "receivedTimeEpochMillis")
                ?: 0L
            CarMessageRecord(
                id = id,
                role = role,
                senderName = senderName,
                text = text,
                timestampMs = ts,
                threadId = map.stringAny("threadId", "thread_id"),
            )
        }
        return CarConversationPolicy.capConversationMessages(records, maxItems)
    }

    fun parseDecisions(rawJson: String): List<CarDecisionRecord> {
        val parsed = parseValueOrNull(rawJson) ?: return emptyList()
        val list: List<*> = when (parsed) {
            is List<*> -> parsed
            is Map<*, *> -> {
                val obj = unwrapData(asStringMap(parsed))
                (obj["decisions"] as? List<*>)
                    ?: (obj["items"] as? List<*>)
                    ?: emptyList<Any>()
            }
            else -> emptyList<Any>()
        }
        val records = list.mapNotNull { item ->
            val rawMap = item as? Map<*, *> ?: return@mapNotNull null
            val map = asStringMap(rawMap)
            val nestedPrompt = (map["prompt"] as? Map<*, *>)?.let(::asStringMap)
            val sessionRef = map.stringAny("sessionRef", "session_ref") ?: return@mapNotNull null
            val promptId = map.stringAny("promptId", "prompt_id")
                ?: nestedPrompt?.stringAny("promptId", "prompt_id")
                ?: return@mapNotNull null
            val title = map.stringAny("title", "sessionTitle", "session_title")
                ?.takeIf { it.isNotBlank() }
                ?: sessionRef
            val kind = map.stringAny("kind")
                ?: nestedPrompt?.stringAny("kind")
                ?: "question"
            val question = map.stringAny("question")
                ?: nestedPrompt?.stringAny("question")
                ?: ""
            val command = map.stringAny("command")
                ?: nestedPrompt?.stringAny("command")
            val screenRevision = map.stringAny("screenRevision", "screen_revision")
                ?: nestedPrompt?.stringAny("screenRevision", "screen_revision")
            val optionsRaw = (map["options"] as? List<*>)
                ?: (nestedPrompt?.get("options") as? List<*>)
                ?: emptyList<Any>()
            val options = optionsRaw.mapNotNull { it?.toString()?.trim()?.takeIf(String::isNotEmpty) }
            val createdAtMs = map.longAny("createdAtMs", "created_at_ms") ?: 0L
            val recommendedIndex = map.intAny("recommendedIndex", "recommended_index")
            val reason = map.stringAny("reason")
            CarDecisionRecord(
                sessionRef = sessionRef,
                title = title,
                kind = kind,
                question = question,
                command = command,
                promptId = promptId,
                screenRevision = screenRevision,
                options = options,
                createdAtMs = createdAtMs,
                recommendedIndex = recommendedIndex,
                reason = reason,
            )
        }
        return CarUtteranceResolver.sortDecisions(records)
    }

    fun parseTurnOutcome(rawJson: String): CarTurnOutcome {
        val root = parseObjectOrNull(rawJson)
            ?: return CarTurnOutcome(status = "error", error = "INVALID_TURN_JSON")
        val obj = unwrapData(root)
        val err = extractError(root) ?: extractError(obj)
        val assistantTurn = (obj["assistantTurn"] as? Map<*, *>)?.let(::asStringMap)
            ?: (obj["assistant_turn"] as? Map<*, *>)?.let(::asStringMap)
        val replyText = obj.stringAny("replyText", "reply_text", "reply", "text", "content")
            ?: assistantTurn?.stringAny("content", "text")
        val rawStatus = obj.stringAny("status")
            ?: if (err != null) "error" else if (replyText != null) "completed" else "error"
        val errMap = (root["error"] as? Map<*, *>)?.let(::asStringMap)
            ?: (obj["error"] as? Map<*, *>)?.let(::asStringMap)
        val errDetails = (errMap?.get("details") as? Map<*, *>)?.let(::asStringMap)
        val errCode = errMap?.stringAny("code")
        val normalizedStatus = if (errCode == "SUPERVISOR_STANDBY") "standby" else rawStatus.lowercase(Locale.ROOT)
        val holderLabel = obj.stringAny("holderLabel", "holder_label")
            ?: errDetails?.stringAny("holderLabel", "holder_label")
        return CarTurnOutcome(
            status = normalizedStatus,
            replyText = replyText,
            threadId = obj.stringAny("threadId", "thread_id"),
            turnId = obj.stringAny("turnId", "turn_id") ?: assistantTurn?.stringAny("turnId", "turn_id", "id"),
            error = err,
            holderLabel = holderLabel,
        )
    }

    fun parseAnswerDecisionOutcome(rawJson: String): CarAnswerDecisionOutcome {
        val root = parseObjectOrNull(rawJson)
            ?: return CarAnswerDecisionOutcome(ok = false, status = "error", error = "INVALID_ANSWER_JSON")
        val obj = unwrapData(root)
        val err = extractError(root) ?: extractError(obj)
        val ok = obj.boolAny("ok", "answered", "accepted")
            ?: root.boolAny("ok")
            ?: (err == null)
        val status = obj.stringAny("status") ?: if (ok) "answered" else "error"
        return CarAnswerDecisionOutcome(ok = ok && err == null, status = status, error = err)
    }

    fun parseLiveStartOutcome(rawJson: String): CarLiveStartOutcome {
        val root = parseObjectOrNull(rawJson)
            ?: return CarLiveStartOutcome(ok = false, error = "INVALID_LIVE_START_JSON")
        val obj = unwrapData(root)
        val err = extractError(root) ?: extractError(obj)
        val sessionId = obj.stringAny("sessionId", "session_id")
        val ok = (obj.boolAny("ok") ?: root.boolAny("ok") ?: (err == null)) && !sessionId.isNullOrBlank()
        return CarLiveStartOutcome(
            ok = ok,
            sessionId = sessionId,
            provider = obj.stringAny("provider"),
            sampleRateInHz = obj.intAny("sampleRateInHz", "sample_rate_in_hz") ?: 16_000,
            sampleRateOutHz = obj.intAny("sampleRateOutHz", "sample_rate_out_hz") ?: 24_000,
            pendingDecisionCount = obj.intAny("pendingDecisionCount", "pending_decision_count") ?: 0,
            error = err ?: if (!ok) "LIVE_START_FAILED" else null,
        )
    }

    fun extractLiveEventType(eventJson: String): String? =
        parseObjectOrNull(eventJson)?.stringAny("type")

    fun extractLiveEventState(eventJson: String): String? =
        parseObjectOrNull(eventJson)?.stringAny("state")

    fun extractLiveEventMessage(eventJson: String): String? {
        val obj = parseObjectOrNull(eventJson) ?: return null
        return obj.stringAny("message", "reason", "summary")
    }

    private fun unwrapData(root: Map<String, Any?>): Map<String, Any?> {
        val data = root["data"] as? Map<*, *>
        return if (data != null) asStringMap(data) else root
    }

    private fun extractError(map: Map<String, Any?>): String? {
        val errVal = map["error"] ?: return null
        return when (errVal) {
            is String -> errVal.takeIf { it.isNotBlank() }
            is Map<*, *> -> {
                val em = asStringMap(errVal)
                em.stringAny("message", "code")
            }
            else -> errVal.toString().takeIf { it.isNotBlank() }
        }
    }

    private fun Map<String, Any?>.stringAny(vararg keys: String): String? {
        for (k in keys) {
            val v = this[k]
            if (v is String) return v
        }
        return null
    }

    private fun Map<String, Any?>.boolAny(vararg keys: String): Boolean? {
        for (k in keys) {
            val v = this[k]
            if (v is Boolean) return v
        }
        return null
    }

    private fun Map<String, Any?>.intAny(vararg keys: String): Int? {
        for (k in keys) {
            val v = this[k]
            if (v is Number) return v.toInt()
        }
        return null
    }

    private fun Map<String, Any?>.longAny(vararg keys: String): Long? {
        for (k in keys) {
            val v = this[k]
            if (v is Number) return v.toLong()
        }
        return null
    }

    private fun asStringMap(raw: Map<*, *>): Map<String, Any?> {
        val out = linkedMapOf<String, Any?>()
        for ((k, v) in raw) {
            if (k is String) out[k] = v
        }
        return out
    }

    private fun parseObjectOrNull(rawJson: String): Map<String, Any?>? {
        val v = parseValueOrNull(rawJson) as? Map<*, *> ?: return null
        return asStringMap(v)
    }

    internal fun parseValueOrNull(rawJson: String): Any? = try {
        val parser = JsonReader(rawJson)
        val value = parser.parseValue()
        parser.expectEnd()
        value
    } catch (_: Exception) {
        null
    }

    private fun writeValue(value: Any?): String = when (value) {
        null -> "null"
        is Boolean -> if (value) "true" else "false"
        is Number -> value.toString()
        is String -> writeString(value)
        is List<*> -> value.joinToString(prefix = "[", postfix = "]") { writeValue(it) }
        is Map<*, *> -> value.entries.joinToString(prefix = "{", postfix = "}") { (k, v) ->
            "${writeString(k.toString())}:${writeValue(v)}"
        }
        else -> writeString(value.toString())
    }

    private fun writeString(s: String): String {
        val sb = StringBuilder(s.length + 2)
        sb.append('"')
        for (ch in s) {
            when (ch) {
                '"' -> sb.append("\\\"")
                '\\' -> sb.append("\\\\")
                '\b' -> sb.append("\\b")
                '\u000C' -> sb.append("\\f")
                '\n' -> sb.append("\\n")
                '\r' -> sb.append("\\r")
                '\t' -> sb.append("\\t")
                else -> if (ch.code < 0x20) {
                    sb.append(String.format(Locale.ROOT, "\\u%04x", ch.code))
                } else {
                    sb.append(ch)
                }
            }
        }
        sb.append('"')
        return sb.toString()
    }

    private class JsonReader(private val src: String) {
        private var pos = 0

        fun parseValue(): Any? {
            skipWs()
            if (pos >= src.length) throw IllegalArgumentException("Unexpected EOF")
            return when (src[pos]) {
                '{' -> parseObject()
                '[' -> parseArray()
                '"' -> parseString()
                't', 'f' -> parseBoolean()
                'n' -> parseNull()
                else -> parseNumber()
            }
        }

        fun expectEnd() {
            skipWs()
            if (pos != src.length) throw IllegalArgumentException("Trailing characters at $pos")
        }

        private fun skipWs() {
            while (pos < src.length && src[pos].isWhitespace()) pos++
        }

        private fun parseObject(): Map<String, Any?> {
            pos++ // '{'
            val map = linkedMapOf<String, Any?>()
            skipWs()
            if (pos < src.length && src[pos] == '}') {
                pos++
                return map
            }
            while (true) {
                skipWs()
                if (pos >= src.length || src[pos] != '"') throw IllegalArgumentException("Expected key string at $pos")
                val key = parseString()
                skipWs()
                if (pos >= src.length || src[pos] != ':') throw IllegalArgumentException("Expected ':' at $pos")
                pos++
                map[key] = parseValue()
                skipWs()
                if (pos >= src.length) throw IllegalArgumentException("Unterminated object")
                when (src[pos]) {
                    ',' -> pos++
                    '}' -> {
                        pos++
                        return map
                    }
                    else -> throw IllegalArgumentException("Expected ',' or '}' at $pos")
                }
            }
        }

        private fun parseArray(): List<Any?> {
            pos++ // '['
            val list = mutableListOf<Any?>()
            skipWs()
            if (pos < src.length && src[pos] == ']') {
                pos++
                return list
            }
            while (true) {
                list.add(parseValue())
                skipWs()
                if (pos >= src.length) throw IllegalArgumentException("Unterminated array")
                when (src[pos]) {
                    ',' -> pos++
                    ']' -> {
                        pos++
                        return list
                    }
                    else -> throw IllegalArgumentException("Expected ',' or ']' at $pos")
                }
            }
        }

        private fun parseString(): String {
            pos++ // '"'
            val sb = StringBuilder()
            while (pos < src.length) {
                val ch = src[pos++]
                if (ch == '"') return sb.toString()
                if (ch == '\\') {
                    if (pos >= src.length) throw IllegalArgumentException("Unterminated escape")
                    when (val esc = src[pos++]) {
                        '"', '\\', '/' -> sb.append(esc)
                        'b' -> sb.append('\b')
                        'f' -> sb.append('\u000C')
                        'n' -> sb.append('\n')
                        'r' -> sb.append('\r')
                        't' -> sb.append('\t')
                        'u' -> {
                            if (pos + 4 > src.length) throw IllegalArgumentException("Short unicode escape")
                            val hex = src.substring(pos, pos + 4)
                            pos += 4
                            sb.append(hex.toInt(16).toChar())
                        }
                        else -> throw IllegalArgumentException("Invalid escape \\$esc")
                    }
                } else {
                    sb.append(ch)
                }
            }
            throw IllegalArgumentException("Unterminated string")
        }

        private fun parseBoolean(): Boolean = when {
            src.startsWith("true", pos) -> {
                pos += 4
                true
            }
            src.startsWith("false", pos) -> {
                pos += 5
                false
            }
            else -> throw IllegalArgumentException("Invalid boolean at $pos")
        }

        private fun parseNull(): Any? {
            if (!src.startsWith("null", pos)) throw IllegalArgumentException("Invalid null at $pos")
            pos += 4
            return null
        }

        private fun parseNumber(): Number {
            val start = pos
            while (pos < src.length && (src[pos].isDigit() || src[pos] in "-+.eE")) pos++
            if (pos == start) throw IllegalArgumentException("Expected number at $pos")
            val raw = src.substring(start, pos)
            return if (raw.contains('.') || raw.contains('e') || raw.contains('E')) {
                raw.toDouble()
            } else {
                raw.toLong()
            }
        }
    }
}
