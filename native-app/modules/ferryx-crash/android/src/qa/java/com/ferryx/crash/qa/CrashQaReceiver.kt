package com.ferryx.crash.qa

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.os.Process
import android.util.Log
import com.ferryx.crash.CrashReporter
import com.ferryx.crash.FerryxCrashModule
import java.io.File

/**
 * QA builds only:
 *   adb shell am broadcast -n <package>/com.ferryx.crash.qa.CrashQaReceiver --es do <action> [--es plant <text>]
 * The planted text stands for a prompt, terminal text and a token that must not reach a report.
 */
class CrashQaReceiver : BroadcastReceiver() {
  override fun onReceive(context: Context, intent: Intent) {
    val action = intent.getStringExtra("do") ?: return
    val plant = intent.getStringExtra("plant") ?: ""
    Log.i(TAG, "action $action")
    when (action) {
      "optin" -> CrashReporter.setEnabled(true)
      "optout" -> CrashReporter.setEnabled(false)
      "native" -> {
        Thread.currentThread().name = plant.ifEmpty { "main" }
        Process.sendSignal(Process.myPid(), SIGSEGV)
      }
      // Holds the main thread for longer than the watchdog allows; the time is what is under test.
      "hang" -> hang(plant)
      "js" -> FerryxCrashModule.current?.sendEvent("onQaCrash", mapOf("message" to plant))
        ?: Log.e(TAG, "the module is not loaded")
      // The stored files, byte for byte, where adb can read them.
      "export" -> {
        val target = File(context.getExternalFilesDir(null), "crash-reports")
        target.deleteRecursively()
        target.mkdirs()
        CrashReporter.reports().forEachIndexed { index, report -> File(target, "$index.json").writeText(report) }
        Log.i(TAG, "exported ${CrashReporter.reports().size} to $target")
      }
    }
  }

  private fun hang(planted: String) {
    Thread.sleep(HANG_MILLIS)
    Log.i(TAG, "hang over, ${planted.length} planted characters were on the stack")
  }

  private companion object {
    const val TAG = "FerryxCrashQA"
    const val SIGSEGV = 11
    const val HANG_MILLIS = 8_000L
  }
}
