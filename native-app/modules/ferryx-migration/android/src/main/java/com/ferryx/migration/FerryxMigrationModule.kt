package com.ferryx.migration

import android.os.Handler
import android.os.Looper
import expo.modules.kotlin.Promise
import expo.modules.kotlin.exception.Exceptions
import expo.modules.kotlin.functions.Queues
import expo.modules.kotlin.modules.Module
import expo.modules.kotlin.modules.ModuleDefinition

class FerryxMigrationModule : Module() {
  private val main = Handler(Looper.getMainLooper())
  /** Used on the main thread. It answers a second stop with nothing. */
  private var page: OldOriginPage? = null

  override fun definition() = ModuleDefinition {
    Name("FerryxMigration")

    AsyncFunction("runInOldOrigin") { html: String, promise: Promise ->
      val context = appContext.reactContext ?: throw Exceptions.ReactContextLost()
      page = OldOriginPage(html, promise).also { it.load(context) }
    }.runOnQueue(Queues.MAIN)

    Function("stopOldOrigin") { stop() }

    OnDestroy { stop() }
  }

  private fun stop() {
    main.post {
      page?.stop()
      page = null
    }
  }
}
