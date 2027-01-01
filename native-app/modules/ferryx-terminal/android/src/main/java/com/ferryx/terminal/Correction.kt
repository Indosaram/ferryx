package com.ferryx.terminal

import java.text.Normalizer

/**
 * Whether `committed` plausibly is `composing` corrected: the same but for case, or few edits away for
 * its length. Korean is compared letter by letter. TerminalView.swift has the same rule, and
 * fixtures/corrections.json the cases of both.
 */
internal fun corrects(composing: String, committed: String): Boolean {
  if (composing.isEmpty() || committed.any { it == '\r' || it == '\n' }) return false
  fun letters(text: String) = Normalizer.normalize(text.lowercase(), Normalizer.Form.NFD)
  val a = letters(composing)
  val b = letters(committed)
  if (a == b) return true
  val allowed = if (a.length < 2) 0 else maxOf(1, a.length / 3)
  return editDistance(a, b) <= allowed
}

/** Insertions, deletions, replacements and swaps of neighbours that turn `a` into `b`. */
private fun editDistance(a: String, b: String): Int {
  val d = Array(a.length + 1) { i -> IntArray(b.length + 1) { j -> if (i == 0) j else if (j == 0) i else 0 } }
  for (i in 1..a.length) for (j in 1..b.length) {
    d[i][j] = minOf(d[i - 1][j] + 1, d[i][j - 1] + 1, d[i - 1][j - 1] + if (a[i - 1] == b[j - 1]) 0 else 1)
    if (i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1]) d[i][j] = minOf(d[i][j], d[i - 2][j - 2] + 1)
  }
  return d[a.length][b.length]
}
