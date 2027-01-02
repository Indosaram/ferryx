package com.ferryx.mobile

import android.content.Context
import com.google.android.gms.tasks.Tasks
import com.google.firebase.messaging.FirebaseMessaging
import java.util.concurrent.TimeUnit

/** The FCM token. Rust looks it up under this name (crates/ferryx-mobile-ffi/src/push/android.rs). */
object FcmTokenSource {
  /** Blocks. Only after the person allowed alerts, because it turns automatic tokens on. */
  @JvmStatic
  fun fetch(context: Context): String {
    val messaging = FirebaseMessaging.getInstance()
    messaging.isAutoInitEnabled = true
    return Tasks.await(messaging.token, 30, TimeUnit.SECONDS)
  }
}
