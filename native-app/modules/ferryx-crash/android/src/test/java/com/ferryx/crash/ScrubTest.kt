package com.ferryx.crash

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Test
import java.io.ByteArrayOutputStream

class ScrubTest {
  private val planted = "PLANTED-prompt ls -la ~/secret sk-ant-PLANTEDTOKEN"

  @Test fun keepsTypesAndFramesOfEveryCauseAndNoMessage() {
    val causes = Scrub.causes(RuntimeException(planted, IllegalStateException(planted)))
    assertEquals(listOf("java.lang.RuntimeException", "java.lang.IllegalStateException"), causes.map { it.type })
    assertFalse(causes.toString().contains("PLANTED"))
  }

  @Test fun readsOnlyFrameLinesAfterTheLastStackMarker() {
    val message = "Error: $planted, stack:\nPLANTED@1:1\n, stack:\nanonymous@1:2345\n  value@12:7\n$planted\n"
    assertEquals(listOf("anonymous@1:2345", "value@12:7"), Scrub.jsFrames(message))
    assertEquals(emptyList<String>(), Scrub.jsFrames("Error: $planted\nPLANTED@1:1"))
  }

  @Test fun readsSignalAndCrashingThreadFramesFromATombstone() {
    val frame = message { number(1, 0x1a2b); text(4, "abort"); number(5, 12); text(6, "/apex/lib64/bionic/libc.so"); text(8, "0123abcd4567") }
    val thread = message { number(1, 42); text(2, planted); bytes(4, frame); text(7, planted) }
    val tombstone = message {
      number(6, 42)
      bytes(10, message { number(1, 11); text(2, "SIGSEGV") })
      text(14, planted)
      bytes(16, message { number(1, 7); bytes(2, message { bytes(4, message { text(4, "other") }) }) })
      bytes(16, message { number(1, 42); bytes(2, thread) })
    }
    val crash = Tombstone.parse(tombstone)
    assertEquals("SIGSEGV", crash.signal)
    assertEquals(listOf("libc.so pc 0x1a2b abort+12 build 0123abcd4567"), crash.frames)
    assertEquals(emptyList<String>(), Tombstone.parse(tombstone.copyOf(3)).frames)
  }

  private class Message {
    val out = ByteArrayOutputStream()
    private fun varint(value: Long) {
      var rest = value
      while (rest >= 0x80) {
        out.write((rest.toInt() and 0x7f) or 0x80)
        rest = rest ushr 7
      }
      out.write(rest.toInt())
    }
    fun number(field: Int, value: Long) { varint((field shl 3).toLong()); varint(value) }
    fun bytes(field: Int, value: ByteArray) { varint((field shl 3 or 2).toLong()); varint(value.size.toLong()); out.write(value) }
    fun text(field: Int, value: String) = bytes(field, value.toByteArray())
  }

  private fun message(build: Message.() -> Unit): ByteArray = Message().apply(build).out.toByteArray()
}
