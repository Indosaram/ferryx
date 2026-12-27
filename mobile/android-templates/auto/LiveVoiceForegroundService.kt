package com.ferryx.mobile.auto

import android.Manifest
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.PackageManager
import android.content.pm.ServiceInfo
import android.os.Build
import android.os.IBinder
import androidx.core.app.NotificationCompat
import androidx.core.app.ServiceCompat
import androidx.core.content.ContextCompat
import java.util.concurrent.ExecutorService
import java.util.concurrent.Executors
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicReference

/**
 * Foreground microphone service (`foregroundServiceType="microphone"`) that owns an active
 * Ferryx Live Voice V2 session (`CarRustBridge.nativeLiveStart` + [AndroidLiveVoiceAudioEngine]
 * + [AndroidLiveVoiceAudioRouter]).
 *
 * Keeping the session in a foreground service ensures GPT Live / Gemini Live continues smoothly
 * over car Bluetooth when the phone screen locks or the user switches to Google Maps.
 *
 * Exposes `@JvmStatic` [start], [stop], [bargeIn], and [setMuted] entry points callable from
 * Rust JNI (`native_live_audio_*` Tauri commands).
 */
class LiveVoiceForegroundService : Service() {
    private val worker: ExecutorService = Executors.newSingleThreadExecutor { runnable ->
        Thread(runnable, "ferryx-live-voice-svc").apply { isDaemon = true }
    }

    private lateinit var audioRouter: AndroidLiveVoiceAudioRouter
    private val audioEngine = AndroidLiveVoiceAudioEngine()

    override fun onCreate() {
        super.onCreate()
        audioRouter = AndroidLiveVoiceAudioRouter(
            context = applicationContext,
            onAudioFocusLost = {
                worker.execute { audioEngine.cutPlayback() }
            },
        )
        activeServiceRef.set(this)
    }

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        when (intent?.action) {
            ACTION_START -> {
                val requestJson = intent.getStringExtra(EXTRA_REQUEST_JSON).orEmpty().ifBlank { "{}" }
                enterForeground("Connecting to Ferryx Live Voice...")
                worker.execute { startSessionInternal(requestJson) }
            }

            ACTION_STOP -> {
                worker.execute {
                    stopSessionInternal()
                    stopForegroundAndSelf()
                }
            }

            ACTION_BARGE_IN -> {
                audioEngine.cutPlayback()
                val sessionId = activeSessionIdRef.get()
                if (!sessionId.isNullOrBlank()) {
                    worker.execute { CarRustBridge.liveBargeIn(sessionId) }
                }
            }

            ACTION_SET_MUTED -> {
                val muted = intent.getBooleanExtra(EXTRA_MUTED, false)
                applyMutedInternal(muted)
            }

            else -> {
                if (!sessionActiveFlag.get()) {
                    stopForegroundAndSelf()
                }
            }
        }
        return START_NOT_STICKY
    }

    override fun onDestroy() {
        activeServiceRef.compareAndSet(this, null)
        stopSessionInternal()
        worker.shutdownNow()
        super.onDestroy()
    }

    private fun startSessionInternal(requestJson: String) {
        stopSessionInternal()

        val hasMicPermission = ContextCompat.checkSelfPermission(
            applicationContext,
            Manifest.permission.RECORD_AUDIO,
        ) == PackageManager.PERMISSION_GRANTED
        if (!hasMicPermission) {
            lastEventJsonRef.set("""{"type":"error","code":"MIC_PERMISSION_DENIED","message":"Microphone permission is required."}""")
            stopForegroundAndSelf()
            return
        }

        val route = audioRouter.start()
        activeRouteRef.set(route)

        val callback = object : LiveEventCallback {
            override fun onEventJson(eventJson: String) {
                lastEventJsonRef.set(eventJson)
                when (CarBridgeJson.extractLiveEventType(eventJson)) {
                    "barge_in_ack" -> audioEngine.cutPlayback()
                    "state_changed" -> {
                        val state = CarBridgeJson.extractLiveEventState(eventJson)
                        updateNotification(statusLineForState(state, audioEngine.isMuted()))
                    }
                    "closed", "error" -> {
                        worker.execute {
                            stopSessionInternal()
                            stopForegroundAndSelf()
                        }
                    }
                }
            }

            override fun onAudioPcm(pcm24k: ByteArray) {
                audioEngine.enqueuePlayback(pcm24k)
            }
        }

        val startOutcome = CarRustBridge.liveStart(applicationContext, requestJson, callback)
        val sessionId = startOutcome.sessionId
        if (!startOutcome.ok || sessionId.isNullOrBlank()) {
            val message = startOutcome.error ?: "Failed to start Live Voice."
            lastEventJsonRef.set("""{"type":"error","code":"LIVE_START_FAILED","message":"${message.replace("\"", "'")}"}""")
            audioRouter.stop()
            activeRouteRef.set("earpiece")
            stopForegroundAndSelf()
            return
        }

        activeSessionIdRef.set(sessionId)
        sessionActiveFlag.set(true)
        audioEngine.setMuted(mutedFlag.get())

        val startedAudio = audioEngine.start { pcm16k ->
            val currentId = activeSessionIdRef.get()
            if (!currentId.isNullOrBlank()) {
                CarRustBridge.livePushPcm(currentId, pcm16k)
            }
        }
        if (!startedAudio) {
            CarRustBridge.liveStop(sessionId)
            activeSessionIdRef.set(null)
            sessionActiveFlag.set(false)
            audioRouter.stop()
            activeRouteRef.set("earpiece")
            lastEventJsonRef.set("""{"type":"error","code":"AUDIO_ENGINE_FAILED","message":"AudioRecord/AudioTrack initialization failed."}""")
            stopForegroundAndSelf()
            return
        }

        val providerLabel = startOutcome.provider?.ifBlank { "Live Voice" } ?: "Live Voice"
        updateNotification("$providerLabel active (${audioRouter.activeRouteLabel()})")
    }

    private fun stopSessionInternal() {
        val sessionId = activeSessionIdRef.getAndSet(null)
        sessionActiveFlag.set(false)
        audioEngine.stop()
        if (!sessionId.isNullOrBlank()) {
            runCatching { CarRustBridge.liveStop(sessionId) }
        }
        if (::audioRouter.isInitialized) {
            audioRouter.stop()
        }
        activeRouteRef.set("earpiece")
    }

    private fun applyMutedInternal(muted: Boolean) {
        mutedFlag.set(muted)
        audioEngine.setMuted(muted)
        if (sessionActiveFlag.get()) {
            updateNotification(if (muted) "Live Voice muted" else "Live Voice active (${audioRouter.activeRouteLabel()})")
        }
    }

    private fun enterForeground(contentText: String) {
        val notification = buildNotification(contentText)
        val serviceType = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
            ServiceInfo.FOREGROUND_SERVICE_TYPE_MICROPHONE
        } else {
            0
        }
        ServiceCompat.startForeground(this, LIVE_VOICE_NOTIFICATION_ID, notification, serviceType)
    }

    private fun updateNotification(contentText: String) {
        val manager = getSystemService(Context.NOTIFICATION_SERVICE) as NotificationManager
        ensureChannel(manager)
        manager.notify(LIVE_VOICE_NOTIFICATION_ID, buildNotification(contentText))
    }

    private fun stopForegroundAndSelf() {
        runCatching {
            ServiceCompat.stopForeground(this, ServiceCompat.STOP_FOREGROUND_REMOVE)
        }
        stopSelf()
    }

    private fun buildNotification(contentText: String): Notification {
        val manager = getSystemService(Context.NOTIFICATION_SERVICE) as NotificationManager
        ensureChannel(manager)

        val launchIntent = Intent().apply {
            setClassName(packageName, MAIN_ACTIVITY_CLASS)
            flags = Intent.FLAG_ACTIVITY_SINGLE_TOP or Intent.FLAG_ACTIVITY_CLEAR_TOP
        }
        val contentIntent = PendingIntent.getActivity(
            this,
            LIVE_VOICE_NOTIFICATION_ID,
            launchIntent,
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
        )

        val stopIntent = Intent(this, LiveVoiceForegroundService::class.java).apply {
            action = ACTION_STOP
        }
        val stopPendingIntent = PendingIntent.getService(
            this,
            LIVE_VOICE_NOTIFICATION_ID + 1,
            stopIntent,
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
        )

        return NotificationCompat.Builder(this, LIVE_VOICE_CHANNEL_ID)
            .setSmallIcon(android.R.drawable.ic_btn_speak_now)
            .setContentTitle("Ferryx Live Voice")
            .setContentText(contentText)
            .setOngoing(true)
            .setCategory(NotificationCompat.CATEGORY_CALL)
            .setContentIntent(contentIntent)
            .addAction(android.R.drawable.ic_menu_close_clear_cancel, "Stop", stopPendingIntent)
            .setPriority(NotificationCompat.PRIORITY_LOW)
            .build()
    }

    private fun ensureChannel(manager: NotificationManager) {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
            val channel = NotificationChannel(
                LIVE_VOICE_CHANNEL_ID,
                "Ferryx Live Voice",
                NotificationManager.IMPORTANCE_LOW,
            )
            manager.createNotificationChannel(channel)
        }
    }

    private fun statusLineForState(state: String?, muted: Boolean): String {
        if (muted) return "Live Voice muted"
        return when (state) {
            "listening" -> "Listening (${audioRouter.activeRouteLabel()})"
            "thinking" -> "Thinking..."
            "speaking" -> "Speaking (${audioRouter.activeRouteLabel()})"
            "waiting" -> "Live Voice ready"
            else -> "Live Voice active (${audioRouter.activeRouteLabel()})"
        }
    }

    companion object {
        const val ACTION_START = "com.ferryx.mobile.auto.LIVE_VOICE_START"
        const val ACTION_STOP = "com.ferryx.mobile.auto.LIVE_VOICE_STOP"
        const val ACTION_BARGE_IN = "com.ferryx.mobile.auto.LIVE_VOICE_BARGE_IN"
        const val ACTION_SET_MUTED = "com.ferryx.mobile.auto.LIVE_VOICE_SET_MUTED"
        const val EXTRA_REQUEST_JSON = "ferryx_live_request_json"
        const val EXTRA_MUTED = "ferryx_live_muted"

        const val LIVE_VOICE_CHANNEL_ID = "ferryx_live_voice"
        const val LIVE_VOICE_NOTIFICATION_ID = 4200
        private const val MAIN_ACTIVITY_CLASS = "com.ferryx.mobile.MainActivity"

        private val activeServiceRef = AtomicReference<LiveVoiceForegroundService?>(null)
        private val activeSessionIdRef = AtomicReference<String?>(null)
        private val activeRouteRef = AtomicReference("earpiece")
        private val lastEventJsonRef = AtomicReference<String?>(null)
        private val sessionActiveFlag = AtomicBoolean(false)
        private val mutedFlag = AtomicBoolean(false)

        /** JNI entrypoint (`native_live_audio_start`): starts the foreground Live Voice session. */
        @JvmStatic
        fun start(context: Context, requestJson: String): Boolean {
            val appContext = context.applicationContext
            val hasMic = ContextCompat.checkSelfPermission(
                appContext,
                Manifest.permission.RECORD_AUDIO,
            ) == PackageManager.PERMISSION_GRANTED
            if (!hasMic) return false
            val intent = Intent(appContext, LiveVoiceForegroundService::class.java).apply {
                action = ACTION_START
                putExtra(EXTRA_REQUEST_JSON, requestJson)
            }
            return try {
                ContextCompat.startForegroundService(appContext, intent)
                true
            } catch (_: Throwable) {
                false
            }
        }

        /** JNI entrypoint (`native_live_audio_stop`): stops the active Live Voice session & service. */
        @JvmStatic
        fun stop(context: Context): Boolean {
            val appContext = context.applicationContext
            val runningService = activeServiceRef.get()
            if (runningService != null) {
                val intent = Intent(appContext, LiveVoiceForegroundService::class.java).apply {
                    action = ACTION_STOP
                }
                runCatching { appContext.startService(intent) }
                    .onFailure { runCatching { appContext.stopService(Intent(appContext, LiveVoiceForegroundService::class.java)) } }
            } else {
                val lingeringId = activeSessionIdRef.getAndSet(null)
                sessionActiveFlag.set(false)
                if (!lingeringId.isNullOrBlank()) {
                    runCatching { CarRustBridge.liveStop(lingeringId) }
                }
                runCatching { appContext.stopService(Intent(appContext, LiveVoiceForegroundService::class.java)) }
            }
            return true
        }

        /** JNI entrypoint (`native_live_audio_barge_in`): immediately flushes playback & notifies host. */
        @JvmStatic
        fun bargeIn(context: Context): Boolean {
            val runningService = activeServiceRef.get()
            if (runningService != null) {
                runningService.audioEngine.cutPlayback()
                val sessionId = activeSessionIdRef.get()
                if (!sessionId.isNullOrBlank()) {
                    runningService.worker.execute { CarRustBridge.liveBargeIn(sessionId) }
                    return true
                }
            }
            val sessionId = activeSessionIdRef.get() ?: return false
            return CarRustBridge.liveBargeIn(sessionId) >= 0
        }

        /** JNI entrypoint (`native_live_audio_set_muted`): mutes or unmutes microphone capture. */
        @JvmStatic
        fun setMuted(context: Context, muted: Boolean): Boolean {
            mutedFlag.set(muted)
            val runningService = activeServiceRef.get()
            if (runningService != null) {
                runningService.applyMutedInternal(muted)
                return true
            }
            return sessionActiveFlag.get()
        }

        @JvmStatic
        fun isActive(): Boolean = sessionActiveFlag.get()

        @JvmStatic
        fun activeSessionId(): String? = activeSessionIdRef.get()

        @JvmStatic
        fun activeAudioRoute(): String = activeRouteRef.get()

        @JvmStatic
        fun lastEventJson(): String? = lastEventJsonRef.get()
    }
}
