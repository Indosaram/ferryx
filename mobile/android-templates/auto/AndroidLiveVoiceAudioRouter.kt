package com.ferryx.mobile.auto

import android.content.Context
import android.media.AudioAttributes
import android.media.AudioDeviceCallback
import android.media.AudioDeviceInfo
import android.media.AudioFocusRequest
import android.media.AudioManager
import android.os.Build
import android.os.Handler
import android.os.Looper

/**
 * Routes live voice call audio over car Bluetooth HFP/SCO or headset communication paths.
 *
 * Sets [AudioManager.MODE_IN_COMMUNICATION], prioritizes Bluetooth HFP/SCO / LE Audio car
 * devices (`setCommunicationDevice` on API 31+, `startBluetoothSco` on API 24-30), dynamically
 * re-routes if car Bluetooth connects mid-session, and cleanly restores [AudioManager.MODE_NORMAL]
 * and releases audio focus on [stop].
 */
class AndroidLiveVoiceAudioRouter(
    context: Context,
    private val onAudioFocusLost: (() -> Unit)? = null,
) {
    private val audioManager =
        context.applicationContext.getSystemService(Context.AUDIO_SERVICE) as AudioManager
    private val mainHandler = Handler(Looper.getMainLooper())
    private val lock = Any()

    @Volatile
    private var active = false

    @Volatile
    private var currentRouteLabel: String = "earpiece"

    private var previousSpeakerphoneOn: Boolean = false
    private var focusRequest: AudioFocusRequest? = null
    private var deviceCallback: AudioDeviceCallback? = null

    private val focusListener = AudioManager.OnAudioFocusChangeListener { change ->
        if (change == AudioManager.AUDIOFOCUS_LOSS || change == AudioManager.AUDIOFOCUS_LOSS_TRANSIENT) {
            onAudioFocusLost?.invoke()
        }
    }

    fun start(): String = synchronized(lock) {
        if (active) return@synchronized currentRouteLabel
        active = true
        requestFocusLocked()
        runCatching {
            @Suppress("DEPRECATION")
            previousSpeakerphoneOn = audioManager.isSpeakerphoneOn
        }
        runCatching {
            audioManager.mode = AudioManager.MODE_IN_COMMUNICATION
        }
        registerDeviceCallbackLocked()
        applyPreferredRouteLocked()
        currentRouteLabel
    }

    fun stop() = synchronized(lock) {
        if (!active) return@synchronized
        active = false
        unregisterDeviceCallbackLocked()
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
            runCatching { audioManager.clearCommunicationDevice() }
        } else {
            @Suppress("DEPRECATION")
            runCatching {
                audioManager.isBluetoothScoOn = false
                audioManager.stopBluetoothSco()
                audioManager.isSpeakerphoneOn = previousSpeakerphoneOn
            }
        }
        runCatching {
            audioManager.mode = AudioManager.MODE_NORMAL
        }
        abandonFocusLocked()
        currentRouteLabel = "earpiece"
    }

    fun activeRouteLabel(): String = currentRouteLabel

    private fun applyPreferredRouteLocked() {
        if (!active) return
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
            applyApi31CommunicationDeviceLocked()
        } else {
            applyLegacyScoOrSpeakerLocked()
        }
    }

    private fun applyApi31CommunicationDeviceLocked() {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.S) return
        val devices = runCatching { audioManager.availableCommunicationDevices }.getOrDefault(emptyList())
        val preferred = pickPreferredDevice(devices)
        if (preferred != null) {
            val ok = runCatching { audioManager.setCommunicationDevice(preferred) }.getOrDefault(false)
            if (ok) {
                currentRouteLabel = labelForDeviceType(preferred.type)
                return
            }
        }
        currentRouteLabel = audioManager.communicationDevice?.let { labelForDeviceType(it.type) } ?: "speaker"
    }

    private fun pickPreferredDevice(devices: List<AudioDeviceInfo>): AudioDeviceInfo? {
        if (devices.isEmpty()) return null
        val priorityOrder = buildList {
            add(AudioDeviceInfo.TYPE_BLUETOOTH_SCO)
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.S) {
                add(AudioDeviceInfo.TYPE_BLE_HEADSET)
            }
            add(AudioDeviceInfo.TYPE_USB_HEADSET)
            add(AudioDeviceInfo.TYPE_WIRED_HEADSET)
            add(AudioDeviceInfo.TYPE_BUILTIN_SPEAKER)
            add(AudioDeviceInfo.TYPE_BUILTIN_EARPIECE)
        }
        for (targetType in priorityOrder) {
            val match = devices.firstOrNull { it.type == targetType }
            if (match != null) return match
        }
        return devices.firstOrNull()
    }

    @Suppress("DEPRECATION")
    private fun applyLegacyScoOrSpeakerLocked() {
        val outputs = runCatching { audioManager.getDevices(AudioManager.GET_DEVICES_OUTPUTS) }
            .getOrDefault(emptyArray())
        val hasBtSco = audioManager.isBluetoothScoAvailableOffCall && outputs.any {
            it.type == AudioDeviceInfo.TYPE_BLUETOOTH_SCO
        }
        if (hasBtSco) {
            val started = runCatching {
                audioManager.isSpeakerphoneOn = false
                audioManager.startBluetoothSco()
                audioManager.isBluetoothScoOn = true
                true
            }.getOrDefault(false)
            if (started) {
                currentRouteLabel = "bluetooth"
                return
            }
        }
        val hasWired = outputs.any {
            it.type == AudioDeviceInfo.TYPE_WIRED_HEADSET ||
                it.type == AudioDeviceInfo.TYPE_USB_HEADSET ||
                it.type == AudioDeviceInfo.TYPE_WIRED_HEADPHONES
        }
        if (hasWired) {
            runCatching {
                audioManager.isBluetoothScoOn = false
                audioManager.isSpeakerphoneOn = false
            }
            currentRouteLabel = "wired"
        } else {
            runCatching {
                audioManager.isBluetoothScoOn = false
                audioManager.isSpeakerphoneOn = true
            }
            currentRouteLabel = "speaker"
        }
    }

    private fun registerDeviceCallbackLocked() {
        if (deviceCallback != null) return
        val callback = object : AudioDeviceCallback() {
            override fun onAudioDevicesAdded(addedDevices: Array<out AudioDeviceInfo>?) {
                synchronized(lock) {
                    if (active) applyPreferredRouteLocked()
                }
            }

            override fun onAudioDevicesRemoved(removedDevices: Array<out AudioDeviceInfo>?) {
                synchronized(lock) {
                    if (active) applyPreferredRouteLocked()
                }
            }
        }
        deviceCallback = callback
        runCatching { audioManager.registerAudioDeviceCallback(callback, mainHandler) }
    }

    private fun unregisterDeviceCallbackLocked() {
        val cb = deviceCallback ?: return
        deviceCallback = null
        runCatching { audioManager.unregisterAudioDeviceCallback(cb) }
    }

    private fun requestFocusLocked() {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
            val attrs = AudioAttributes.Builder()
                .setUsage(AudioAttributes.USAGE_VOICE_COMMUNICATION)
                .setContentType(AudioAttributes.CONTENT_TYPE_SPEECH)
                .build()
            val req = AudioFocusRequest.Builder(AudioManager.AUDIOFOCUS_GAIN_TRANSIENT)
                .setAudioAttributes(attrs)
                .setAcceptsDelayedFocusGain(false)
                .setOnAudioFocusChangeListener(focusListener, mainHandler)
                .build()
            focusRequest = req
            runCatching { audioManager.requestAudioFocus(req) }
        } else {
            @Suppress("DEPRECATION")
            runCatching {
                audioManager.requestAudioFocus(
                    focusListener,
                    AudioManager.STREAM_VOICE_CALL,
                    AudioManager.AUDIOFOCUS_GAIN_TRANSIENT,
                )
            }
        }
    }

    private fun abandonFocusLocked() {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
            val req = focusRequest ?: return
            focusRequest = null
            runCatching { audioManager.abandonAudioFocusRequest(req) }
        } else {
            @Suppress("DEPRECATION")
            runCatching { audioManager.abandonAudioFocus(focusListener) }
        }
    }

    private fun labelForDeviceType(type: Int): String = when {
        type == AudioDeviceInfo.TYPE_BLUETOOTH_SCO -> "bluetooth"
        Build.VERSION.SDK_INT >= Build.VERSION_CODES.S && type == AudioDeviceInfo.TYPE_BLE_HEADSET -> "bluetooth"
        type == AudioDeviceInfo.TYPE_USB_HEADSET || type == AudioDeviceInfo.TYPE_WIRED_HEADSET -> "wired"
        type == AudioDeviceInfo.TYPE_BUILTIN_SPEAKER -> "speaker"
        else -> "earpiece"
    }
}
