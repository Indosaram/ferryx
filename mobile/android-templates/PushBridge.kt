package com.ferryx.mobile

import android.Manifest
import android.content.Context
import android.content.pm.PackageManager
import android.os.Build
import android.os.Looper
import android.util.Log
import androidx.activity.ComponentActivity
import androidx.activity.result.ActivityResultLauncher
import androidx.activity.result.contract.ActivityResultContracts
import androidx.core.app.NotificationManagerCompat
import androidx.core.content.ContextCompat
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import java.util.concurrent.CountDownLatch
import org.json.JSONObject

/**
 * The one way from Android into the native push hooks (`mobile/src-tauri/src/push/android.rs`),
 * also in a process started without the activity, plus the notification permission prompt.
 * It must not reference Firebase: builds without google-services.json include it too.
 */
object PushBridge {
    private const val TAG = "FerryxPush"

    init {
        System.loadLibrary("ferryx_mobile_lib")
    }

    @Volatile private var launcher: ActivityResultLauncher<String>? = null
    private var pending: CountDownLatch? = null

    /** Called from MainActivity.onCreate, before the activity starts, as the result API requires. */
    @JvmStatic
    fun attach(activity: ComponentActivity) {
        launcher = activity.registerForActivityResult(ActivityResultContracts.RequestPermission()) { settle() }
        activity.lifecycle.addObserver(LifecycleEventObserver { _, event ->
            if (event == Lifecycle.Event.ON_DESTROY && !activity.isChangingConfigurations) {
                launcher = null
                settle()
            }
        })
    }

    private fun settle() {
        synchronized(this) { pending.also { pending = null } }?.countDown()
    }

    /** Whether notifications are allowed, asking first on Android 13+. Blocks a worker thread. */
    @JvmStatic
    fun requestPermission(context: Context): Boolean {
        if (Build.VERSION.SDK_INT < Build.VERSION_CODES.TIRAMISU || granted(context)) {
            return NotificationManagerCompat.from(context).areNotificationsEnabled()
        }
        check(Looper.myLooper() != Looper.getMainLooper()) { "PUSH_PERMISSION_ON_MAIN_THREAD" }
        val done = synchronized(this) { pending ?: CountDownLatch(1).also { pending = it } }
        ContextCompat.getMainExecutor(context).execute {
            val current = launcher
            if (current == null) settle() else current.launch(Manifest.permission.POST_NOTIFICATIONS)
        }
        done.await()
        return granted(context)
    }

    private fun granted(context: Context): Boolean =
        ContextCompat.checkSelfPermission(context, Manifest.permission.POST_NOTIFICATIONS) ==
            PackageManager.PERMISSION_GRANTED

    /** Returns within the FCM execution window, with the native outcome code. */
    fun signal(context: Context, data: Map<String, String>): Int {
        val code = nativeOnSignal(context.applicationContext, JSONObject(data).toString())
        Log.i(TAG, "signal ${data["kind"]} finished with $code")
        return code
    }

    fun deletedMessages(context: Context): Int {
        val code = nativeOnDeletedMessages(context.applicationContext)
        Log.i(TAG, "sync after deleted messages finished with $code")
        return code
    }

    fun periodic(context: Context) {
        val code = nativeOnPeriodic(context.applicationContext)
        Log.i(TAG, "periodic sync finished with $code")
    }

    fun newToken(context: Context, token: String) {
        nativeOnToken(context.applicationContext, token)
    }

    @JvmStatic
    private external fun nativeOnSignal(context: Context, data: String): Int

    @JvmStatic
    private external fun nativeOnDeletedMessages(context: Context): Int

    @JvmStatic
    private external fun nativeOnPeriodic(context: Context): Int

    @JvmStatic
    private external fun nativeOnToken(context: Context, token: String)
}
