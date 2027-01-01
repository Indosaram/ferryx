package com.ferryx.scanner

import com.google.mlkit.vision.barcode.common.Barcode
import com.google.mlkit.vision.codescanner.GmsBarcodeScannerOptions
import com.google.mlkit.vision.codescanner.GmsBarcodeScanning
import expo.modules.kotlin.Promise
import expo.modules.kotlin.exception.CodedException
import expo.modules.kotlin.exception.Exceptions
import expo.modules.kotlin.modules.Module
import expo.modules.kotlin.modules.ModuleDefinition

class FerryxScannerModule : Module() {
  override fun definition() = ModuleDefinition {
    Name("FerryxScanner")

    AsyncFunction("scan") { promise: Promise ->
      val activity = appContext.currentActivity ?: throw Exceptions.MissingActivity()
      val options = GmsBarcodeScannerOptions.Builder().setBarcodeFormats(Barcode.FORMAT_QR_CODE).build()
      GmsBarcodeScanning.getClient(activity, options).startScan()
        .addOnSuccessListener { code -> promise.resolve(code.rawValue) }
        .addOnCanceledListener { promise.resolve(null) }
        .addOnFailureListener { error -> promise.reject(CodedException("SCANNER_UNAVAILABLE", "the scanner did not open", error)) }
    }
  }
}
