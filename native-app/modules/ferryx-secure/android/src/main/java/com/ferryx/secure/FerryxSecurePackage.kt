package com.ferryx.secure

import android.app.Activity
import android.content.Context
import android.os.Bundle
import androidx.fragment.app.FragmentActivity
import com.ferryx.mobile.BiometricSecretBridge
import expo.modules.core.interfaces.Package
import expo.modules.core.interfaces.ReactActivityLifecycleListener

/** Gives the secret store the activity that its biometric prompt is shown over. */
class FerryxSecurePackage : Package {
  override fun createReactActivityLifecycleListeners(activityContext: Context): List<ReactActivityLifecycleListener> =
    listOf(object : ReactActivityLifecycleListener {
      override fun onCreate(activity: Activity, savedInstanceState: Bundle?) =
        BiometricSecretBridge.attach(activity as FragmentActivity)
    })
}
