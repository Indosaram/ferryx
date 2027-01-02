package com.ferryx.terminal

import java.text.Normalizer
import kotlin.math.abs

/**
 * Whether `committed` plausibly is `composing` corrected: the same but for case, or few edits away for
 * its length. Korean is compared letter by letter. TerminalView.swift has the same rule, and
 * fixtures/corrections.json the cases of both.
 */
internal fun corrects(composing: String, committed: String): Boolean {
  if (composing.isEmpty() || committed.any { it == '\r' || it == '\n' }) return false
  // Separate Korean letters are joined first, as they are when sent.
  val first = composeHangul(composing).lowercase()
  val second = composeHangul(committed).lowercase()
  fun letters(text: String) = Normalizer.normalize(text, Normalizer.Form.NFD).codePoints().toArray()
  val a = letters(first)
  val b = letters(second)
  if (a.contentEquals(b)) return true
  // A short word must be equal: a command must not run by accident.
  if (minOf(first.codePointCount(0, first.length), second.codePointCount(0, second.length)) < 3) return false
  val allowed = maxOf(1, a.size / 3)
  return abs(a.size - b.size) <= allowed && editDistance(a, b) <= allowed
}

/** Insertions, deletions, replacements and swaps of neighbours that turn `a` into `b`. */
private fun editDistance(a: IntArray, b: IntArray): Int {
  val d = Array(a.size + 1) { i -> IntArray(b.size + 1) { j -> if (i == 0) j else if (j == 0) i else 0 } }
  for (i in 1..a.size) for (j in 1..b.size) {
    d[i][j] = minOf(d[i - 1][j] + 1, d[i][j - 1] + 1, d[i - 1][j - 1] + if (a[i - 1] == b[j - 1]) 0 else 1)
    if (i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1]) d[i][j] = minOf(d[i][j], d[i - 2][j - 2] + 1)
  }
  return d[a.size][b.size]
}
