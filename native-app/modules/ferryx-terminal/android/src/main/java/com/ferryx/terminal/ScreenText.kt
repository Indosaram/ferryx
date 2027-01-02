package com.ferryx.terminal

/** A place on the grid; cells are in reading order. */
internal data class Cell(val row: Int, val column: Int) : Comparable<Cell> {
  override fun compareTo(other: Cell) = compareValuesBy(this, other, Cell::row, Cell::column)
}

/** Cells in reading order, both ends included. */
internal data class CellRange(val start: Cell, val end: Cell) {
  companion object {
    fun between(a: Cell, b: Cell) = if (a <= b) CellRange(a, b) else CellRange(b, a)
  }
}

/** Where a search found something: cells [first] to [last] of a row that reads [text]. */
internal data class Match(val row: Int, val text: String, val first: Int, val last: Int)

/** The place in [Line.text] of the character that is drawn at [column], or null where there is none. */
internal fun Line.offsetAt(column: Int): Int? {
  var offset = 0
  for (span in spans) {
    if (column < span.column) return null
    if (column < span.column + span.cells) {
      return offset + if (span.isLetters) column - span.column else 0
    }
    offset += span.text.length
  }
  return null
}

/** The cells of the character at [offset] of [Line.text]. */
internal fun Line.columnsAt(offset: Int): IntRange {
  var start = 0
  for (span in spans) {
    if (offset < start + span.text.length) {
      return if (span.isLetters) (span.column + offset - start).let { it..it } else span.column until span.column + span.cells
    }
    start += span.text.length
  }
  return cells..cells
}

internal val Line.cells get() = spans.lastOrNull()?.let { it.column + it.cells } ?: 0

/** What is drawn in the cells from [first] to [last], a character that is only touched included. */
internal fun Line.textBetween(first: Int, last: Int): String = buildString {
  for (span in spans) {
    if (span.column > last || span.column + span.cells <= first) continue
    if (span.isLetters) {
      append(span.text, maxOf(0, first - span.column), minOf(span.cells, last - span.column + 1))
    } else {
      append(span.text)
    }
  }
}

/** A stretch of ASCII has one character in each cell. */
private val Span.isLetters get() = text.length == cells && text.all { it < '\u007F' }

/** A line of the program, which may fill several rows. Frames leave out blanks at the end of a row; here they count. */
internal class LogicalLine(private val screen: Screen, row: Int) {
  private val first: Int
  private val starts = ArrayList<Int>()
  val text: String

  init {
    var top = row
    while (top > 0 && screen.lines[top - 1].wrapped) top--
    first = top
    text = buildString {
      var at = top
      while (at < screen.lines.size) {
        val line = screen.lines[at]
        starts += length
        append(line.text)
        if (!line.wrapped) break
        repeat(screen.cols - line.cells) { append(' ') }
        at++
      }
    }
  }

  /** Null right of the text. */
  fun offsetOf(cell: Cell): Int? = screen.lines[cell.row].offsetAt(cell.column)?.let { starts[cell.row - first] + it }

  fun cellsAt(offset: Int): CellRange {
    val index = starts.indexOfLast { it <= offset }
    val columns = screen.lines[first + index].columnsAt(offset - starts[index])
    return CellRange(Cell(first + index, columns.first), Cell(first + index, columns.last))
  }
}

/** The word at [cell], also across rows; a sign on its own; null on a blank. */
internal fun Screen.wordAt(cell: Cell): CellRange? {
  val line = LogicalLine(this, cell.row)
  val at = line.offsetOf(cell) ?: return null
  if (line.text[at].isWhitespace()) return null
  var start = at
  var end = at + Character.charCount(line.text.codePointAt(at))
  if (isWordPart(line.text.codePointAt(at))) {
    while (start > 0 && isWordPart(line.text.codePointBefore(start))) start -= Character.charCount(line.text.codePointBefore(start))
    while (end < line.text.length && isWordPart(line.text.codePointAt(end))) end += Character.charCount(line.text.codePointAt(end))
  }
  return CellRange(line.cellsAt(start).start, line.cellsAt(end - 1).end)
}

/** Paths and addresses are words as a whole. */
private fun isWordPart(codePoint: Int) =
  Character.isLetterOrDigit(codePoint) || isZeroWidth(codePoint) || (codePoint < 0x80 && codePoint.toChar() in "_./:~-")

/** Rows that the terminal broke come out as the one line the program wrote. */
internal fun Screen.textIn(range: CellRange): String = buildString {
  for (row in range.start.row..minOf(range.end.row, lines.lastIndex)) {
    val line = lines[row]
    val from = if (row == range.start.row) range.start.column else 0
    val to = if (row == range.end.row) range.end.column else cols
    val piece = line.textBetween(from, to)
    if (line.wrapped && row < range.end.row) {
      append(piece)
      repeat(cols - maxOf(line.cells, from)) { append(' ') }
    } else {
      append(piece.trimEnd())
      append('\n')
    }
  }
}.trimEnd()

internal fun Screen.all() = CellRange(Cell(0, 0), Cell(lines.lastIndex, cols))

/** Every place on screen that reads [query], whatever the case. */
internal fun Screen.find(query: String): List<Match> {
  if (query.isEmpty()) return emptyList()
  val found = ArrayList<Match>()
  for ((row, line) in lines.withIndex()) {
    var at = line.text.indexOf(query, ignoreCase = true)
    while (at >= 0) {
      found += Match(row, line.searchText, line.columnsAt(at).first, line.columnsAt(at + query.length - 1).last)
      at = line.text.indexOf(query, at + query.length, ignoreCase = true)
    }
  }
  return found
}
