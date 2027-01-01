package com.ferryx.crash

import expo.modules.kotlin.modules.Module
import expo.modules.kotlin.modules.ModuleDefinition

class FerryxCrashModule : Module() {
  override fun definition() = ModuleDefinition {
    Name("FerryxCrash")
    // Sent only by the QA build's trigger.
    Events("onQaCrash")

    OnCreate { current = this@FerryxCrashModule }

    Function("setEnabled") { enabled: Boolean -> CrashReporter.setEnabled(enabled) }
    Function("isEnabled") { CrashReporter.isEnabled() }
    AsyncFunction("listReports") { CrashReporter.reports() }
    Function("clearReports") { CrashReporter.clear() }
  }

  companion object {
    @Volatile var current: FerryxCrashModule? = null
  }
}
