package com.ferryx.mailwebview

import expo.modules.kotlin.Promise
import expo.modules.kotlin.exception.Exceptions
import expo.modules.kotlin.functions.Queues
import expo.modules.kotlin.modules.Module
import expo.modules.kotlin.modules.ModuleDefinition

class FerryxMailWebviewModule : Module() {
  private var offline: OfflinePage? = null

  override fun definition() = ModuleDefinition {
    Name("FerryxMailWebview")

    AsyncFunction("run") { input: String, timeoutMs: Int, promise: Promise ->
      val page = offline ?: OfflinePage((appContext.reactContext ?: throw Exceptions.ReactContextLost()).applicationContext).also { offline = it }
      page.run(input, timeoutMs.toLong(), promise)
    }.runOnQueue(Queues.MAIN)

    AsyncFunction("print") { html: String, title: String, promise: Promise ->
      PrintedPage(appContext.currentActivity ?: throw Exceptions.MissingActivity(), title, promise).print(html)
    }.runOnQueue(Queues.MAIN)

    OnActivityDestroys {
      offline?.close()
      offline = null
    }

    View(MessageView::class) {
      Events("onHeight", "onLink", "onFailed")
      Prop("page") { view: MessageView, page: MessagePage -> view.show(page) }
      OnViewDestroys { view: MessageView -> view.release() }
    }
  }
}
