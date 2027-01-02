package com.ferryx.mailwebview

import android.net.Uri
import android.webkit.CookieManager
import android.webkit.RenderProcessGoneDetail
import android.webkit.WebResourceRequest
import android.webkit.WebResourceResponse
import android.webkit.WebView
import android.webkit.WebViewClient
import java.io.ByteArrayInputStream

/** Takes everything from a web view that a message could use: scripts, files, storage and, until `pictures`, the network. */
internal fun WebView.lockDown(client: LockedPage) {
  settings.apply {
    javaScriptEnabled = false
    domStorageEnabled = false
    allowFileAccess = false
    allowContentAccess = false
    // Would send parts of the addresses in a message away to look them up.
    safeBrowsingEnabled = false
    setGeolocationEnabled(false)
    setSupportMultipleWindows(false)
    blockNetworkLoads = true
  }
  CookieManager.getInstance().setAcceptThirdPartyCookies(this, false)
  webViewClient = client
}

/** Replaces the page. `pictures` lets it load pictures over https and nothing else. */
internal fun WebView.show(html: String, client: LockedPage, pictures: Boolean) {
  stopLoading()
  client.pictures = pictures
  settings.blockNetworkLoads = !pictures
  loadDataWithBaseURL("about:blank", html, "text/html", "utf-8", null)
}

/** What the web view asks for with a picture, and with nothing else: a style sheet, a font, a film or a frame name other types. */
private fun WebResourceRequest.asksForPicture() =
  requestHeaders.entries.any { (name, value) -> name.equals("Accept", ignoreCase = true) && value.trimStart().startsWith("image/") }

/** The second guard, behind the policy in the page: what is not allowed is answered here instead of by a server. */
internal abstract class LockedPage : WebViewClient() {
  /** Read on a thread of the web view. */
  @Volatile var pictures = false

  /** The person tapped a link, which the page never follows. */
  open fun onTapped(link: Uri) = Unit

  /** The process of the page ended: a crash, or the system needed the memory. Its web view is of no more use. */
  abstract fun onGone()

  final override fun shouldOverrideUrlLoading(view: WebView, request: WebResourceRequest): Boolean {
    if (request.isForMainFrame && request.hasGesture()) onTapped(request.url)
    return true
  }

  final override fun shouldInterceptRequest(view: WebView, request: WebResourceRequest): WebResourceResponse? {
    val allowed = when (request.url.scheme?.lowercase()) {
      "data", "about", "blob" -> true
      "https" -> pictures && !request.isForMainFrame && request.method == "GET" && request.asksForPicture()
      else -> false
    }
    return if (allowed) null else WebResourceResponse("text/plain", "utf-8", 403, "Blocked", emptyMap(), ByteArrayInputStream(ByteArray(0)))
  }

  /** Without this, a crash of the page would end the app. */
  final override fun onRenderProcessGone(view: WebView, detail: RenderProcessGoneDetail): Boolean {
    onGone()
    return true
  }
}
