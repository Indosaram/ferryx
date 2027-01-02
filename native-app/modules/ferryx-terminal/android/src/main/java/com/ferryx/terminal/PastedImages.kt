package com.ferryx.terminal

import android.content.ContentResolver
import android.content.Context
import android.net.Uri
import android.util.Base64
import expo.modules.kotlin.exception.CodedException
import java.io.File
import java.io.FileNotFoundException
import java.io.IOException
import java.io.RandomAccessFile
import java.util.UUID
import java.util.concurrent.ConcurrentHashMap

internal val IMAGE_TYPES = arrayOf("image/png", "image/jpeg", "image/gif", "image/webp")

/** Larger pictures are not read to their end: who uploads them refuses them anyway. */
private const val MOST_BYTES = 30L * 1024 * 1024 + 1

internal class ImageGoneException : CodedException("The pasted picture is no longer there")

/** Pictures the person pasted, kept in files until they are uploaded. */
internal object PastedImages {
  private val files = ConcurrentHashMap<String, File>()

  class Kept(val token: String, val mimeType: String, val size: Long)

  private fun directory(context: Context) = File(context.cacheDir, "terminal-pastes")

  /** Removes what an app that was stopped in the middle left behind. */
  fun clear(context: Context) {
    files.clear()
    directory(context).deleteRecursively()
  }

  /** Copies the picture at [uri], which the app may lose its access to. Null if it is none or cannot be read. */
  fun keep(context: Context, uri: Uri): Kept? {
    val resolver: ContentResolver = context.contentResolver
    val type = try { resolver.getType(uri) } catch (_: SecurityException) { null }?.takeIf { it in IMAGE_TYPES } ?: return null
    val token = UUID.randomUUID().toString()
    val file = File(directory(context).apply { mkdirs() }, token)
    try {
      val input = resolver.openInputStream(uri) ?: return null
      input.use { from ->
        file.outputStream().use { to ->
          val buffer = ByteArray(64 * 1024)
          var size = 0L
          while (size < MOST_BYTES) {
            val read = from.read(buffer)
            if (read < 0) break
            to.write(buffer, 0, read)
            size += read
          }
        }
      }
    } catch (error: IOException) {
      file.delete()
      return null
    } catch (error: SecurityException) {
      file.delete()
      return null
    }
    files[token] = file
    return Kept(token, type, file.length())
  }

  fun read(token: String, offset: Long, length: Int): String {
    if (offset < 0 || length < 0) throw IllegalArgumentException("Invalid range")
    val file = files[token] ?: throw ImageGoneException()
    return try {
      RandomAccessFile(file, "r").use {
        val bytes = ByteArray(minOf(length.toLong(), maxOf(0, it.length() - offset)).toInt())
        it.seek(offset)
        it.readFully(bytes)
        Base64.encodeToString(bytes, Base64.NO_WRAP)
      }
    } catch (_: FileNotFoundException) {
      files.remove(token)
      throw ImageGoneException()
    }
  }

  fun discard(token: String) {
    files.remove(token)?.delete()
  }
}
