package com.ferryx.crash

import android.app.Activity
import android.app.ActivityManager
import android.app.Application
import android.app.ApplicationExitInfo
import android.content.Context
import android.content.SharedPreferences
import android.os.Build
import android.os.Bundle
import android.os.Handler
import android.os.Looper
import org.json.JSONArray
import org.json.JSONObject
import java.io.File
import java.util.concurrent.CountDownLatch
import java.util.concurrent.TimeUnit
import kotlin.concurrent.thread

/**
 * Captures crashes and hangs into files that are not backed up, and only while the user has turned
 * it on. Java and JavaScript crashes come from the uncaught exception handler, hangs from a
 * watchdog on the main thread, native crashes and ANRs from the system's exit records (Android 11
 * and 12 and later), read at the next start. Nothing is sent anywhere.
 */
object CrashReporter {
  private const val ENABLED_AT = "enabledAt"
  private const val IMPORTED_UNTIL = "importedUntil"
  private const val REPORT_LIMIT = 20
  private const val HANG_MILLIS = 5_000L
  private const val PING_EVERY_MILLIS = 1_000L

  private lateinit var application: Application
  private lateinit var preferences: SharedPreferences
  private val main = Handler(Looper.getMainLooper())
  private var resumedActivities = 0
  @Volatile private var watchdog: Thread? = null

  private val directory: File
    get() = File(application.noBackupFilesDir, "ferryx-crash").apply { mkdirs() }

  fun start(app: Application) {
    application = app
    preferences = app.getSharedPreferences("ferryx-crash", Context.MODE_PRIVATE)
    val previous = Thread.getDefaultUncaughtExceptionHandler()
    Thread.setDefaultUncaughtExceptionHandler { thread, error ->
      try {
        if (isEnabled()) writeThrowable(thread, error)
      } finally {
        previous?.uncaughtException(thread, error)
      }
    }
    app.registerActivityLifecycleCallbacks(object : Application.ActivityLifecycleCallbacks {
      override fun onActivityResumed(activity: Activity) {
        resumedActivities++
        watch()
      }

      override fun onActivityPaused(activity: Activity) {
        resumedActivities--
        watch()
      }

      override fun onActivityCreated(activity: Activity, state: Bundle?) = Unit
      override fun onActivityStarted(activity: Activity) = Unit
      override fun onActivityStopped(activity: Activity) = Unit
      override fun onActivitySaveInstanceState(activity: Activity, state: Bundle) = Unit
      override fun onActivityDestroyed(activity: Activity) = Unit
    })
    if (isEnabled()) importExits()
  }

  fun isEnabled(): Boolean = preferences.getLong(ENABLED_AT, 0) > 0

  fun setEnabled(enabled: Boolean) {
    if (enabled == isEnabled()) return
    preferences.edit().apply {
      if (enabled) putLong(ENABLED_AT, System.currentTimeMillis()) else remove(ENABLED_AT).remove(IMPORTED_UNTIL)
    }.commit()
    if (!enabled) clear()
    main.post(::watch)
  }

  fun reports(): List<String> = directory.listFiles().orEmpty().sortedBy { it.name }.map { it.readText() }

  fun clear() {
    directory.listFiles().orEmpty().forEach { it.delete() }
  }

  private fun report(kind: String, time: Long): JSONObject {
    val info = application.packageManager.getPackageInfo(application.packageName, 0)
    @Suppress("DEPRECATION")
    val build = if (Build.VERSION.SDK_INT >= 28) info.longVersionCode else info.versionCode.toLong()
    return JSONObject().put("kind", kind).put("time", time).put("appVersion", info.versionName)
      .put("build", build.toString()).put("os", "android ${Build.VERSION.SDK_INT}").put("device", Build.MODEL)
  }

  @Synchronized
  private fun save(report: JSONObject) {
    File(directory, "${report.getLong("time")}-${report.getString("kind")}.json").writeText(report.toString())
    directory.listFiles().orEmpty().sortedByDescending { it.name }.drop(REPORT_LIMIT).forEach { it.delete() }
  }

  private fun writeThrowable(thread: Thread, error: Throwable) {
    val causes = Scrub.causes(error)
    val jsFrames = generateSequence(error) { it.cause }.take(5)
      .firstOrNull { it.javaClass.name.endsWith(".JavascriptException") }?.let { Scrub.jsFrames(it.message) }
    val report = report(if (jsFrames == null) "java" else "js", System.currentTimeMillis())
      .put("thread", if (thread === Looper.getMainLooper().thread) "main" else "other")
      .put("exceptions", JSONArray(causes.map { JSONObject().put("type", it.type).put("frames", JSONArray(it.frames)) }))
    if (jsFrames != null) report.put("jsFrames", JSONArray(jsFrames))
    save(report)
  }

  /** Runs the watchdog only while the user can see the app and capture is on. Main thread only. */
  private fun watch() {
    val wanted = resumedActivities > 0 && isEnabled()
    if (!wanted) {
      watchdog?.interrupt()
      watchdog = null
    } else if (watchdog == null) {
      watchdog = thread(name = "ferryx-hang-watchdog", isDaemon = true) {
        try {
          while (!Thread.currentThread().isInterrupted) {
            val answered = CountDownLatch(1)
            main.post(answered::countDown)
            if (!answered.await(HANG_MILLIS, TimeUnit.MILLISECONDS)) {
              val frames = Looper.getMainLooper().thread.stackTrace.take(60).map(Scrub::frame)
              save(report("hang", System.currentTimeMillis()).put("thread", "main").put("frames", JSONArray(frames)))
              answered.await() // one report for one hang
            }
            Thread.sleep(PING_EVERY_MILLIS)
          }
        } catch (_: InterruptedException) {
          // Stopped: the app left the screen or capture was turned off.
        }
      }
    }
  }

  private fun importExits() {
    if (Build.VERSION.SDK_INT < 30) return
    val since = maxOf(preferences.getLong(ENABLED_AT, 0), preferences.getLong(IMPORTED_UNTIL, 0))
    val exits = application.getSystemService(ActivityManager::class.java)
      .getHistoricalProcessExitReasons(application.packageName, 0, REPORT_LIMIT)
      .filter { it.timestamp > since }
    for (exit in exits) {
      when (exit.reason) {
        ApplicationExitInfo.REASON_CRASH_NATIVE -> {
          val report = report("native", exit.timestamp)
          // The tombstone is offered from Android 12 on; before that only the signal is known.
          val tombstone = if (Build.VERSION.SDK_INT >= 31) exit.traceInputStream?.use { Tombstone.parse(it.readBytes()) } else null
          report.put("signal", tombstone?.signal ?: "signal ${exit.status}")
          tombstone?.let { report.put("frames", JSONArray(it.frames)) }
          save(report)
        }
        ApplicationExitInfo.REASON_ANR -> save(report("anr", exit.timestamp))
      }
    }
    exits.maxOfOrNull { it.timestamp }?.let { preferences.edit().putLong(IMPORTED_UNTIL, it).apply() }
  }
}
