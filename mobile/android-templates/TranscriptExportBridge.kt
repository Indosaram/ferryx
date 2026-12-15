package com.ferryx.mobile

import android.content.ActivityNotFoundException
import android.content.Context
import android.net.Uri
import android.os.Looper
import android.provider.DocumentsContract
import androidx.activity.ComponentActivity
import androidx.activity.result.ActivityResultLauncher
import androidx.activity.result.contract.ActivityResultContracts
import androidx.core.content.ContextCompat
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import java.lang.ref.WeakReference
import java.util.concurrent.CountDownLatch

/**
 * Android transcript export, called over JNI from `mobile/src-tauri/src/share.rs`. [saveText]
 * opens the system save dialog (`ACTION_CREATE_DOCUMENT`), waits for the user, and writes the
 * text to the document they created. It returns true only when the text was written and false
 * when the dialog was cancelled; a refusal throws an exception whose message is one of the codes
 * the Rust side maps (`EXPORT_BUSY`, `EXPORT_UNAVAILABLE`, `EXPORT_WRITE_FAILED`).
 */
object TranscriptExportBridge {
  const val MIME_TYPE = "text/plain"

  private class Pending {
    val done = CountDownLatch(1)
    @Volatile var uri: Uri? = null
    @Volatile var failure: String? = null
  }

  @Volatile private var host: WeakReference<ComponentActivity>? = null
  @Volatile private var launcher: ActivityResultLauncher<String>? = null
  private var pending: Pending? = null

  /**
   * Called from MainActivity.onCreate, before the activity starts, as the result API requires.
   * A recreated activity (rotation) registers again and receives the result of a dialog the
   * previous instance opened; an activity finished for good cancels the waiting export.
   */
  @JvmStatic
  fun attach(activity: ComponentActivity) {
    host = WeakReference(activity)
    launcher = activity.registerForActivityResult(ActivityResultContracts.CreateDocument(MIME_TYPE)) { uri ->
      settle(uri, null)
    }
    activity.lifecycle.addObserver(LifecycleEventObserver { _, event ->
      if (event == Lifecycle.Event.ON_DESTROY && !activity.isChangingConfigurations) settle(null, null)
    })
  }

  private fun settle(uri: Uri?, failure: String?) {
    val request = synchronized(this) { pending.also { pending = null } } ?: return
    request.uri = uri
    request.failure = failure
    request.done.countDown()
  }

  /** Blocks its (native worker) thread until the dialog on the main thread settles. */
  @JvmStatic
  fun saveText(context: Context, fileName: String, text: String): Boolean {
    if (Looper.myLooper() == Looper.getMainLooper()) throw IllegalStateException("EXPORT_UNAVAILABLE")
    val activity = host?.get() ?: throw IllegalStateException("EXPORT_UNAVAILABLE")
    val request = Pending()
    synchronized(this) {
      if (pending != null) throw IllegalStateException("EXPORT_BUSY")
      pending = request
    }
    ContextCompat.getMainExecutor(activity).execute {
      val current = launcher
      if (current == null) {
        settle(null, "EXPORT_UNAVAILABLE")
      } else {
        try {
          current.launch(fileName)
        } catch (_: ActivityNotFoundException) {
          settle(null, "EXPORT_UNAVAILABLE")
        }
      }
    }
    request.done.await()
    request.failure?.let { throw IllegalStateException(it) }
    val uri = request.uri ?: return false
    val resolver = context.contentResolver
    try {
      val stream = resolver.openOutputStream(uri, "w") ?: throw IllegalStateException("EXPORT_WRITE_FAILED")
      stream.use { it.write(text.toByteArray(Charsets.UTF_8)) }
    } catch (_: Exception) {
      // The dialog already created an empty document; do not leave it behind as a fake export.
      try {
        DocumentsContract.deleteDocument(resolver, uri)
      } catch (_: Exception) {
      }
      throw IllegalStateException("EXPORT_WRITE_FAILED")
    }
    return true
  }
}
