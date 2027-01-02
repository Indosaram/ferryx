package com.ferryx.push

import android.Manifest
import android.app.NotificationManager
import android.content.Context
import android.content.Intent
import android.os.Build
import android.provider.Settings
import androidx.core.app.NotificationManagerCompat
import com.ferryx.mobile.NotificationTapBridge
import com.ferryx.mobile.PushPayloadDecoder
import expo.modules.interfaces.permissions.PermissionsStatus
import expo.modules.kotlin.Promise
import expo.modules.kotlin.exception.CodedException
import expo.modules.kotlin.exception.Exceptions
import expo.modules.kotlin.modules.Module
import expo.modules.kotlin.modules.ModuleDefinition
import java.io.File
import java.lang.reflect.InvocationTargetException
import java.security.MessageDigest
import java.security.SecureRandom

/** What the alert settings and the tap need from the system (modules/ferryx-push/index.ts). */
class FerryxPushModule : Module() {
  /** Arrived while JavaScript ran, or the one that started the app. */
  private var tap: Map<String, String>? = null

  override fun definition() = ModuleDefinition {
    Name("FerryxPush")

    Events("token", "tap", "captured")

    // Only a build with Firebase has the class.
    Constant("provider") { if (tokenSource() == null) null else "fcm" }

    OnCreate {
      PushReceiver.onToken = { sendEvent("token") }
    }

    OnDestroy {
      PushReceiver.onToken = null
    }

    OnNewIntent { intent ->
      PushTap.take(intent)?.let {
        tap = it
        sendEvent("tap")
      }
    }

    AsyncFunction("permission") { promise: Promise -> answerPermission(promise, ask = false) }

    AsyncFunction("askPermission") { promise: Promise -> answerPermission(promise, ask = true) }

    AsyncFunction("token") {
      val source = tokenSource() ?: throw CodedException("PUSH_UNSUPPORTED", "this build has no Firebase", null)
      // So that the person finds them in the settings before the first alert.
      PushReceiver.createChannels(context().getSystemService(NotificationManager::class.java))
      val token = try {
        source.getMethod("fetch", Context::class.java).invoke(null, context()) as String
      } catch (error: InvocationTargetException) {
        throw CodedException("PUSH_TOKEN_FAILED", error.targetException.message ?: "Firebase gave no token", error.targetException)
      }
      mapOf("token" to token, "sandbox" to false)
    }

    AsyncFunction("ensureSealKey") { grant: String ->
      val fresh = ByteArray(PushPayloadDecoder.KEY_LEN).also(SecureRandom()::nextBytes)
      NotificationTapBridge.ensurePushSealKey(context(), grant, PushPayloadDecoder.base64UrlEncode(fresh))
    }

    AsyncFunction("resetLedger") { grant: String -> NotificationTapBridge.resetPushSeqLedger(context(), grant) }

    AsyncFunction("forgetSealKey") { grant: String -> forgetSealKey(grant) }

    AsyncFunction("takeTap") {
      // The activity of a start by tap still has its intent.
      (tap ?: PushTap.take(appContext.currentActivity?.intent)).also { tap = null }
    }

    // Android tells nobody that the screen is recorded.
    AsyncFunction("captured") { false }

    AsyncFunction("openSettings") {
      val settings = if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
        Intent(Settings.ACTION_APP_NOTIFICATION_SETTINGS).putExtra(Settings.EXTRA_APP_PACKAGE, context().packageName)
      } else {
        Intent(Settings.ACTION_APPLICATION_DETAILS_SETTINGS, android.net.Uri.fromParts("package", context().packageName, null))
      }
      context().startActivity(settings.addFlags(Intent.FLAG_ACTIVITY_NEW_TASK))
    }
  }

  private fun context(): Context = appContext.reactContext ?: throw Exceptions.ReactContextLost()

  private fun tokenSource(): Class<*>? = try {
    Class.forName("com.ferryx.mobile.FcmTokenSource")
  } catch (_: ClassNotFoundException) {
    null
  }

  private fun answerPermission(promise: Promise, ask: Boolean) {
    val enabled = NotificationManagerCompat.from(context()).areNotificationsEnabled()
    // Before Android 13 there is no question: alerts are on until the person turns them off.
    if (enabled || Build.VERSION.SDK_INT < Build.VERSION_CODES.TIRAMISU) return promise.resolve(if (enabled) "granted" else "denied")
    val permissions = appContext.permissions ?: throw Exceptions.PermissionsModuleNotFound()
    val permission = Manifest.permission.POST_NOTIFICATIONS
    val answer = expo.modules.interfaces.permissions.PermissionsResponseListener { answers ->
      val response = answers[permission]
      promise.resolve(
        when {
          response?.status == PermissionsStatus.GRANTED -> "granted"
          response?.canAskAgain == true -> "ask"
          else -> "denied"
        },
      )
    }
    if (ask) permissions.askForPermissions(answer, permission) else permissions.getPermissions(answer, permission)
  }

  /** The file where NotificationTapBridge keeps the key of a grant; it has no way to remove one. */
  private fun forgetSealKey(grant: String) {
    val name = MessageDigest.getInstance("SHA-256").digest(PushPayloadDecoder.sealKeyPrefKey(grant).toByteArray())
      .joinToString("") { "%02x".format(it) }
    val file = File(context().noBackupFilesDir, "ferryx-push-seal/$name.bin")
    if (file.exists() && !file.delete()) throw CodedException("PUSH_KEY_KEPT", "the seal key could not be removed", null)
  }
}
