package com.ferryx.core

import android.content.Context
import android.util.Log

/**
 * Gives Rust the application context. `Application.onCreate` calls this (the config plugin adds the
 * call), so a service, a worker or a broadcast that starts the process without an activity finds
 * Rust ready.
 */
object RustContext {
  /** Why the last initialization failed, or null. */
  @Volatile
  @JvmStatic
  var failure: Throwable? = null
    private set

  /** [failure] as JavaScript gets it. */
  @JvmStatic
  fun failureText(): String? =
    // No message: it can hold paths of the device. logcat has it all.
    failure?.let { "${it.javaClass.simpleName}: Rust could not start; see logcat" }

  private external fun nativeInitialize(context: Context)

  @JvmStatic
  fun initialize(context: Context) {
    // Runs in Application.onCreate, where a throw would end every start of the app. The calls
    // that need Rust fail in JavaScript instead.
    try {
      System.loadLibrary("ferryx_mobile_ffi")
      nativeInitialize(context)
      failure = null
      Log.i("ferryx-core", "Rust context ready")
    } catch (error: Throwable) {
      failure = error
      Log.e("ferryx-core", "Rust context failed to initialize", error)
    }
  }
}
