package com.ferryx.mail

import android.content.Context
import androidx.core.content.FileProvider

/** Its own class, so that its manifest entry does not merge with the provider of another library. */
class MailFileProvider : FileProvider()

/** The activity the launcher opens; its class has another package in each variant of the app. */
fun launcherActivity(context: Context): Class<*> {
  val component = context.packageManager.getLaunchIntentForPackage(context.packageName)?.component
  return Class.forName(checkNotNull(component) { "the app has no launcher activity" }.className)
}
