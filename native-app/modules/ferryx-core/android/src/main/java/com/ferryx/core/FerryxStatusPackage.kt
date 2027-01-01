package com.ferryx.core

import com.facebook.react.BaseReactPackage
import com.facebook.react.bridge.NativeModule
import com.facebook.react.bridge.ReactApplicationContext
import com.facebook.react.bridge.ReactContextBaseJavaModule
import com.facebook.react.module.model.ReactModuleInfo
import com.facebook.react.module.model.ReactModuleInfoProvider

private const val NAME = "FerryxStatus"

/** Tells JavaScript why Rust is not ready. It uses no Rust, so it answers when Rust cannot. */
class FerryxStatusModule(context: ReactApplicationContext) : ReactContextBaseJavaModule(context) {
  override fun getName() = NAME

  override fun getConstants(): Map<String, Any> =
    RustContext.failureText()?.let { mapOf("initFailure" to it) } ?: emptyMap()
}

class FerryxStatusPackage : BaseReactPackage() {
  override fun getModule(name: String, reactContext: ReactApplicationContext): NativeModule? =
    if (name == NAME) FerryxStatusModule(reactContext) else null

  override fun getReactModuleInfoProvider() = ReactModuleInfoProvider {
    mapOf(NAME to ReactModuleInfo(NAME, FerryxStatusModule::class.java.name, false, false, false, false))
  }
}
