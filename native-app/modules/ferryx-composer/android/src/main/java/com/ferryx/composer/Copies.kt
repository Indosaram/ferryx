package com.ferryx.composer

import android.content.Context
import android.graphics.Bitmap
import android.graphics.BitmapFactory
import android.graphics.ImageDecoder
import android.net.Uri
import android.os.Build
import android.provider.OpenableColumns
import java.io.File
import java.io.IOException

internal fun describe(file: File, type: String): Map<String, Any> =
  mapOf("uri" to Uri.fromFile(file).toString(), "name" to file.name, "type" to type, "size" to file.length().toDouble())

/** What another app lends for a moment, as a file of this app. */
internal fun copyOf(context: Context, uri: Uri): Map<String, Any> {
  val resolver = context.contentResolver
  val type = resolver.getType(uri) ?: "application/octet-stream"
  val name = resolver.query(uri, arrayOf(OpenableColumns.DISPLAY_NAME), null, null, null)
    ?.use { if (it.moveToFirst()) it.getString(0) else null }
    ?.let { File(it).name }
    ?.ifBlank { null } ?: "file"
  // The computers read no HEIC.
  if (type == "image/heic" || type == "image/heif") {
    val target = File(folder(context), "${name.substringBeforeLast('.')}.jpg")
    val image = decode(context, uri)
    target.outputStream().use { image.compress(Bitmap.CompressFormat.JPEG, 85, it) }
    return describe(target, "image/jpeg")
  }
  val target = File(folder(context), name)
  val source = resolver.openInputStream(uri) ?: throw IOException("the file is gone")
  source.use { input -> target.outputStream().use { input.copyTo(it) } }
  return describe(target, type)
}

private fun decode(context: Context, uri: Uri): Bitmap =
  if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.P) {
    ImageDecoder.decodeBitmap(ImageDecoder.createSource(context.contentResolver, uri))
  } else {
    context.contentResolver.openInputStream(uri)?.use(BitmapFactory::decodeStream) ?: throw IOException("the picture cannot be read")
  }
