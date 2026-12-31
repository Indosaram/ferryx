package com.ferryx.migration

import expo.modules.kotlin.Promise
import expo.modules.kotlin.exception.Exceptions
import expo.modules.kotlin.functions.Queues
import expo.modules.kotlin.modules.Module
import expo.modules.kotlin.modules.ModuleDefinition

class FerryxMigrationModule : Module() {
  override fun definition() = ModuleDefinition {
    Name("FerryxMigration")

    AsyncFunction("runInOldOrigin") { html: String, timeoutMs: Int, promise: Promise ->
      val context = appContext.reactContext ?: throw Exceptions.ReactContextLost()
      OldOriginPage(html, promise).load(context, timeoutMs.toLong())
    }.runOnQueue(Queues.MAIN)
  }
}
