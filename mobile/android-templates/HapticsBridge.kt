package com.ferryx.mobile

import android.app.Activity
import android.content.Context
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.view.HapticFeedbackConstants

/**
 * Native Android haptic feedback bridge invoked from Rust (`mobile/src-tauri/src/haptics.rs`).
 *
 * Maps Ferryx semantic [HapticStyle] names to [HapticFeedbackConstants] with API-level guards
 * and safe fallbacks down to `minSdkVersion: 24`. If the passed [Context] is not an [Activity]
 * or has no attached decor view, the call is a safe no-op.
 */
object HapticsBridge {
  private val mainHandler = Handler(Looper.getMainLooper())

  @JvmStatic
  fun trigger(context: Context, style: String) {
    val constant = feedbackConstantFor(style)
    mainHandler.post {
      try {
        val activity = context as? Activity ?: return@post
        val decorView = activity.window?.decorView ?: return@post
        decorView.performHapticFeedback(constant)
      } catch (_: Throwable) {
        // Best-effort feedback only; never crash the app if haptics are unavailable.
      }
    }
  }

  private fun feedbackConstantFor(style: String): Int = when (style) {
    "selection" -> if (Build.VERSION.SDK_INT >= 34) {
      HapticFeedbackConstants.SEGMENT_TICK
    } else {
      HapticFeedbackConstants.CLOCK_TICK
    }
    "light" -> HapticFeedbackConstants.CLOCK_TICK
    "medium" -> HapticFeedbackConstants.CONTEXT_CLICK
    "heavy" -> HapticFeedbackConstants.LONG_PRESS
    "success" -> if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
      HapticFeedbackConstants.CONFIRM
    } else {
      HapticFeedbackConstants.CONTEXT_CLICK
    }
    "warning" -> HapticFeedbackConstants.VIRTUAL_KEY
    "error" -> if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) {
      HapticFeedbackConstants.REJECT
    } else {
      HapticFeedbackConstants.LONG_PRESS
    }
    else -> HapticFeedbackConstants.CLOCK_TICK
  }
}
