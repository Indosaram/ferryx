package com.ferryx.mailwebview

import android.app.Activity
import android.os.Bundle
import android.os.CancellationSignal
import android.os.ParcelFileDescriptor
import android.print.PageRange
import android.print.PrintAttributes
import android.print.PrintDocumentAdapter
import android.print.PrintManager
import android.webkit.WebView
import expo.modules.kotlin.Promise

/** Opens the system's print dialog for one page. The page lives until the dialog is done with it. */
internal class PrintedPage(private val activity: Activity, private val title: String, private var promise: Promise?) : LockedPage() {
  private var web: WebView? = null

  fun print(html: String) {
    val web = try {
      WebView(activity)
    } catch (_: RuntimeException) {
      return onGone()
    }
    this.web = web
    web.lockDown(this)
    web.show(html, this, pictures = false)
  }

  override fun onPageFinished(view: WebView, url: String) {
    val promise = promise ?: return
    this.promise = null
    try {
      val printer = activity.getSystemService(PrintManager::class.java) ?: throw IllegalStateException("this phone cannot print")
      printer.print(title, Finishing(view, view.createPrintDocumentAdapter(title)), PrintAttributes.Builder().build())
      promise.resolve(null)
    } catch (error: RuntimeException) {
      // The screen closed while the page was laid out, or the phone has no print service.
      view.destroy()
      promise.reject(FAILED, error.message, error)
    }
  }

  override fun onGone() {
    web?.destroy()
    web = null
    promise?.reject(FAILED, "the message could not be laid out", null)
    promise = null
  }

  private class Finishing(private val web: WebView, private val pages: PrintDocumentAdapter) : PrintDocumentAdapter() {
    override fun onStart() = pages.onStart()

    override fun onLayout(old: PrintAttributes?, new: PrintAttributes, cancel: CancellationSignal?, callback: LayoutResultCallback, extras: Bundle?) =
      pages.onLayout(old, new, cancel, callback, extras)

    override fun onWrite(ranges: Array<out PageRange>, file: ParcelFileDescriptor, cancel: CancellationSignal?, callback: WriteResultCallback) =
      pages.onWrite(ranges, file, cancel, callback)

    override fun onFinish() {
      pages.onFinish()
      web.destroy()
    }
  }

  private companion object {
    const val FAILED = "PRINT_FAILED"
  }
}
