package com.ferryx.mobile

import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.Context
import android.content.Intent
import android.os.Build
import androidx.core.app.NotificationCompat
import com.google.firebase.messaging.FirebaseMessagingService
import com.google.firebase.messaging.RemoteMessage
import org.json.JSONObject
import java.io.File

/**
 * FCM push receiver for Ferryx Android.
 *
 * `firebase_messaging_auto_init_enabled` is kept `false` in `AndroidManifest.xml` until the user
 * explicitly opts into push notifications. Incoming envelopes are decrypted locally via
 * [PushPayloadDecoder] (HKDF-SHA256 + AES-256-GCM + AAD + [PushPayloadDecoder.SeqLedger]).
 * `kind == "clear"` cancels matching delivered notifications by `structural_key`.
 */
class FerryxMessagingService : FirebaseMessagingService() {
    override fun onMessageReceived(message: RemoteMessage) {
        val data = message.data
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

        val isClear = envelope.kind == "clear"
        val sealKey = NotificationTapBridge.loadPushSealKey(this, envelope.grant)
        if (sealKey == null) {
            if (!isClear) {
                showScrubbedNotification(tag = envelope.structuralKey.ifBlank { "ferryx-default" })
            }
            return
        }

        val ledgerFile = File(filesDir, PushPayloadDecoder.SEQ_LEDGER_RELATIVE_PATH)
        val result = try {
            PushPayloadDecoder.SeqLedger.withLock {
                val ledger = PushPayloadDecoder.SeqLedger.load(ledgerFile)
                val decoded = PushPayloadDecoder.unsealWithLedger(sealKey, envelope, ledger)
                if (decoded is PushPayloadDecoder.DecodeResult.Clear || decoded is PushPayloadDecoder.DecodeResult.Alert) {
                    ledger.saveAtomically(ledgerFile)
                }
                decoded
            }
        } finally {
            sealKey.fill(0)
        }

        when (result) {
            is PushPayloadDecoder.DecodeResult.Clear -> {
                cancelByStructuralKey(result.structuralKey)
            }
            is PushPayloadDecoder.DecodeResult.Alert -> {
                showDecodedNotification(result.envelope.structuralKey, result.plaintextJson)
            }
            is PushPayloadDecoder.DecodeResult.Failure -> {
                if (!isClear) {
                    showScrubbedNotification(tag = envelope.structuralKey.ifBlank { "ferryx-default" })
                }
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

    private fun cancelByStructuralKey(structuralKey: String) {
        if (structuralKey.isBlank()) return
        val manager = getSystemService(Context.NOTIFICATION_SERVICE) as NotificationManager
        manager.cancel(structuralKey, NOTIFICATION_ID)
    }

    private data class DecodedAlertFields(
        val title: String,
        val body: String,
        val deepLink: String,
        val loudness: String,
    )

    private fun showDecodedNotification(structuralKey: String, plaintextJson: String) {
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
            )
        } catch (_: Exception) {
            DecodedAlertFields("Ferryx", "You have a new update. Open Ferryx to view.", "", "")
        }
        postNotification(
            tag = structuralKey,
            title = decoded.title,
            body = decoded.body,
            deepLink = decoded.deepLink,
            loudness = decoded.loudness,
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

    private fun postNotification(tag: String, title: String, body: String, deepLink: String, loudness: String) {
        val manager = getSystemService(Context.NOTIFICATION_SERVICE) as NotificationManager
        ensureChannels(manager)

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

        val normalizedLoudness = loudness.trim().lowercase()
        val channelId = channelForLoudness(normalizedLoudness)
        val priority = when (normalizedLoudness) {
            "passive" -> NotificationCompat.PRIORITY_LOW
            "timesensitive", "time-sensitive" -> NotificationCompat.PRIORITY_HIGH
            else -> NotificationCompat.PRIORITY_DEFAULT
        }

        val builder = NotificationCompat.Builder(this, channelId)
            .setSmallIcon(android.R.drawable.ic_dialog_info)
            .setContentTitle(title)
            .setContentText(body)
            .setAutoCancel(true)
            .setContentIntent(pendingIntent)
            .setPriority(priority)

        if (normalizedLoudness == "passive") {
            builder.setSound(null).setVibrate(null).setOnlyAlertOnce(true)
        }

        manager.notify(tag, NOTIFICATION_ID, builder.build())
    }

    private fun channelForLoudness(normalizedLoudness: String): String = when (normalizedLoudness) {
        "passive" -> CHANNEL_ID_PASSIVE
        "active" -> CHANNEL_ID_ACTIVE
        "timesensitive", "time-sensitive" -> CHANNEL_ID_URGENT
        else -> CHANNEL_ID_ACTIVE
    }

    private fun ensureChannels(manager: NotificationManager) {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
            val passive = NotificationChannel(
                CHANNEL_ID_PASSIVE,
                "Ferryx Quiet Updates",
                NotificationManager.IMPORTANCE_LOW,
            ).apply {
                setSound(null, null)
                enableVibration(false)
            }
            val active = NotificationChannel(
                CHANNEL_ID_ACTIVE,
                "Ferryx Alerts",
                NotificationManager.IMPORTANCE_DEFAULT,
            )
            val urgent = NotificationChannel(
                CHANNEL_ID_URGENT,
                "Ferryx Urgent Decisions",
                NotificationManager.IMPORTANCE_HIGH,
            )
            manager.createNotificationChannel(passive)
            manager.createNotificationChannel(active)
            manager.createNotificationChannel(urgent)
        }
    }

    companion object {
        const val CHANNEL_ID_PASSIVE = "ferryx_alerts_passive"
        const val CHANNEL_ID_ACTIVE = "ferryx_alerts_active"
        const val CHANNEL_ID_URGENT = "ferryx_alerts_urgent"
        private const val NOTIFICATION_ID = 4100
    }
}
