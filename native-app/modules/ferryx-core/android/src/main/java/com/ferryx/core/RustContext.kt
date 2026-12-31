package com.ferryx.core

import android.content.Context
import android.util.Log

/**
 * Gives Rust the application context. `Application.onCreate` calls this (the config plugin adds the
 * call), so a service, a worker or a broadcast that starts the process without an activity finds
 * Rust ready.
 */
object RustContext {
  init {
    System.loadLibrary("ferryx_mobile_ffi")
  }

  private external fun nativeInitialize(context: Context)

  @JvmStatic
  fun initialize(context: Context) {
    nativeInitialize(context)
    Log.i("ferryx-core", "Rust context ready")
  }
}
