package com.ferryx.mailwebview

import android.annotation.SuppressLint
import android.content.Context
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.webkit.RenderProcessGoneDetail
import android.webkit.WebResourceRequest
import android.webkit.WebResourceResponse
import android.webkit.WebView
import android.webkit.WebViewClient
import expo.modules.kotlin.Promise
import java.io.ByteArrayInputStream
import org.json.JSONObject
import org.json.JSONTokener

/**
 * The page that prepares messages (packages/mail-html/src/offline.ts). It runs scripts, its own, so it
 * gets no network and no object of the app: text goes in with a call and comes back as its result.
 * All of it on the main thread, one piece of work at a time.
 */
internal class OfflinePage(private val context: Context) : WebViewClient() {
  private class Work(val input: String, val promise: Promise)

  private val main = Handler(Looper.getMainLooper())
  private var web: WebView? = null
  private var ready = false
  private var work: Work? = null

  fun run(input: String, timeoutMs: Long, promise: Promise) {
    if (work != null) return promise.reject(FAILED, "the offline page is busy", null)
    work = Work(input, promise)
    main.postDelayed(::stop, timeoutMs)
    if (ready) start() else if (web == null) open()
  }

  fun close() {
    finish(null)
    web?.destroy()
    web = null
    ready = false
  }

  @SuppressLint("SetJavaScriptEnabled")
  private fun open() {
    val page = context.assets.open("ferryx-mail/offline.html").bufferedReader().use { it.readText() }
    val web = try {
      WebView(context)
    } catch (_: RuntimeException) {
      // The phone's web view is missing or is being updated.
      return finish(null)
    }
    this.web = web
    web.settings.apply {
      javaScriptEnabled = true
      allowFileAccess = false
      allowContentAccess = false
      blockNetworkLoads = true
    }
    web.webViewClient = this
    web.loadDataWithBaseURL("about:blank", page, "text/html", "utf-8", null)
  }

  override fun onPageFinished(view: WebView, url: String) {
    if (ready || view !== web) return
    ready = true
    start()
  }

  private fun start() {
    val work = work ?: return
    web?.evaluateJavascript("ferryxMail.run(${JSONObject.quote(work.input)})") { result ->
      // An exception in the page comes back as null.
      if (this.work === work) finish(JSONTokener(result ?: "null").nextValue() as? String)
    }
  }

  private fun finish(answer: String?) {
    main.removeCallbacksAndMessages(null)
    val promise = work?.promise ?: return
    work = null
    if (answer != null) promise.resolve(answer) else promise.reject(FAILED, "the message could not be prepared", null)
  }

  /** A message that keeps the page busy: only the end of its process stops that. */
  private fun stop() {
    if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) web?.webViewRenderProcess?.terminate()
    close()
  }

  override fun shouldOverrideUrlLoading(view: WebView, request: WebResourceRequest) = true

  override fun shouldInterceptRequest(view: WebView, request: WebResourceRequest): WebResourceResponse? =
    if (request.url.scheme == "data" || request.url.scheme == "about") null
    else WebResourceResponse("text/plain", "utf-8", 403, "Blocked", emptyMap(), ByteArrayInputStream(ByteArray(0)))

  override fun onRenderProcessGone(view: WebView, detail: RenderProcessGoneDetail): Boolean {
    if (view === web) close()
    return true
  }

  private companion object {
    const val FAILED = "MAIL_PAGE_FAILED"
  }
}
