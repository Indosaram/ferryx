package com.ferryx.composer

import android.app.Activity
import android.content.Intent
import android.net.Uri
import android.os.Build
import android.provider.MediaStore
import android.view.KeyEvent
import android.view.Window
import androidx.core.content.FileProvider
import expo.modules.kotlin.Promise
import expo.modules.kotlin.exception.CodedException
import expo.modules.kotlin.exception.Exceptions
import expo.modules.kotlin.modules.Module
import expo.modules.kotlin.modules.ModuleDefinition
import java.io.File
import java.util.UUID
import kotlin.concurrent.thread

private const val REQUEST = 0x4643
private const val MOST_PHOTOS = 8

class FerryxComposerModule : Module() {
  private var waiting: Promise? = null
  private var picture: File? = null
  private var listening = false

  private val context get() = appContext.reactContext ?: throw Exceptions.ReactContextLost()

  override fun definition() = ModuleDefinition {
    Name("FerryxComposer")
    Events("onKey")

    AsyncFunction("pick") { source: String, promise: Promise ->
      val activity = appContext.currentActivity ?: throw Exceptions.MissingActivity()
      if (waiting != null) throw CodedException("PICKER_BUSY", "another picker is open", null)
      val intent = when (source) {
        "photos" -> photos()
        "camera" -> camera()
        else -> files("*/*")
      }
      if (source == "camera" && intent.resolveActivity(context.packageManager) == null) {
        throw CodedException("CAMERA_UNAVAILABLE", "this device has no camera app", null)
      }
      waiting = promise
      try {
        activity.startActivityForResult(intent, REQUEST)
      } catch (error: RuntimeException) {
        waiting = null
        throw CodedException("PICK_FAILED", "the picker did not open", error)
      }
    }

    OnActivityResult { _, (requestCode, resultCode, data) ->
      if (requestCode == REQUEST) finish(resultCode, data)
    }

    OnStartObserving("onKey") {
      listening = true
      hearKeys(appContext.currentActivity)
    }

    OnStopObserving("onKey") {
      listening = false
    }

    OnActivityEntersForeground {
      if (listening) hearKeys(appContext.currentActivity)
    }
  }

  private fun files(type: String) = Intent(Intent.ACTION_GET_CONTENT)
    .addCategory(Intent.CATEGORY_OPENABLE)
    .setType(type)
    .putExtra(Intent.EXTRA_ALLOW_MULTIPLE, true)

  private fun photos(): Intent =
    if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) {
      Intent(MediaStore.ACTION_PICK_IMAGES).setType("image/*").putExtra(MediaStore.EXTRA_PICK_IMAGES_MAX, MOST_PHOTOS)
    } else {
      files("image/*")
    }

  /** The camera app takes the picture, so this app needs no permission to the camera. */
  private fun camera(): Intent {
    val file = File(folder(context), "photo.jpg")
    picture = file
    val uri = FileProvider.getUriForFile(context, "${context.packageName}.ferryx.pictures", file)
    return Intent(MediaStore.ACTION_IMAGE_CAPTURE)
      .putExtra(MediaStore.EXTRA_OUTPUT, uri)
      .addFlags(Intent.FLAG_GRANT_WRITE_URI_PERMISSION or Intent.FLAG_GRANT_READ_URI_PERMISSION)
  }

  private fun finish(resultCode: Int, data: Intent?) {
    val promise = waiting ?: return
    waiting = null
    val taken = picture
    picture = null
    if (resultCode != Activity.RESULT_OK) return promise.resolve(emptyList<Any>())
    val clip = data?.clipData
    val uris: List<Uri> = when {
      clip != null -> (0 until clip.itemCount).mapNotNull { clip.getItemAt(it).uri }
      else -> listOfNotNull(data?.data)
    }
    // The pages of a large pick are read off the main thread.
    thread(name = "ferryx-composer-copy") {
      try {
        val picked = if (taken != null) listOf(describe(taken, "image/jpeg")) else uris.map { copyOf(context, it) }
        promise.resolve(picked)
      } catch (error: Exception) {
        promise.reject(CodedException("PICK_FAILED", "a chosen file could not be read", error))
      }
    }
  }

  private fun hearKeys(activity: Activity?) {
    activity?.runOnUiThread {
      val current = activity.window.callback
      if (current !is KeyListening) activity.window.callback = KeyListening(current) { event -> report(event) }
    }
  }

  private fun report(event: KeyEvent) {
    if (!listening) return
    val key = nameOf(event.keyCode) ?: return
    sendEvent(
      "onKey",
      mapOf("key" to key, "command" to (event.isCtrlPressed || event.isMetaPressed), "shift" to event.isShiftPressed, "alt" to event.isAltPressed),
    )
  }
}

/** Tells of the keys of a real keyboard and changes nothing about them. */
private class KeyListening(private val inner: Window.Callback, private val onKey: (KeyEvent) -> Unit) : Window.Callback by inner {
  override fun dispatchKeyEvent(event: KeyEvent): Boolean {
    val real = event.device?.isVirtual == false && event.flags and KeyEvent.FLAG_SOFT_KEYBOARD == 0
    if (real && event.action == KeyEvent.ACTION_DOWN && event.repeatCount == 0) onKey(event)
    return inner.dispatchKeyEvent(event)
  }
}

/** Only the keys the message box has a use for: nothing else a person types leaves this file. */
private fun nameOf(code: Int): String? = when (code) {
  KeyEvent.KEYCODE_ENTER, KeyEvent.KEYCODE_NUMPAD_ENTER -> "Enter"
  KeyEvent.KEYCODE_ESCAPE -> "Escape"
  KeyEvent.KEYCODE_DPAD_UP -> "ArrowUp"
  KeyEvent.KEYCODE_DPAD_DOWN -> "ArrowDown"
  KeyEvent.KEYCODE_DPAD_LEFT -> "ArrowLeft"
  KeyEvent.KEYCODE_DPAD_RIGHT -> "ArrowRight"
  KeyEvent.KEYCODE_A -> "a"
  KeyEvent.KEYCODE_S -> "s"
  in KeyEvent.KEYCODE_1..KeyEvent.KEYCODE_9 -> (code - KeyEvent.KEYCODE_0).toString()
  else -> null
}

internal fun folder(context: android.content.Context): File =
  File(context.cacheDir, "composer/${UUID.randomUUID()}").apply { mkdirs() }
