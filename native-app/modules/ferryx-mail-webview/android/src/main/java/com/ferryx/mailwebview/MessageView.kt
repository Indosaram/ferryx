package com.ferryx.mailwebview

import android.content.Context
import android.net.Uri
import android.view.View
import android.view.ViewGroup.LayoutParams
import android.webkit.WebView
import expo.modules.kotlin.AppContext
import expo.modules.kotlin.records.Field
import expo.modules.kotlin.records.Record
import expo.modules.kotlin.viewevent.EventDispatcher
import expo.modules.kotlin.views.ExpoView

/** One field for everything, so that a page is never shown with the permission of another. */
internal class MessagePage : Record {
  @Field val id: String = ""
  @Field val html: String = ""
  @Field val pictures: Boolean = false
}

/** Shows a prepared message in full height; the list around it scrolls. */
internal class MessageView(context: Context, appContext: AppContext) : ExpoView(context, appContext) {
  private val onHeight by EventDispatcher<Map<String, Any>>()
  private val onLink by EventDispatcher<Map<String, Any>>()
  private val onFailed by EventDispatcher<Map<String, Any>>()

  private var page: MessagePage? = null
  private var web: Page? = null
  private var revived = false
  /** False until the page of `page` replaced the one before it, whose height is not its own. */
  private var committed = false
  private var reported = 0
  private val fit = Runnable { fitToContent() }

  fun show(next: MessagePage) {
    // React may give the same page again, and loading it again would ask for its pictures again.
    if (page?.let { it.id == next.id && it.html == next.html && it.pictures == next.pictures } == true) return
    page = next
    revived = false
    load()
  }

  fun release() {
    removeCallbacks(fit)
    web?.let {
      removeView(it)
      it.destroy()
    }
    web = null
  }

  private fun load() {
    val page = page ?: return
    committed = false
    reported = 0
    val web = web ?: try {
      Page(context).also {
        web = it
        addView(it, LayoutParams(LayoutParams.MATCH_PARENT, LayoutParams.WRAP_CONTENT))
      }
    } catch (_: RuntimeException) {
      // The phone's web view is missing or is being updated.
      return onFailed(mapOf("id" to page.id))
    }
    web.show(page.html, client, page.pictures)
  }

  private val client = object : LockedPage() {
    override fun onTapped(link: Uri) {
      page?.let { onLink(mapOf("id" to it.id, "url" to link.toString())) }
    }

    override fun onGone() {
      release()
      val page = page ?: return
      if (revived) return onFailed(mapOf("id" to page.id))
      revived = true
      load()
    }

    override fun onPageCommitVisible(view: WebView, url: String) = onShown()
    override fun onPageFinished(view: WebView, url: String) = onShown()
  }

  private fun onShown() {
    committed = true
    post(fit)
  }

  override fun onLayout(changed: Boolean, left: Int, top: Int, right: Int, bottom: Int) = fitToContent()

  /** With a height that wraps its content, a web view measures the page at its width and asks for a layout when that changes. */
  private fun fitToContent() {
    val web = web ?: return
    if (width == 0) return
    web.measure(MeasureSpec.makeMeasureSpec(width, MeasureSpec.EXACTLY), MeasureSpec.makeMeasureSpec(0, MeasureSpec.UNSPECIFIED))
    val density = resources.displayMetrics.density
    val height = web.measuredHeight.coerceAtMost((MAX_HEIGHT * density).toInt())
    web.layout(0, 0, width, height)
    if (!committed || height == 0 || height == reported) return
    reported = height
    page?.let { onHeight(mapOf("id" to it.id, "height" to height / density)) }
  }

  private inner class Page(context: Context) : WebView(context) {
    init {
      overScrollMode = View.OVER_SCROLL_NEVER
      isVerticalScrollBarEnabled = false
      lockDown(client)
    }

    /** React Native lays out its own views only, so the request of this one ends here. */
    override fun requestLayout() {
      super.requestLayout()
      // WebView asks while it is still being made.
      if (this@MessageView.web === this) this@MessageView.post(fit)
    }
  }

  private companion object {
    /** In dp, as the old app had it: a longer message scrolls inside. */
    const val MAX_HEIGHT = 50_000
  }
}
