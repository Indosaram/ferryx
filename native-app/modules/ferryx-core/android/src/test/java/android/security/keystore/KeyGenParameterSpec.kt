package android.security.keystore

import java.security.spec.AlgorithmParameterSpec

/** In place of the class of android.jar, whose methods all return null in a test JVM. */
class KeyGenParameterSpec(val keystoreAlias: String) : AlgorithmParameterSpec {
  class Builder(private val alias: String, @Suppress("UNUSED_PARAMETER") purposes: Int) {
    fun setBlockModes(vararg modes: String) = this
    fun setEncryptionPaddings(vararg paddings: String) = this
    fun setKeySize(size: Int) = this
    fun setUserAuthenticationRequired(required: Boolean) = this
    fun build() = KeyGenParameterSpec(alias)
  }
}
