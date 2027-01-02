package com.ferryx.terminal

private const val DELETE = '\u007F'
private const val NO_BREAK_SPACE = '\u00A0'

/** The dots a Cheonjiin keyboard shows until the vowel they belong to is complete. */
internal const val CHEONJIIN_DOTS = "\u318D\u119E\u11A2"

private fun isUnfinished(char: Char) = isHangulLetter(char) || char in CHEONJIIN_DOTS

internal fun isKorean(text: String) = text.all { isUnfinished(it) || it in '가'..'힣' }

/** Languages whose keyboards turn Latin letters into others. */
private val CONVERTING = listOf("zh", "ja", "yue")

/**
 * Whether the keyboard turns Latin letters into others. A keyboard that names no language may be such a
 * one if the user reads such a language.
 */
internal fun converts(language: String?, deviceLanguages: List<String>): Boolean {
  val languages = if (language.isNullOrEmpty()) deviceLanguages else listOf(language)
  return languages.any { tag -> CONVERTING.any(tag::startsWith) }
}

/** Accents that a dead key writes before it knows the letter. */
private const val DEAD_KEYS = "`^~\"'"

/**
 * Where the part a keyboard may still change starts, given its composing text from `composing` on.
 * Keyboards keep whole Latin words composing, but a program has to get every key as it is typed; a
 * correction reaches it as backspaces. Not so for keyboards that turn Latin letters into others.
 */
internal fun openWhileComposing(text: CharSequence, composing: Int, language: String?, deviceLanguages: List<String> = emptyList()): Int {
  val latin = (composing until text.length).all { text[it] in ' '..'~' }
  val dead = text.length - composing == 1 && text[composing] in DEAD_KEYS
  return if (latin && !dead && !converts(language, deviceLanguages)) text.length else composing
}

/**
 * How much of `text` is settled when a Korean keyboard marks nothing as composing: it still rewrites
 * its last syllable, and the single letters after it, by deleting and inserting them.
 */
internal fun settledWithoutComposing(text: CharSequence): Int {
  var end = text.length
  while (end > 0 && isUnfinished(text[end - 1])) end--
  if (end > 0 && text[end - 1] in '가'..'힣') end--
  return end
}

/**
 * Decides which characters the terminal receives while a keyboard edits a hidden text field.
 *
 * A keyboard does not type characters: it edits text, and may still change what it wrote last. That
 * part is held back and shown at the cursor as [pending]; everything before it is sent, once. If the
 * keyboard changes text that was already sent, backspaces take that text off the program's line and
 * the new text follows.
 */
internal class InputSink {
  /** What the program received of the field's text. */
  private var sent = ""

  var pending = ""
    private set

  /** The characters to send now that the field holds [text], of which the keyboard may still change what follows [open]. */
  fun update(text: String, open: Int): String {
    // Single letters are only settled by what follows them: the next one may complete a syllable.
    var settled = open
    while (settled > 0 && isUnfinished(text[settled - 1])) settled--
    return advance(typed(text), typed(text.substring(0, settled)).length)
  }

  /** The characters to send when the keyboard may no longer change any of [text]. */
  fun finish(text: String): String {
    val line = typed(text)
    return advance(line, line.length)
  }

  /** The field starts over empty, and so does what it knows about the program's line. */
  fun reset() {
    sent = ""
    pending = ""
  }

  private fun advance(line: String, settled: Int): String {
    var kept = sent.commonPrefixWith(line).length
    // Two emoji may share the first half of their code.
    if (kept > 0 && sent[kept - 1].isHighSurrogate()) kept--
    // A backspace removes a letter together with its accents, so a changed accent takes its letter along.
    while (kept in 1..<sent.length && isZeroWidth(sent.codePointAt(kept))) kept = sent.offsetByCodePoints(kept, -1)
    val output = StringBuilder()
    var at = kept
    while (at < sent.length) {
      val codePoint = sent.codePointAt(at)
      if (!isZeroWidth(codePoint)) output.append(DELETE)
      at += Character.charCount(codePoint)
    }
    val end = maxOf(kept, settled)
    output.append(line, kept, end)
    sent = line.substring(0, end)
    pending = line.substring(end)
    return output.toString()
  }

  private fun typed(text: String) = composeHangul(text).replace(NO_BREAK_SPACE, ' ')
}
