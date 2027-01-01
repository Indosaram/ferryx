package com.ferryx.core

import android.content.ContextWrapper
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertEquals
import org.junit.Test

// A test JVM has no phone library to load, which is the failure under test.
class RustContextTest {
  @Test
  fun aFailedInitializationIsKeptForJavaScriptAndDoesNotThrow() {
    RustContext.initialize(ContextWrapper(null))

    assertNotNull(RustContext.failure)
    assertEquals("UnsatisfiedLinkError: Rust could not start; see logcat", RustContext.failureText())
  }
}
