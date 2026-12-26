package com.ferryx.mobile.auto

import android.annotation.SuppressLint
import android.media.AudioAttributes
import android.media.AudioFormat
import android.media.AudioRecord
import android.media.AudioTrack
import android.media.MediaRecorder
import android.media.audiofx.AcousticEchoCanceler
import android.media.audiofx.NoiseSuppressor
import android.os.Build
import android.os.Process
import java.util.concurrent.LinkedBlockingQueue
import java.util.concurrent.TimeUnit
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicLong

/**
 * Full-duplex PCM audio engine for Ferryx Live Voice V2 over Android / car Bluetooth.
 *
 * - Capture: 16 kHz mono signed 16-bit PCM (`VOICE_COMMUNICATION` + [AcousticEchoCanceler]
 *   + [NoiseSuppressor] when supported), delivering 20 ms (640-byte) chunks via callback.
 * - Playback: 24 kHz mono signed 16-bit PCM (`USAGE_VOICE_COMMUNICATION`) driven from a
 *   bounded queue on a dedicated audio thread, with [cutPlayback] providing instant barge-in
 *   flushing (`pause()`, `flush()`, `play()`).
 */
class AndroidLiveVoiceAudioEngine {
    private data class PlaybackChunk(val generation: Long, val pcm: ByteArray)

    private val running = AtomicBoolean(false)
    private val muted = AtomicBoolean(false)
    private val playbackGeneration = AtomicLong(0L)
    private val playbackQueue = LinkedBlockingQueue<PlaybackChunk>(MAX_QUEUED_PLAYBACK_CHUNKS)
    private val trackLock = Any()

    @Volatile
    private var audioRecord: AudioRecord? = null

    @Volatile
    private var audioTrack: AudioTrack? = null

    @Volatile
    private var echoCanceler: AcousticEchoCanceler? = null

    @Volatile
    private var noiseSuppressor: NoiseSuppressor? = null

    @Volatile
    private var captureThread: Thread? = null

    @Volatile
    private var playbackThread: Thread? = null

    @SuppressLint("MissingPermission")
    fun start(onCapturePcm: (ByteArray) -> Unit): Boolean {
        if (!running.compareAndSet(false, true)) return true
        playbackQueue.clear()
        playbackGeneration.incrementAndGet()

        val record = createAudioRecord()
        val track = createAudioTrack()
        if (record == null || track == null) {
            runCatching { record?.release() }
            runCatching { track?.release() }
            running.set(false)
            return false
        }

        audioRecord = record
        audioTrack = track

        runCatching {
            if (AcousticEchoCanceler.isAvailable()) {
                echoCanceler = AcousticEchoCanceler.create(record.audioSessionId)?.apply {
                    enabled = true
                }
            }
        }
        runCatching {
            if (NoiseSuppressor.isAvailable()) {
                noiseSuppressor = NoiseSuppressor.create(record.audioSessionId)?.apply {
                    enabled = true
                }
            }
        }

        try {
            track.play()
            record.startRecording()
        } catch (_: Throwable) {
            stop()
            return false
        }

        captureThread = Thread(
            {
                Process.setThreadPriority(Process.THREAD_PRIORITY_AUDIO)
                val readBuffer = ByteArray(CAPTURE_FRAME_BYTES)
                while (running.get()) {
                    val read = try {
                        record.read(readBuffer, 0, readBuffer.size, AudioRecord.READ_BLOCKING)
                    } catch (_: Throwable) {
                        -1
                    }
                    if (read <= 0) {
                        if (!running.get()) break
                        continue
                    }
                    if (muted.get()) continue
                    val chunk = readBuffer.copyOf(read)
                    try {
                        onCapturePcm(chunk)
                    } catch (_: Throwable) {
                        // Keep audio loop alive on transient callback errors.
                    }
                }
            },
            "ferryx-live-capture",
        ).apply {
            isDaemon = true
            start()
        }

        playbackThread = Thread(
            {
                Process.setThreadPriority(Process.THREAD_PRIORITY_AUDIO)
                while (running.get()) {
                    val item = try {
                        playbackQueue.poll(50L, TimeUnit.MILLISECONDS)
                    } catch (_: InterruptedException) {
                        break
                    } ?: continue
                    if (item.generation != playbackGeneration.get()) continue
                    synchronized(trackLock) {
                        val activeTrack = audioTrack ?: return@synchronized
                        if (!running.get() || item.generation != playbackGeneration.get()) return@synchronized
                        try {
                            if (activeTrack.playState != AudioTrack.PLAYSTATE_PLAYING) {
                                activeTrack.play()
                            }
                            activeTrack.write(item.pcm, 0, item.pcm.size, AudioTrack.WRITE_BLOCKING)
                        } catch (_: Throwable) {
                            // Ignore transient write errors during teardown or barge-in.
                        }
                    }
                }
            },
            "ferryx-live-playback",
        ).apply {
            isDaemon = true
            start()
        }

        return true
    }

    fun enqueuePlayback(pcm24k: ByteArray) {
        if (!running.get() || pcm24k.isEmpty()) return
        val gen = playbackGeneration.get()
        val chunk = PlaybackChunk(gen, pcm24k.copyOf())
        if (!playbackQueue.offer(chunk)) {
            playbackQueue.poll()
            playbackQueue.offer(chunk)
        }
    }

    /** Instant barge-in flush: drops queued PCM and flushes the hardware AudioTrack buffer. */
    fun cutPlayback() {
        playbackGeneration.incrementAndGet()
        playbackQueue.clear()
        synchronized(trackLock) {
            val track = audioTrack ?: return
            runCatching {
                if (track.state == AudioTrack.STATE_INITIALIZED) {
                    if (track.playState == AudioTrack.PLAYSTATE_PLAYING) {
                        track.pause()
                    }
                    track.flush()
                    if (running.get()) {
                        track.play()
                    }
                }
            }
        }
    }

    fun setMuted(isMuted: Boolean) {
        muted.set(isMuted)
    }

    fun isMuted(): Boolean = muted.get()

    fun isRunning(): Boolean = running.get()

    fun stop() {
        running.set(false)
        playbackGeneration.incrementAndGet()
        playbackQueue.clear()

        val record = audioRecord
        audioRecord = null
        runCatching { record?.stop() }

        captureThread?.interrupt()
        playbackThread?.interrupt()
        runCatching { captureThread?.join(300L) }
        runCatching { playbackThread?.join(300L) }
        captureThread = null
        playbackThread = null

        runCatching { echoCanceler?.release() }
        echoCanceler = null
        runCatching { noiseSuppressor?.release() }
        noiseSuppressor = null
        runCatching { record?.release() }

        synchronized(trackLock) {
            val track = audioTrack
            audioTrack = null
            runCatching {
                if (track != null && track.state == AudioTrack.STATE_INITIALIZED) {
                    track.pause()
                    track.flush()
                    track.stop()
                }
            }
            runCatching { track?.release() }
        }
    }

    @SuppressLint("MissingPermission")
    private fun createAudioRecord(): AudioRecord? {
        val minBuf = AudioRecord.getMinBufferSize(
            CAPTURE_SAMPLE_RATE_HZ,
            AudioFormat.CHANNEL_IN_MONO,
            AudioFormat.ENCODING_PCM_16BIT,
        )
        if (minBuf <= 0) return null
        val bufferBytes = maxOf(minBuf * 2, CAPTURE_FRAME_BYTES * 8)
        return try {
            val record = AudioRecord(
                MediaRecorder.AudioSource.VOICE_COMMUNICATION,
                CAPTURE_SAMPLE_RATE_HZ,
                AudioFormat.CHANNEL_IN_MONO,
                AudioFormat.ENCODING_PCM_16BIT,
                bufferBytes,
            )
            if (record.state == AudioRecord.STATE_INITIALIZED) {
                record
            } else {
                record.release()
                null
            }
        } catch (_: Throwable) {
            null
        }
    }

    private fun createAudioTrack(): AudioTrack? {
        val minBuf = AudioTrack.getMinBufferSize(
            PLAYBACK_SAMPLE_RATE_HZ,
            AudioFormat.CHANNEL_OUT_MONO,
            AudioFormat.ENCODING_PCM_16BIT,
        )
        if (minBuf <= 0) return null
        val bufferBytes = maxOf(minBuf * 2, PLAYBACK_MIN_BUFFER_BYTES)
        return try {
            val attrs = AudioAttributes.Builder()
                .setUsage(AudioAttributes.USAGE_VOICE_COMMUNICATION)
                .setContentType(AudioAttributes.CONTENT_TYPE_SPEECH)
                .build()
            val format = AudioFormat.Builder()
                .setSampleRate(PLAYBACK_SAMPLE_RATE_HZ)
                .setEncoding(AudioFormat.ENCODING_PCM_16BIT)
                .setChannelMask(AudioFormat.CHANNEL_OUT_MONO)
                .build()
            val builder = AudioTrack.Builder()
                .setAudioAttributes(attrs)
                .setAudioFormat(format)
                .setBufferSizeInBytes(bufferBytes)
                .setTransferMode(AudioTrack.MODE_STREAM)
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
                builder.setPerformanceMode(AudioTrack.PERFORMANCE_MODE_LOW_LATENCY)
            }
            val track = builder.build()
            if (track.state == AudioTrack.STATE_INITIALIZED) {
                track
            } else {
                track.release()
                null
            }
        } catch (_: Throwable) {
            null
        }
    }

    companion object {
        const val CAPTURE_SAMPLE_RATE_HZ = 16_000
        const val PLAYBACK_SAMPLE_RATE_HZ = 24_000
        const val CAPTURE_FRAME_BYTES = 640 // 20 ms @ 16 kHz mono PCM16 LE
        private const val PLAYBACK_MIN_BUFFER_BYTES = 4_800 // 100 ms @ 24 kHz mono PCM16 LE
        private const val MAX_QUEUED_PLAYBACK_CHUNKS = 256
    }
}
