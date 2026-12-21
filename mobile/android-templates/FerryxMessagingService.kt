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

        val masterKey = loadMasterKey()
        if (masterKey == null) {
            showScrubbedNotification(tag = "ferryx-default")
            return
        }

        val envelope = parseEnvelope(rawEnvelope)
        if (envelope == null) {
            showScrubbedNotification(tag = "ferryx-default")
            return
        }

        val ledgerFile = File(filesDir, "push/seq-ledger.tsv")
        val ledger = PushPayloadDecoder.SeqLedger.load(ledgerFile)
        when (val result = PushPayloadDecoder.unsealWithLedger(masterKey, envelope, ledger)) {
            is PushPayloadDecoder.DecodeResult.Clear -> {
                ledger.saveAtomically(ledgerFile)
                cancelByStructuralKey(result.structuralKey)
            }
            is PushPayloadDecoder.DecodeResult.Alert -> {
                ledger.saveAtomically(ledgerFile)
                showDecodedNotification(result.envelope.structuralKey, result.plaintextJson)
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

    private fun loadMasterKey(): ByteArray? {
        val prefs = getSharedPreferences("ferryx_push_seal", Context.MODE_PRIVATE)
        val encoded = prefs.getString("master_key_b64url", null) ?: return null
        return try {
            PushPayloadDecoder.decodeKeyB64(encoded)
        } catch (_: Exception) {
            null
        }
    }

    private fun cancelByStructuralKey(structuralKey: String) {
        val manager = getSystemService(Context.NOTIFICATION_SERVICE) as NotificationManager
        manager.cancel(structuralKey, NOTIFICATION_ID)
    }

    private fun showDecodedNotification(structuralKey: String, plaintextJson: String) {
        val (title, body, deepLink) = try {
            val obj = JSONObject(plaintextJson)
            Triple(
                obj.optString("title", "Ferryx").ifBlank { "Ferryx" },
                obj.optString("body", "Open Ferryx to view details.").ifBlank { "Open Ferryx to view details." },
                obj.optString("action_url", ""),
            )
        } catch (_: Exception) {
            Triple("Ferryx", "You have a new update. Open Ferryx to view.", "")
        }
        postNotification(tag = structuralKey, title = title, body = body, deepLink = deepLink)
    }

    private fun showScrubbedNotification(tag: String) {
        postNotification(
            tag = tag,
            title = "Ferryx",
            body = "You have a new update. Open Ferryx to view.",
            deepLink = "",
        )
    }

    private fun postNotification(tag: String, title: String, body: String, deepLink: String) {
        val manager = getSystemService(Context.NOTIFICATION_SERVICE) as NotificationManager
        ensureChannel(manager)

        val launchIntent = Intent(this, MainActivity::class.java).apply {
            flags = Intent.FLAG_ACTIVITY_SINGLE_TOP or Intent.FLAG_ACTIVITY_CLEAR_TOP
            if (deepLink.isNotBlank()) {
                putExtra("ferryx_url", deepLink)
            }
        }
        val pendingIntent = PendingIntent.getActivity(
            this,
            tag.hashCode(),
            launchIntent,
            PendingIntent.FLAG_UPDATE_CURRENT or PendingIntent.FLAG_IMMUTABLE,
        )

        val notification = NotificationCompat.Builder(this, CHANNEL_ID)
            .setSmallIcon(android.R.drawable.ic_dialog_info)
            .setContentTitle(title)
            .setContentText(body)
            .setAutoCancel(true)
            .setContentIntent(pendingIntent)
            .setPriority(NotificationCompat.PRIORITY_HIGH)
            .build()

        manager.notify(tag, NOTIFICATION_ID, notification)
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
    }
}
