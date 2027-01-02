package com.ferryx.terminal

/** A piece of a line that is drawn at its own column: a stretch of ASCII or one character. */
internal data class Span(val text: String, val column: Int, val cells: Int)

private const val EMOJI_PRESENTATION = '\uFE0F'
private const val ZERO_WIDTH_JOINER = 0x200D
private val REGIONAL_INDICATORS = 0x1F1E6..0x1F1FF
private val EMOJI_MODIFIERS = 0x1F3FB..0x1F3FF

/**
 * Places the text of a run on the grid. A run names only the [cells] it fills as a whole, but every
 * character has to be drawn at its own column.
 *
 * The host measures text in one of two ways, chosen by the program it runs: a whole character
 * (a flag, a family emoji) takes at most two cells, or every code point in it takes its own. The
 * total tells which one it was.
 */
internal fun layoutCells(text: String, cells: Int?, column: Int): List<Span> {
  val characters = split(text, column, wholeCharacters = true)
  if (cells == null || characters.sumOf { it.cells } == cells) return characters
  val codePoints = split(text, column, wholeCharacters = false)
  return if (codePoints.sumOf { it.cells } == cells) codePoints else characters
}

private fun split(text: String, column: Int, wholeCharacters: Boolean): List<Span> {
  val spans = ArrayList<Span>()
  var at = 0
  var next = column
  while (at < text.length) {
    var end = at
    while (end < text.length && text[end] in ' '..'~') end++
    // What follows may belong to the last letter, as an accent does.
    if (end > at && end < text.length && joins(text, end - 1, end, wholeCharacters)) end--
    val cells: Int
    if (end > at) {
      cells = end - at
    } else {
      end = text.offsetByCodePoints(at, 1)
      while (end < text.length && joins(text, at, end, wholeCharacters)) end = text.offsetByCodePoints(end, 1)
      cells = cellsOf(text, at, end, wholeCharacters)
    }
    spans += Span(text.substring(at, end), next, cells)
    next += cells
    at = end
  }
  return spans
}

/** Whether the code point at [at] belongs to the character that starts at [start]. */
private fun joins(text: String, start: Int, at: Int, wholeCharacters: Boolean): Boolean {
  val codePoint = text.codePointAt(at)
  if (isZeroWidth(codePoint)) return true
  if (!wholeCharacters) return false
  if (codePoint in EMOJI_MODIFIERS || Character.getType(codePoint) == Character.COMBINING_SPACING_MARK.toInt()) return true
  val previous = text.codePointBefore(at)
  if (previous == ZERO_WIDTH_JOINER) return codePoint > 0x7F
  return codePoint in REGIONAL_INDICATORS && previous in REGIONAL_INDICATORS && at - start == 2
}

private fun cellsOf(text: String, start: Int, end: Int, wholeCharacter: Boolean): Int {
  var cells = 0
  var at = start
  while (at < end) {
    if (wholeCharacter && text[at] == EMOJI_PRESENTATION) return 2
    val codePoint = text.codePointAt(at)
    if (!isZeroWidth(codePoint)) cells += if (isWide(codePoint)) 2 else 1
    at += Character.charCount(codePoint)
  }
  return cells.coerceIn(1, 2)
}

/** Whether a code point takes no cell of its own but changes the one before it. */
internal fun isZeroWidth(codePoint: Int): Boolean =
  when (Character.getType(codePoint).toByte()) {
    Character.NON_SPACING_MARK, Character.ENCLOSING_MARK, Character.FORMAT -> true
    // The vowels and final consonants of Hangul syllables written as separate letters.
    else -> codePoint in 0x1160..0x11FF || codePoint in 0xD7B0..0xD7FF
  }

private fun isWide(codePoint: Int): Boolean {
  if (codePoint < WIDE[0]) return false
  val found = WIDE.binarySearch(codePoint)
  // Between a range's start (even index) and its end.
  return found >= 0 || -found % 2 == 0
}

/** First and last code points of the ranges two cells wide: East Asian Wide and Fullwidth, and flags. */
private val WIDE = intArrayOf(
  0x1100, 0x115F, 0x231A, 0x231B, 0x2329, 0x232A, 0x23E9, 0x23EC, 0x23F0, 0x23F0,
  0x23F3, 0x23F3, 0x25FD, 0x25FE, 0x2614, 0x2615, 0x2648, 0x2653, 0x267F, 0x267F,
  0x2693, 0x2693, 0x26A1, 0x26A1, 0x26AA, 0x26AB, 0x26BD, 0x26BE, 0x26C4, 0x26C5,
  0x26CE, 0x26CE, 0x26D4, 0x26D4, 0x26EA, 0x26EA, 0x26F2, 0x26F3, 0x26F5, 0x26F5,
  0x26FA, 0x26FA, 0x26FD, 0x26FD, 0x2705, 0x2705, 0x270A, 0x270B, 0x2728, 0x2728,
  0x274C, 0x274C, 0x274E, 0x274E, 0x2753, 0x2755, 0x2757, 0x2757, 0x2795, 0x2797,
  0x27B0, 0x27B0, 0x27BF, 0x27BF, 0x2B1B, 0x2B1C, 0x2B50, 0x2B50, 0x2B55, 0x2B55,
  0x2E80, 0x303E, 0x3041, 0x3247, 0x3250, 0x4DBF, 0x4E00, 0xA4C6, 0xA960, 0xA97C,
  0xAC00, 0xD7A3, 0xF900, 0xFAD9, 0xFE10, 0xFE19, 0xFE30, 0xFE6B, 0xFF01, 0xFF60,
  0xFFE0, 0xFFE6, 0x16FE0, 0x1B2FB, 0x1F004, 0x1F004, 0x1F0CF, 0x1F0CF, 0x1F18E, 0x1F18E,
  0x1F191, 0x1F19A, 0x1F1E6, 0x1F320, 0x1F32D, 0x1F335, 0x1F337, 0x1F37C, 0x1F37E, 0x1F393,
  0x1F3A0, 0x1F3CA, 0x1F3CF, 0x1F3D3, 0x1F3E0, 0x1F3F0, 0x1F3F4, 0x1F3F4, 0x1F3F8, 0x1F43E,
  0x1F440, 0x1F440, 0x1F442, 0x1F4FC, 0x1F4FF, 0x1F53D, 0x1F54B, 0x1F54E, 0x1F550, 0x1F567,
  0x1F57A, 0x1F57A, 0x1F595, 0x1F596, 0x1F5A4, 0x1F5A4, 0x1F5FB, 0x1F64F, 0x1F680, 0x1F6C5,
  0x1F6CC, 0x1F6CC, 0x1F6D0, 0x1F6D2, 0x1F6D5, 0x1F6DF, 0x1F6EB, 0x1F6EC, 0x1F6F4, 0x1F6FC,
  0x1F7E0, 0x1F7F0, 0x1F90C, 0x1F93A, 0x1F93C, 0x1F945, 0x1F947, 0x1F9FF, 0x1FA70, 0x1FAF8,
  0x20000, 0x323AF,
)
