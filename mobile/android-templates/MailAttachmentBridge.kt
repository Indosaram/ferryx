package com.ferryx.mobile

import android.content.ActivityNotFoundException
import android.content.ContentValues
import android.content.Context
import android.content.Intent
import android.net.Uri
import android.os.Build
import android.os.Environment
import android.provider.MediaStore
import android.webkit.MimeTypeMap
import androidx.core.content.FileProvider
import java.io.File

/**
 * Hands a cached mail attachment to Android, called over JNI from
 * `mobile/src-tauri/src/mail/attachments.rs`. `path` is already validated by the Rust side. A
 * refusal throws an exception whose message is one of the codes that side maps
 * (`ATTACHMENT_NO_APP`, `ATTACHMENT_SAVE_UNSUPPORTED`, `ATTACHMENT_FAILED`).
 */
object MailAttachmentBridge {
  private fun mimeType(name: String): String =
    MimeTypeMap.getSingleton().getMimeTypeFromExtension(name.substringAfterLast('.', "").lowercase())
      ?: "application/octet-stream"

  /** A readable content URI of a copy under the sender's file name, in the app cache. */
  private fun sharedUri(context: Context, path: String, name: String): Uri {
    val directory = File(context.cacheDir, "mail-attachments")
    directory.deleteRecursively()
    val copy = File(directory, File(name).name)
    File(path).copyTo(copy, overwrite = true)
    return FileProvider.getUriForFile(context, context.packageName + ".fileprovider", copy)
  }

  private fun start(context: Context, intent: Intent) {
    try {
      context.startActivity(intent.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK))
    } catch (_: ActivityNotFoundException) {
      throw IllegalStateException("ATTACHMENT_NO_APP")
    }
  }

  @JvmStatic
  fun open(context: Context, path: String, name: String): Boolean {
    val view = Intent(Intent.ACTION_VIEW)
      .setDataAndType(sharedUri(context, path, name), mimeType(name))
      .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
    start(context, view)
    return true
  }

  @JvmStatic
  fun share(context: Context, path: String, name: String): Boolean {
    val uri = sharedUri(context, path, name)
    val send = Intent(Intent.ACTION_SEND)
      .setType(mimeType(name))
      .putExtra(Intent.EXTRA_STREAM, uri)
      .addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION)
    send.clipData = android.content.ClipData.newRawUri(name, uri)
    start(context, Intent.createChooser(send, null).addFlags(Intent.FLAG_GRANT_READ_URI_PERMISSION))
    return true
  }

  /** Copies the file into the shared Downloads collection (Android 10 and later). */
  @JvmStatic
  fun save(context: Context, path: String, name: String): Boolean {
    if (Build.VERSION.SDK_INT < Build.VERSION_CODES.Q) {
      throw IllegalStateException("ATTACHMENT_SAVE_UNSUPPORTED")
    }
    val resolver = context.contentResolver
    val values = ContentValues().apply {
      put(MediaStore.Downloads.DISPLAY_NAME, name)
      put(MediaStore.Downloads.MIME_TYPE, mimeType(name))
      put(MediaStore.Downloads.RELATIVE_PATH, Environment.DIRECTORY_DOWNLOADS)
      put(MediaStore.Downloads.IS_PENDING, 1)
    }
    val uri = resolver.insert(MediaStore.Downloads.EXTERNAL_CONTENT_URI, values)
      ?: throw IllegalStateException("ATTACHMENT_FAILED")
    try {
      val output = resolver.openOutputStream(uri) ?: throw IllegalStateException("ATTACHMENT_FAILED")
      output.use { out -> File(path).inputStream().use { it.copyTo(out) } }
      resolver.update(uri, ContentValues().apply { put(MediaStore.Downloads.IS_PENDING, 0) }, null, null)
    } catch (_: Exception) {
      // Do not leave a partial download behind.
      resolver.delete(uri, null, null)
      throw IllegalStateException("ATTACHMENT_FAILED")
    }
    return true
  }
}
