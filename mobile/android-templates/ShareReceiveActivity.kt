package com.ferryx.mobile

import android.app.Activity
import android.content.Intent
import android.net.Uri
import android.os.Build
import android.os.Bundle
import android.os.Parcelable
import android.provider.OpenableColumns
import java.io.File
import java.util.UUID

/**
 * Handles inbound `ACTION_SEND` and `ACTION_SEND_MULTIPLE` intents, persists sanitized payloads
 * (and `mailto:` links) into the app-private share inbox via [ReceivedShareStore], prunes expired shares (skipping the
 * active share UUID), and forwards a `ferryx://share?id=<uuid>` deep link to [MainActivity].
 */
class ShareReceiveActivity : Activity() {
    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)

        val shareId = UUID.randomUUID().toString()
        val inboxRoot = File(filesDir, "share-inbox")
        ReceivedShareStore.pruneExpired(inboxRoot, activeShareIds = setOf(shareId))

        var savedCount = 0
        when (intent?.action) {
            Intent.ACTION_VIEW, Intent.ACTION_SENDTO -> {
                val link = intent.data
                if (link != null && link.scheme.equals("mailto", ignoreCase = true)) {
                    ReceivedShareStore.writeMailto(inboxRoot, shareId, link.toString())
                    savedCount++
                }
            }
            Intent.ACTION_SEND -> {
                val text = intent.getStringExtra(Intent.EXTRA_TEXT)
                if (!text.isNullOrEmpty()) {
                    ReceivedShareStore.writeText(inboxRoot, shareId, "shared-text.txt", text)
                    savedCount++
                }
                val streamUri = parcelableExtra<Uri>(intent, Intent.EXTRA_STREAM)
                if (streamUri != null && saveUri(inboxRoot, shareId, streamUri)) {
                    savedCount++
                }
            }
            Intent.ACTION_SEND_MULTIPLE -> {
                val uris = parcelableArrayListExtra<Uri>(intent, Intent.EXTRA_STREAM)
                uris?.forEach { uri ->
                    if (saveUri(inboxRoot, shareId, uri)) {
                        savedCount++
                    }
                }
            }
        }

        if (savedCount > 0) {
            val forward = Intent(this, MainActivity::class.java).apply {
                action = Intent.ACTION_VIEW
                data = Uri.parse("ferryx://share?id=$shareId")
                flags = Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_SINGLE_TOP
            }
            startActivity(forward)
        }
        finish()
    }

    private fun saveUri(inboxRoot: File, shareId: String, uri: Uri): Boolean {
        return try {
            val displayName = queryDisplayName(uri) ?: uri.lastPathSegment ?: "shared.bin"
            contentResolver.openInputStream(uri)?.use { stream ->
                ReceivedShareStore.writeStream(inboxRoot, shareId, displayName, stream)
                true
            } ?: false
        } catch (_: Exception) {
            false
        }
    }

    private fun queryDisplayName(uri: Uri): String? {
        return try {
            contentResolver.query(uri, arrayOf(OpenableColumns.DISPLAY_NAME), null, null, null)
                ?.use { cursor ->
                    if (cursor.moveToFirst()) cursor.getString(0) else null
                }
        } catch (_: Exception) {
            null
        }
    }

    @Suppress("DEPRECATION")
    private inline fun <reified T : Parcelable> parcelableExtra(intent: Intent, key: String): T? =
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            intent.getParcelableExtra(key, T::class.java)
        } else {
            intent.getParcelableExtra(key)
        }

    @Suppress("DEPRECATION")
    private inline fun <reified T : Parcelable> parcelableArrayListExtra(intent: Intent, key: String): ArrayList<T>? =
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
            intent.getParcelableArrayListExtra(key, T::class.java)
        } else {
            intent.getParcelableArrayListExtra(key)
        }
}
