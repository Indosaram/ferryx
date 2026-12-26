package com.ferryx.mobile.auto

import android.content.Context
import java.util.UUID

/**
 * Callback interface invoked from Rust (`mobile/src-tauri/src/car_bridge/jni_android.rs`)
 * while a live voice session is active.
 */
interface LiveEventCallback {
    fun onEventJson(eventJson: String)
    fun onAudioPcm(pcm24k: ByteArray)
}

/**
 * JNI bridge to `libferryx_mobile_lib.so` for Android Auto supervisor messaging,
 * decision approvals, and live voice streaming.
 *
 * Loads the native library lazily inside [ensureNativeLoaded] rather than in a static initializer
 * so pure-JVM tests can inspect Kotlin logic without requiring `.so` libraries on the host.
 */
object CarRustBridge {
    private const val NATIVE_LIBRARY = "ferryx_mobile_lib"

    @Volatile
    private var nativeLoaded = false
    private val loadLock = Any()

    @JvmStatic
    fun ensureNativeLoaded(): Boolean {
        if (nativeLoaded) return true
        synchronized(loadLock) {
            if (nativeLoaded) return true
            return try {
                System.loadLibrary(NATIVE_LIBRARY)
                nativeLoaded = true
                true
            } catch (_: UnsatisfiedLinkError) {
                false
            } catch (_: SecurityException) {
                false
            }
        }
    }

    @JvmStatic
    external fun nativeStatus(context: Context): String

    @JvmStatic
    external fun nativeSendTurn(context: Context, requestJson: String): String

    @JvmStatic
    external fun nativeListRecentMessages(context: Context, requestJson: String): String

    @JvmStatic
    external fun nativeListDecisions(context: Context): String

    @JvmStatic
    external fun nativeAnswerDecision(context: Context, requestJson: String): String

    @JvmStatic
    external fun nativeLiveStart(context: Context, requestJson: String, callback: LiveEventCallback): String

    @JvmStatic
    external fun nativeLivePushPcm(sessionId: String, pcm: ByteArray): Int

    @JvmStatic
    external fun nativeLiveBargeIn(sessionId: String): Int

    @JvmStatic
    external fun nativeLiveStop(sessionId: String): Int

    fun status(context: Context): CarBridgeStatus {
        if (!ensureNativeLoaded()) {
            return CarBridgeStatus(signedIn = false, error = "NATIVE_LIB_UNAVAILABLE")
        }
        return try {
            CarBridgeJson.parseStatus(nativeStatus(context.applicationContext))
        } catch (t: Throwable) {
            CarBridgeStatus(signedIn = false, error = t.message ?: "STATUS_FAILED")
        }
    }

    fun listRecentMessages(
        context: Context,
        threadId: String? = null,
        limit: Int = CarConversationPolicy.MAX_CONVERSATION_MESSAGES,
    ): List<CarMessageRecord> {
        if (!ensureNativeLoaded()) return emptyList()
        val requestJson = CarBridgeJson.encodeListMessagesRequest(threadId = threadId, limit = limit)
        return try {
            CarBridgeJson.parseRecentMessages(
                nativeListRecentMessages(context.applicationContext, requestJson),
                maxItems = limit,
            )
        } catch (_: Throwable) {
            emptyList()
        }
    }

    fun listDecisions(context: Context): List<CarDecisionRecord> {
        if (!ensureNativeLoaded()) return emptyList()
        return try {
            CarBridgeJson.parseDecisions(nativeListDecisions(context.applicationContext))
        } catch (_: Throwable) {
            emptyList()
        }
    }

    fun sendTurn(
        context: Context,
        prompt: String,
        threadId: String? = null,
        mentions: List<String> = emptyList(),
        requestId: String = UUID.randomUUID().toString(),
        surface: String = "android_auto",
        locale: String? = null,
    ): CarTurnOutcome {
        if (!ensureNativeLoaded()) {
            return CarTurnOutcome(status = "error", error = "NATIVE_LIB_UNAVAILABLE")
        }
        val requestJson = CarBridgeJson.encodeSendTurnRequest(
            prompt = prompt,
            threadId = threadId,
            requestId = requestId,
            mentions = mentions,
            surface = surface,
            locale = locale,
        )
        return try {
            CarBridgeJson.parseTurnOutcome(nativeSendTurn(context.applicationContext, requestJson))
        } catch (t: Throwable) {
            CarTurnOutcome(status = "error", error = t.message ?: "SEND_TURN_FAILED")
        }
    }

    fun answerDecision(
        context: Context,
        sessionRef: String,
        promptId: String,
        optionIndex: Int,
        screenRevision: String? = null,
    ): CarAnswerDecisionOutcome {
        if (!ensureNativeLoaded()) {
            return CarAnswerDecisionOutcome(ok = false, status = "error", error = "NATIVE_LIB_UNAVAILABLE")
        }
        val requestJson = CarBridgeJson.encodeAnswerDecisionRequest(
            sessionRef = sessionRef,
            promptId = promptId,
            optionIndex = optionIndex,
            screenRevision = screenRevision,
        )
        return try {
            CarBridgeJson.parseAnswerDecisionOutcome(
                nativeAnswerDecision(context.applicationContext, requestJson),
            )
        } catch (t: Throwable) {
            CarAnswerDecisionOutcome(ok = false, status = "error", error = t.message ?: "ANSWER_DECISION_FAILED")
        }
    }

    fun liveStart(
        context: Context,
        requestJson: String,
        callback: LiveEventCallback,
    ): CarLiveStartOutcome {
        if (!ensureNativeLoaded()) {
            return CarLiveStartOutcome(ok = false, error = "NATIVE_LIB_UNAVAILABLE")
        }
        return try {
            CarBridgeJson.parseLiveStartOutcome(
                nativeLiveStart(context.applicationContext, requestJson, callback),
            )
        } catch (t: Throwable) {
            CarLiveStartOutcome(ok = false, error = t.message ?: "LIVE_START_FAILED")
        }
    }

    fun livePushPcm(sessionId: String, pcm: ByteArray): Int {
        if (!ensureNativeLoaded()) return -1
        return try {
            nativeLivePushPcm(sessionId, pcm)
        } catch (_: Throwable) {
            -1
        }
    }

    fun liveBargeIn(sessionId: String): Int {
        if (!ensureNativeLoaded()) return -1
        return try {
            nativeLiveBargeIn(sessionId)
        } catch (_: Throwable) {
            -1
        }
    }

    fun liveStop(sessionId: String): Int {
        if (!ensureNativeLoaded()) return -1
        return try {
            nativeLiveStop(sessionId)
        } catch (_: Throwable) {
            -1
        }
    }
}
