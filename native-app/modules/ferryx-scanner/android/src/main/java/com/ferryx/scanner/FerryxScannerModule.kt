package com.ferryx.scanner

import android.app.Activity
import android.os.Handler
import android.os.Looper
import android.util.Log
import com.google.android.gms.common.moduleinstall.InstallStatusListener
import com.google.android.gms.common.moduleinstall.ModuleInstall
import com.google.android.gms.common.moduleinstall.ModuleInstallRequest
import com.google.android.gms.common.moduleinstall.ModuleInstallStatusUpdate
import com.google.android.gms.common.moduleinstall.ModuleInstallStatusUpdate.InstallState
import com.google.mlkit.vision.barcode.common.Barcode
import com.google.mlkit.vision.codescanner.GmsBarcodeScanner
import com.google.mlkit.vision.codescanner.GmsBarcodeScannerOptions
import com.google.mlkit.vision.codescanner.GmsBarcodeScanning
import expo.modules.kotlin.Promise
import expo.modules.kotlin.exception.CodedException
import expo.modules.kotlin.exception.Exceptions
import expo.modules.kotlin.functions.Queues
import expo.modules.kotlin.modules.Module
import expo.modules.kotlin.modules.ModuleDefinition

class FerryxScannerModule : Module() {
  private val mainClock = Handler(Looper.getMainLooper())
  private var cancelPending: (() -> Unit)? = null

  override fun definition() = ModuleDefinition {
    Name("FerryxScanner")

    AsyncFunction("scan") { promise: Promise ->
      val activity = appContext.currentActivity ?: throw Exceptions.MissingActivity()
      val options = GmsBarcodeScannerOptions.Builder().setBarcodeFormats(Barcode.FORMAT_QR_CODE).build()
      whenInstalled(activity, GmsBarcodeScanning.getClient(activity, options), promise)
    }.runOnQueue(Queues.MAIN)

    AsyncFunction("cancel") {
      cancelPending?.invoke()
    }.runOnQueue(Queues.MAIN)

    OnDestroy {
      mainClock.post { cancelPending?.invoke() }
    }
  }

  /**
   * Play services download the scanner once. The store asks for it with the app, but it may still be on its way,
   * and a scanner that is not there refuses to open instead of waiting. Everything here runs on the main thread.
   */
  private fun whenInstalled(activity: Activity, scanner: GmsBarcodeScanner, promise: Promise) {
    cancelPending?.invoke()
    val modules = ModuleInstall.getClient(appContext.reactContext ?: throw Exceptions.ReactContextLost())
    val clock = Handler(Looper.getMainLooper())
    var waiting = true
    lateinit var installed: InstallStatusListener

    fun settle(next: () -> Unit) {
      if (!waiting) return
      waiting = false
      cancelPending = null
      clock.removeCallbacksAndMessages(null)
      modules.unregisterListener(installed)
      next()
    }

    fun launch() = settle {
      if (appContext.currentActivity === activity && !activity.isFinishing && !activity.isDestroyed) {
        open(scanner, promise)
      } else {
        promise.resolve(null)
      }
    }

    fun giveUp(why: String, error: Throwable? = null) = settle { refuse(promise, why, error) }

    cancelPending = { settle { promise.resolve(null) } }
    installed = InstallStatusListener { update: ModuleInstallStatusUpdate ->
      when (update.installState) {
        InstallState.STATE_COMPLETED -> launch()
        InstallState.STATE_FAILED, InstallState.STATE_CANCELED ->
          giveUp("Play services did not install it: state ${update.installState}, error ${update.errorCode}")
      }
    }
    clock.postDelayed({ giveUp("Play services did not install it in time") }, INSTALL_LIMIT_MS)
    modules.installModules(ModuleInstallRequest.newBuilder().addApi(scanner).setListener(installed).build())
      .addOnSuccessListener { answer -> if (answer.areModulesAlreadyInstalled()) launch() }
      .addOnFailureListener { error -> giveUp("Play services cannot install it", error) }
  }

  private fun open(scanner: GmsBarcodeScanner, promise: Promise) {
    scanner.startScan()
      .addOnSuccessListener { code -> promise.resolve(code.rawValue ?: "") }
      .addOnCanceledListener { promise.resolve(null) }
      .addOnFailureListener { error -> refuse(promise, "it did not open", error) }
  }

  private fun refuse(promise: Promise, why: String, error: Throwable?) {
    Log.w("FerryxScanner", why, error)
    promise.reject(CodedException("SCANNER_UNAVAILABLE", why, error))
  }

  private companion object {
    const val INSTALL_LIMIT_MS = 30_000L
  }
}
