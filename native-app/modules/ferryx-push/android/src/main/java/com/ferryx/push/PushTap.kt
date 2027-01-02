package com.ferryx.push

import android.content.Intent
import com.ferryx.mobile.NotificationTapBridge

/** The link of a tapped alert. JavaScript checks it; nothing here trusts it. */
internal object PushTap {
  const val LINK = NotificationTapBridge.DEEP_LINK_EXTRA
  const val GRANT = "ferryx_grant"

  /** Once per tap: opening the app again from the recent apps brings the same intent. */
  fun take(intent: Intent?): Map<String, String>? {
    val link = intent?.getStringExtra(LINK)
    if (link.isNullOrEmpty() || intent.flags and Intent.FLAG_ACTIVITY_LAUNCHED_FROM_HISTORY != 0) return null
    val grant = intent.getStringExtra(GRANT).orEmpty()
    intent.removeExtra(LINK)
    return mapOf("url" to link, "grant" to grant)
  }
}
