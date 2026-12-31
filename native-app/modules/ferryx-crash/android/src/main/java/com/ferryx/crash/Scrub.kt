package com.ferryx.crash

/**
 * What a report may take from a throwable or a tombstone. It is an allowlist: class names, method
 * names, file names and positions. Messages, abort messages, thread names, registers, memory and
 * logs are never read, so what the user typed or saw cannot reach a report.
 */
object Scrub {
  private const val FRAME_LIMIT = 60
  private const val CAUSE_LIMIT = 5
  private val JS_FRAME = Regex("""^\s*(?:at )?([A-Za-z_$<>?][A-Za-z0-9_$<>?.]{0,79})@(\d{1,9}):(\d{1,9})\s*$""")

  data class Cause(val type: String, val frames: List<String>)

  fun causes(error: Throwable): List<Cause> =
    generateSequence(error) { it.cause }.take(CAUSE_LIMIT).map { cause ->
      Cause(cause.javaClass.name, cause.stackTrace.take(FRAME_LIMIT).map(::frame))
    }.toList()

  fun frame(element: StackTraceElement): String =
    "${element.className}.${element.methodName}(${element.fileName ?: "?"}:${element.lineNumber})"

  /**
   * The JavaScript frames of React Native's fatal error, whose message is "<message>, stack:" and
   * one "name@line:column" per line. Only what follows the last marker is read, and only lines of
   * exactly that shape.
   */
  fun jsFrames(message: String?): List<String> {
    val stack = message?.substringAfterLast(", stack:", "") ?: return emptyList()
    return stack.lineSequence().mapNotNull(JS_FRAME::matchEntire).take(FRAME_LIMIT)
      .map { "${it.groupValues[1]}@${it.groupValues[2]}:${it.groupValues[3]}" }.toList()
  }
}
