package com.ferryx.crash

/**
 * Reads the signal and the crashing thread's frames from a debuggerd tombstone (protobuf, AOSP
 * system/core/debuggerd/proto/tombstone.proto). Every other field is skipped.
 */
object Tombstone {
  data class Crash(val signal: String?, val frames: List<String>)

  private const val FRAME_LIMIT = 60
  private val SYMBOL = Regex("""[A-Za-z0-9_$.:<>~()\[\]*&, +=!-]{1,300}""")

  fun parse(bytes: ByteArray): Crash {
    val fields = fields(bytes)
    val tid = fields.firstOrNull { it.number == 6 }?.value
    val signal = fields.firstOrNull { it.number == 10 }?.let { info -> fields(info.bytes).string(2) }
    val thread = fields.filter { it.number == 16 }.map { fields(it.bytes) }
      .firstOrNull { entry -> entry.firstOrNull { it.number == 1 }?.value == tid }
      ?.firstOrNull { it.number == 2 }
    val frames = thread?.let { fields(it.bytes) }.orEmpty().filter { it.number == 4 }.take(FRAME_LIMIT).map { frame(fields(it.bytes)) }
    return Crash(signal?.takeIf { it.matches(Regex("SIG[A-Z0-9]{1,10}")) }, frames)
  }

  private fun frame(frame: List<Field>): String {
    val pc = frame.firstOrNull { it.number == 1 }?.value ?: 0
    val offset = frame.firstOrNull { it.number == 5 }?.value ?: 0
    val function = frame.string(4)?.takeIf(SYMBOL::matches)
    val file = frame.string(6)?.substringAfterLast('/')?.takeIf(SYMBOL::matches) ?: "?"
    val buildId = frame.string(8)?.takeIf { it.matches(Regex("[0-9a-f]{8,64}")) }
    return buildString {
      append(file).append(" pc 0x").append(java.lang.Long.toHexString(pc))
      if (function != null) append(' ').append(function).append('+').append(offset)
      if (buildId != null) append(" build ").append(buildId)
    }
  }

  private class Field(val number: Int, val value: Long, val bytes: ByteArray)

  private fun List<Field>.string(number: Int): String? = firstOrNull { it.number == number }?.bytes?.toString(Charsets.UTF_8)

  /** The fields of one message. A truncated or unknown encoding ends the list. */
  private fun fields(data: ByteArray): List<Field> {
    val result = mutableListOf<Field>()
    var at = 0
    fun varint(): Long? {
      var value = 0L
      var shift = 0
      while (at < data.size && shift < 64) {
        val byte = data[at++].toInt()
        value = value or ((byte and 0x7f).toLong() shl shift)
        if (byte and 0x80 == 0) return value
        shift += 7
      }
      return null
    }
    while (at < data.size) {
      val key = varint() ?: break
      val number = (key ushr 3).toInt()
      when ((key and 7).toInt()) {
        0 -> result += Field(number, varint() ?: break, ByteArray(0))
        1 -> at += 8
        2 -> {
          val length = varint() ?: break
          if (length < 0 || length > data.size - at) break
          result += Field(number, 0, data.copyOfRange(at, at + length.toInt()))
          at += length.toInt()
        }
        5 -> at += 4
        else -> break
      }
    }
    return result
  }
}
