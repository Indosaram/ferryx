package com.ferryx.scanner

import android.content.Context
import android.os.Handler
import android.os.Looper
import android.util.Log
import com.google.android.gms.common.moduleinstall.InstallStatusListener
import com.google.android.gms.common.moduleinstall.ModuleInstall
import com.google.android.gms.common.moduleinstall.ModuleInstallRequest
import com.google.android.gms.common.moduleinstall.ModuleInstallStatusUpdate
import com.google.android.gms.common.moduleinstall.ModuleInstallStatusUpdate.InstallState
import com.google.mlkit.common.MlKitException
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
  override fun definition() = ModuleDefinition {
    Name("FerryxScanner")

    AsyncFunction("prepare") { promise: Promise -> prepare(promise) }.runOnQueue(Queues.MAIN)

    AsyncFunction("scan") { promise: Promise ->
      scanner(appContext.currentActivity ?: throw Exceptions.MissingActivity()).startScan()
        .addOnSuccessListener { code -> promise.resolve(code.rawValue ?: "") }
        .addOnCanceledListener { promise.resolve(null) }
        .addOnFailureListener { error ->
          // Play services can call the module installed a little before the scanner agrees.
          if ((error as? MlKitException)?.errorCode == MlKitException.UNAVAILABLE) {
            promise.reject(CodedException("SCANNER_DOWNLOADING", "Play services are still downloading it", error))
          } else {
            refuse(promise, "it did not open", error)
          }
        }
    }.runOnQueue(Queues.MAIN)
  }

  private fun scanner(context: Context): GmsBarcodeScanner =
    GmsBarcodeScanning.getClient(context, GmsBarcodeScannerOptions.Builder().setBarcodeFormats(Barcode.FORMAT_QR_CODE).build())

  /**
   * Play services download the scanner once. The store asks for it with the app, but it may still be on its way,
   * and a scanner that is not there refuses to open instead of waiting. Everything here runs on the main thread.
   */
  private fun prepare(promise: Promise) {
    val context = appContext.reactContext ?: throw Exceptions.ReactContextLost()
    val modules = ModuleInstall.getClient(context)
    val clock = Handler(Looper.getMainLooper())
    var waiting = true
    lateinit var installed: InstallStatusListener

    fun settle(next: () -> Unit) {
      if (!waiting) return
      waiting = false
      clock.removeCallbacksAndMessages(null)
      modules.unregisterListener(installed)
      next()
    }

    fun giveUp(why: String, error: Throwable? = null) = settle { refuse(promise, why, error) }

    installed = InstallStatusListener { update: ModuleInstallStatusUpdate ->
      when (update.installState) {
        InstallState.STATE_COMPLETED -> settle { promise.resolve(null) }
        InstallState.STATE_FAILED, InstallState.STATE_CANCELED ->
          giveUp("Play services did not install it: state ${update.installState}, error ${update.errorCode}")
      }
    }
    clock.postDelayed({ giveUp("Play services did not install it in time") }, INSTALL_LIMIT_MS)
    modules.installModules(ModuleInstallRequest.newBuilder().addApi(scanner(context)).setListener(installed).build())
      .addOnSuccessListener { answer -> if (answer.areModulesAlreadyInstalled()) settle { promise.resolve(null) } }
      .addOnFailureListener { error -> giveUp("Play services cannot install it", error) }
  }

  private fun refuse(promise: Promise, why: String, error: Throwable?) {
    Log.w("FerryxScanner", why, error)
    promise.reject(CodedException("SCANNER_UNAVAILABLE", why, error))
  }

  private companion object {
    const val INSTALL_LIMIT_MS = 30_000L
  }
}
