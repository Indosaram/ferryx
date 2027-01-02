package com.ferryx.terminal

import expo.modules.kotlin.exception.CodedException
import org.json.JSONArray
import org.json.JSONException
import org.json.JSONObject

internal enum class CursorStyle { BAR, BLOCK, UNDERLINE, BLOCK_HOLLOW }

internal data class Cursor(
  val column: Int,
  val row: Int,
  val visible: Boolean,
  val blinking: Boolean,
  val style: CursorStyle
)

/** Cells in one style. A color is ARGB; [THEME_COLOR] leaves it to the theme. */
internal data class Run(
  val spans: List<Span>,
  val column: Int,
  val cells: Int,
  val foreground: Int = THEME_COLOR,
  val background: Int = THEME_COLOR,
  val attributes: Int = 0
) {
  val bold get() = attributes and 1 != 0
  val italic get() = attributes and 2 != 0
  val underline get() = attributes and 4 != 0
  val inverse get() = attributes and 8 != 0
}

internal const val THEME_COLOR = 0

/** One row. [wrapped] says that its text goes on in the row below. */
internal class Line(val runs: List<Run>, val wrapped: Boolean = false) {
  val spans by lazy(LazyThreadSafetyMode.NONE) { runs.flatMap { it.spans } }
  val text by lazy(LazyThreadSafetyMode.NONE) { spans.joinToString("") { it.text } }

  /** The text that a search of the host compares rows by. */
  val searchText by lazy(LazyThreadSafetyMode.NONE) {
    val end = text.trimEnd()
    if (end.codePointCount(0, end.length) <= MAX_SEARCH_CHARS) end else end.substring(0, end.offsetByCodePoints(0, MAX_SEARCH_CHARS))
  }
}

private const val MAX_SEARCH_CHARS = 160

/** A `grid` frame, which replaces the screen, or a `gridDiff` frame, which replaces the rows it names. */
internal class GridFrame(
  val isDiff: Boolean,
  val cols: Int,
  val rows: Int,
  val cursor: Cursor,
  val lines: List<Pair<Int, Line>>,
  /** Null where the frame says nothing about it. */
  val bracketedPaste: Boolean? = null,
  val search: Boolean? = null
)

/** What the terminal shows. A row an update leaves alone keeps its [Line], so it need not be drawn again. */
internal class Screen(
  val cols: Int,
  val rows: Int,
  val cursor: Cursor,
  val lines: List<Line>,
  /** The program wants to know where a paste starts and ends. */
  val bracketedPaste: Boolean = false,
  /** The host can search its history. */
  val search: Boolean = false
) {
  companion object {
    private val BLANK = Line(emptyList())

    fun after(previous: Screen?, frame: GridFrame): Screen {
      val lines = MutableList(frame.rows) { row ->
        previous?.lines?.getOrNull(row)?.takeIf { frame.isDiff } ?: BLANK
      }
      for ((row, line) in frame.lines) if (row < frame.rows) lines[row] = line
      // A diff names a flag only when it changed; a full frame without it clears it.
      val before = previous?.takeIf { frame.isDiff }
      return Screen(
        frame.cols, frame.rows, frame.cursor, lines,
        frame.bracketedPaste ?: before?.bracketedPaste ?: false,
        frame.search ?: before?.search ?: false
      )
    }
  }
}

internal class InvalidFrameException(cause: Throwable) : CodedException("The host sent a terminal frame this app cannot read", cause)

/** Reads a frame as the gateway sends it (`RemoteGridFrame` in ferryx-daemon-client). */
internal fun decodeFrame(text: String): GridFrame =
  try {
    val frame = JSONObject(text)
    GridFrame(
      isDiff = when (val type = frame.get("type")) {
        "grid" -> false
        "gridDiff" -> true
        else -> throw JSONException("Not a grid frame: $type")
      },
      cols = frame.natural("cols"),
      rows = frame.natural("rows"),
      cursor = decodeCursor(frame.getJSONObject("cursor")),
      lines = frame.getJSONArray("lines").objects { line ->
        line.natural("index") to Line(decodeRuns(line.getJSONArray("runs")), line.opt("wrapped") == true)
      },
      bracketedPaste = frame.opt("bracketedPaste") as? Boolean,
      search = frame.opt("search") as? Boolean
    ).also { if (it.cols == 0 || it.rows == 0) throw JSONException("A grid without cells") }
  } catch (error: JSONException) {
    throw InvalidFrameException(error)
  }

private fun decodeCursor(cursor: JSONObject) = Cursor(
  column = cursor.natural("x"),
  row = cursor.natural("y"),
  visible = cursor.getBoolean("visible"),
  blinking = cursor.getBoolean("blinking"),
  style = when (val style = cursor.get("visualStyle")) {
    "bar" -> CursorStyle.BAR
    "block" -> CursorStyle.BLOCK
    "underline" -> CursorStyle.UNDERLINE
    "blockHollow" -> CursorStyle.BLOCK_HOLLOW
    else -> throw JSONException("Unknown cursor: $style")
  }
)

private fun decodeRuns(runs: JSONArray): List<Run> {
  var column = 0
  return runs.objects { run ->
    // Hosts from before the field was added leave it out.
    val counted = if (run.has("cells")) run.natural("cells") else null
    val spans = layoutCells(run.getString("text"), counted, column)
    val cells = counted ?: spans.sumOf { it.cells }
    Run(spans, column, cells, decodeColor(run, "fg"), decodeColor(run, "bg"), run.natural("attrs")).also { column += cells }
  }
}

private fun decodeColor(run: JSONObject, name: String): Int {
  val channels = run.get(name)
  if (channels == JSONObject.NULL) return THEME_COLOR
  if (channels !is JSONArray || channels.length() != 3) throw JSONException("Not a color: $channels")
  return (0..2).fold(0xFF) { color, i ->
    val channel = channels.get(i)
    if (channel !is Int || channel !in 0..255) throw JSONException("Not a color: $channels")
    color shl 8 or channel
  }
}

/** The host counts cells and rows in 16 bits. */
private fun JSONObject.natural(name: String): Int {
  val value = get(name)
  if (value !is Int || value !in 0..0xFFFF) throw JSONException("$name is not a count: $value")
  return value
}

private inline fun <T> JSONArray.objects(read: (JSONObject) -> T): List<T> = List(length()) { read(getJSONObject(it)) }
