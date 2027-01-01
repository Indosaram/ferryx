package com.ferryx.migration

import android.annotation.SuppressLint
import android.content.Context
import android.os.Handler
import android.os.Looper
import android.webkit.JavascriptInterface
import android.webkit.RenderProcessGoneDetail
import android.webkit.WebResourceRequest
import android.webkit.WebResourceResponse
import android.webkit.WebView
import android.webkit.WebViewClient
import expo.modules.kotlin.Promise
import java.io.ByteArrayInputStream

/**
 * One hidden load of the previous app's origin, `http://tauri.localhost`. Its storage belongs to that
 * origin in the app's default web view profile. The page comes from the app and every other request
 * is answered as missing, so nothing is fetched.
 */
internal class OldOriginPage(html: String, promise: Promise) : WebViewClient() {
  private val page = html.toByteArray()
  private val main = Handler(Looper.getMainLooper())
  private var promise: Promise? = promise
  private var webView: WebView? = null

  @SuppressLint("SetJavaScriptEnabled", "JavascriptInterface")
  fun load(context: Context) {
    val webView = try {
      WebView(context.applicationContext)
    } catch (_: RuntimeException) {
      // The phone's web view is missing or is being updated.
      return finish(null)
    }
    this.webView = webView
    webView.settings.javaScriptEnabled = true
    webView.settings.domStorageEnabled = true
    webView.webViewClient = this
    webView.addJavascriptInterface(this, "ferryxMigration")
    webView.loadUrl(ADDRESS)
  }

  /** Gives up; the caller counts the time, because only time on screen counts. */
  fun stop() = finish(null)

  /** Called by the page, on a thread of the web view. */
  @JavascriptInterface
  fun postMessage(answer: String) {
    main.post { finish(answer) }
  }

  private fun finish(answer: String?) {
    val promise = promise ?: return
    this.promise = null
    main.removeCallbacksAndMessages(null)
    webView?.destroy()
    webView = null
    if (answer != null) {
      promise.resolve(answer)
    } else {
      promise.reject("OLD_ORIGIN_UNREADABLE", "The previous app's storage could not be read", null)
    }
  }

  override fun shouldInterceptRequest(view: WebView, request: WebResourceRequest): WebResourceResponse {
    val body = if (request.url.toString() == ADDRESS) page else ByteArray(0)
    val status = if (body.isEmpty()) 404 else 200
    return WebResourceResponse(
      "text/html",
      "utf-8",
      status,
      if (status == 200) "OK" else "Not Found",
      mapOf("Cache-Control" to "no-store"),
      ByteArrayInputStream(body),
    )
  }

  override fun shouldOverrideUrlLoading(view: WebView, request: WebResourceRequest) = true

  /** Without this, a crash of the page would end the app. */
  override fun onRenderProcessGone(view: WebView, detail: RenderProcessGoneDetail): Boolean {
    finish(null)
    return true
  }

  private companion object {
    const val ADDRESS = "http://tauri.localhost/"
  }
}
