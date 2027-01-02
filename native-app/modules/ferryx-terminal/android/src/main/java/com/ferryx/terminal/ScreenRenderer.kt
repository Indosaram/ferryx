package com.ferryx.terminal

import android.content.Context
import android.graphics.Canvas
import android.graphics.Color
import android.graphics.Paint
import android.graphics.RenderNode
import android.graphics.Typeface
import android.os.Build
import androidx.annotation.RequiresApi
import kotlin.math.max
import kotlin.math.roundToInt

internal data class Theme(
  val foreground: Int,
  val background: Int,
  val cursor: Int,
  val selection: Int = 0x66346BF1,
  /** What a search found, and the one of them the person is at. */
  val match: Int = 0x66FBBF24,
  val currentMatch: Int = 0xB3FB923C.toInt()
)

/** What is marked on the screen. [current] is in row and first column of the view. */
internal class Marks(
  val selection: CellRange? = null,
  matches: List<Match> = emptyList(),
  val current: Cell? = null
) {
  /** Output may move a row: a match is marked on every row that still reads as it did. */
  val matches: Map<String, List<Match>> = matches.distinctBy { Triple(it.text, it.first, it.last) }.groupBy { it.text }
}

private var symbols: Typeface? = null

internal fun symbolFont(context: Context): Typeface =
  symbols ?: Typeface.createFromAsset(context.assets, "FerryxSymbols.ttf").also { symbols = it }

/** Draws a [Screen] on a grid of whole pixels. [symbols] has the letters of the private range. */
internal class ScreenRenderer(private val symbols: Typeface? = null) {
  var theme = Theme(foreground = Color.WHITE, background = Color.BLACK, cursor = Color.WHITE)
    set(value) {
      if (field != value) rows.clear()
      field = value
    }

  var cellWidth = 1
    private set
  var cellHeight = 1
    private set

  private var baseline = 0f

  /** Stretches the font's letters, whose width is a fraction of a pixel, to exactly one cell. */
  private var letterScale = 1f

  private var typefaces = styles(Typeface.MONOSPACE)
  private val text = Paint(Paint.ANTI_ALIAS_FLAG or Paint.SUBPIXEL_TEXT_FLAG)
  private val fill = Paint()

  /** The drawn text of each row, by row number. */
  private val rows = ArrayList<DrawnRow?>()

  /** Uses the first of [families] that this phone has and whose letters are all equally wide. */
  fun setFamilies(families: List<String>) {
    // A name the phone does not know gives its proportional default.
    val found = families.map { Typeface.create(it, Typeface.NORMAL) }.firstOrNull(::isMonospaced)
    typefaces = styles(found ?: Typeface.MONOSPACE)
    setTextSize(text.textSize)
  }

  private fun styles(typeface: Typeface) =
    arrayOf(Typeface.NORMAL, Typeface.BOLD, Typeface.ITALIC, Typeface.BOLD_ITALIC).map { Typeface.create(typeface, it) }

  private fun isMonospaced(typeface: Typeface) =
    Paint().run {
      this.typeface = typeface
      textSize = 100f
      measureText("i") == measureText("W")
    }

  fun setTextSize(pixels: Float) {
    text.textSize = pixels
    text.typeface = typefaces[Typeface.NORMAL]
    text.textScaleX = 1f
    val letter = text.measureText("0")
    cellWidth = max(1, letter.roundToInt())
    cellHeight = max(1, pixels.roundToInt())
    letterScale = cellWidth / letter
    // As CSS places text in a line as high as the font size: with equal parts of the font cut off.
    baseline = (cellHeight - (text.ascent() + text.descent())) / 2
    rows.clear()
  }

  /**
   * Draws [screen] from [left] and [top] on, and [pending] at the cursor: what the keyboard is still
   * composing.
   */
  fun draw(canvas: Canvas, left: Float, top: Float, screen: Screen?, marks: Marks, pending: String, cursorShown: Boolean) {
    canvas.drawColor(theme.background)
    // Typing before the first frame is shown too, at the top left.
    if (screen == null) {
      if (pending.isNotEmpty()) drawPending(canvas, pending, Cursor(0, 0, visible = false, blinking = false, CursorStyle.BAR))
      return
    }
    canvas.save()
    canvas.translate(-left, -top)
    for ((row, line) in screen.lines.withIndex()) drawBackgrounds(canvas, line, row)
    for ((row, line) in screen.lines.withIndex()) drawMatches(canvas, line, row, marks)
    marks.selection?.let { drawSelection(canvas, screen, it) }
    for ((row, line) in screen.lines.withIndex()) drawText(canvas, line, row)
    if (cursorShown && screen.cursor.visible) drawCursor(canvas, screen.cursor)
    if (pending.isNotEmpty()) drawPending(canvas, pending, screen.cursor)
    canvas.restore()
  }

  private fun drawMatches(canvas: Canvas, line: Line, row: Int, marks: Marks) {
    if (marks.matches.isEmpty()) return
    for (match in marks.matches[line.searchText].orEmpty()) {
      val current = marks.current == Cell(row, match.first)
      fillCells(canvas, match.first, row, match.last - match.first + 1, if (current) theme.currentMatch else theme.match)
    }
  }

  private fun drawSelection(canvas: Canvas, screen: Screen, range: CellRange) {
    for (row in range.start.row..minOf(range.end.row, screen.lines.lastIndex)) {
      val from = if (row == range.start.row) range.start.column else 0
      val to = if (row == range.end.row) minOf(range.end.column, screen.cols - 1) else screen.cols - 1
      if (to >= from) fillCells(canvas, from, row, to - from + 1, theme.selection)
    }
  }

  private fun drawBackgrounds(canvas: Canvas, line: Line, row: Int) {
    for (run in line.runs) {
      val color = if (run.inverse) run.foreground.orElse(theme.foreground) else run.background
      if (color != THEME_COLOR) fillCells(canvas, run.column, row, run.cells, color)
    }
  }

  private fun drawText(canvas: Canvas, line: Line, row: Int) {
    if (line.runs.isEmpty()) return
    if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q && canvas.isHardwareAccelerated) {
      while (rows.size <= row) rows += null
      val drawn = rows[row] ?: DrawnRow().also { rows[row] = it }
      drawn.draw(canvas, line, row)
    } else {
      canvas.save()
      canvas.translate(0f, (row * cellHeight).toFloat())
      for (run in line.runs) drawRun(canvas, run)
      canvas.restore()
    }
  }

  /** The text of one row, kept so that a row that stays the same is not laid out again. */
  @RequiresApi(Build.VERSION_CODES.Q)
  private inner class DrawnRow {
    private val node = RenderNode("terminal row").apply { setClipToBounds(false) }
    private var line: Line? = null

    fun draw(canvas: Canvas, line: Line, row: Int) {
      // The system may drop the recording of a view that is out of sight.
      if (this.line !== line || !node.hasDisplayList()) {
        node.setPosition(0, row * cellHeight, canvas.width, (row + 1) * cellHeight)
        val recording = node.beginRecording()
        try {
          for (run in line.runs) drawRun(recording, run)
        } finally {
          node.endRecording()
        }
        this.line = line
      }
      canvas.drawRenderNode(node)
    }
  }

  private fun drawRun(canvas: Canvas, run: Run) {
    text.typeface = typefaces[(if (run.bold) Typeface.BOLD else 0) or (if (run.italic) Typeface.ITALIC else 0)]
    text.color = if (run.inverse) run.background.orElse(theme.background) else run.foreground.orElse(theme.foreground)
    for (span in run.spans) drawSpan(canvas, span)
    if (run.underline) drawUnderline(canvas, run)
  }

  private fun drawSpan(canvas: Canvas, span: Span) {
    val left = (span.column * cellWidth).toFloat()
    val first = span.text[0]
    if (span.text.length == span.cells && span.text.all { it < '\u007F' }) {
      if (span.text.isBlank()) return
      text.textScaleX = letterScale
      canvas.drawText(span.text, left, baseline, text)
      return
    }
    text.textScaleX = 1f
    val letters = text.typeface
    // Programs use the private range for symbols that no font of the phone has.
    if (symbols != null && first in '\uE000'..'\uF8FF') text.typeface = symbols
    val width = text.measureText(span.text)
    val room = (span.cells * cellWidth).toFloat()
    // Lines and blocks have to touch those in the next cell.
    if (width > room || (width > 0 && (first in '\u2500'..'\u259F' || first in '\uE0B0'..'\uE0BF'))) {
      text.textScaleX = room / width
      canvas.drawText(span.text, left, baseline, text)
    } else {
      canvas.drawText(span.text, left + (room - width) / 2, baseline, text)
    }
    text.typeface = letters
  }

  private fun drawUnderline(canvas: Canvas, run: Run) {
    fill.color = text.color
    val thickness = max(1, cellHeight / 14)
    val top = (baseline + cellHeight * 0.1f).roundToInt().coerceAtMost(cellHeight - thickness)
    canvas.drawRect(
      (run.column * cellWidth).toFloat(),
      top.toFloat(),
      ((run.column + run.cells) * cellWidth).toFloat(),
      (top + thickness).toFloat(),
      fill
    )
  }

  private fun drawCursor(canvas: Canvas, cursor: Cursor) {
    val left = (cursor.column * cellWidth).toFloat()
    val top = (cursor.row * cellHeight).toFloat()
    val right = left + cellWidth
    val bottom = top + cellHeight
    fill.color = theme.cursor
    when (cursor.style) {
      CursorStyle.BAR -> canvas.drawRect(left, top, left + max(1, (cellWidth * 0.12f).roundToInt()), bottom, fill)
      CursorStyle.UNDERLINE -> canvas.drawRect(left, bottom - max(1, (cellHeight * 0.12f).roundToInt()), right, bottom, fill)
      CursorStyle.BLOCK -> {
        fill.alpha = 128
        canvas.drawRect(left, top, right, bottom, fill)
      }
      CursorStyle.BLOCK_HOLLOW -> {
        val line = max(1, cellWidth / 10).toFloat()
        fill.style = Paint.Style.STROKE
        fill.strokeWidth = line
        canvas.drawRect(left + line / 2, top + line / 2, right - line / 2, bottom - line / 2, fill)
        fill.style = Paint.Style.FILL
      }
    }
  }

  private fun drawPending(canvas: Canvas, pending: String, cursor: Cursor) {
    val spans = layoutCells(pending, null, cursor.column)
    val run = Run(spans, cursor.column, spans.sumOf { it.cells }, attributes = 4)
    fillCells(canvas, run.column, cursor.row, run.cells, theme.background)
    canvas.save()
    canvas.translate(0f, (cursor.row * cellHeight).toFloat())
    drawRun(canvas, run)
    canvas.restore()
  }

  private fun fillCells(canvas: Canvas, column: Int, row: Int, cells: Int, color: Int) {
    fill.color = color
    canvas.drawRect(
      (column * cellWidth).toFloat(),
      (row * cellHeight).toFloat(),
      ((column + cells) * cellWidth).toFloat(),
      ((row + 1) * cellHeight).toFloat(),
      fill
    )
  }

  private fun Int.orElse(themeColor: Int) = if (this == THEME_COLOR) themeColor else this
}
