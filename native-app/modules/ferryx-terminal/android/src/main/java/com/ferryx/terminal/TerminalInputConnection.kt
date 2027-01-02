package com.ferryx.terminal

import android.os.Build
import android.os.Bundle
import android.text.Editable
import android.text.Selection
import android.view.KeyEvent
import android.view.inputmethod.BaseInputConnection
import android.view.inputmethod.InputContentInfo
import androidx.annotation.RequiresApi

/** Lets the on-screen keyboard edit the terminal's hidden text field. */
internal class TerminalInputConnection(private val view: TerminalView) : BaseInputConnection(view, true) {
  private var openEdits = 0

  /** The word the keyboard last stopped composing, while nothing else has happened since. */
  private var left: Word? = null

  /** The keyboard then said that this word is nowhere; its next text shows whether it goes on with it. */
  private var lost = false

  override fun getEditable() = view.field

  /** A picture from the keyboard, or from its clipboard. */
  @RequiresApi(Build.VERSION_CODES.N_MR1)
  override fun commitContent(content: InputContentInfo, flags: Int, options: Bundle?): Boolean {
    if (flags and INPUT_CONTENT_GRANT_READ_URI_PERMISSION != 0) {
      try {
        content.requestPermission()
      } catch (_: Exception) {
        return false
      }
    }
    view.pasteImage(content.contentUri) { content.releasePermission() }
    return true
  }

  // Every change arrives between these two calls, also a single one: BaseInputConnection makes them itself.
  override fun beginBatchEdit(): Boolean {
    openEdits++
    return true
  }

  override fun endBatchEdit(): Boolean {
    if (openEdits > 0 && --openEdits == 0) view.fieldEdited()
    return openEdits > 0
  }

  override fun finishComposingText(): Boolean {
    val start = getComposingSpanStart(view.field)
    val end = getComposingSpanEnd(view.field)
    if (start >= 0) {
      lost = false
      left = Word(start, end, view.field.substring(start, end)).takeUnless { it.text.isEmpty() || it.text.last().isWhitespace() }
    }
    return super.finishComposingText()
  }

  // Asked not to learn what is typed, Samsung Keyboard no longer finds the word it composes again after
  // a pause: it names the range 0 to 0 where it would name that word, and then writes the word a second
  // time (seen on an SM-N981N). Its next text goes over the word again instead.
  override fun setComposingRegion(start: Int, end: Int): Boolean {
    if (start == 0 && end == 0 && left != null) lost = true else forget()
    return super.setComposingRegion(start, end)
  }

  override fun setComposingText(text: CharSequence, newCursorPosition: Int): Boolean {
    val word = left?.takeIf { lost && it.isAtCursorOf(view.field) && goesOn(it.text, text) }
    forget()
    if (word == null) return super.setComposingText(text, newCursorPosition)
    beginBatchEdit()
    super.setComposingRegion(word.start, word.end)
    super.setComposingText(text, newCursorPosition)
    endBatchEdit()
    return true
  }

  override fun setSelection(start: Int, end: Int): Boolean {
    forget()
    return super.setSelection(start, end)
  }

  override fun sendKeyEvent(event: KeyEvent): Boolean {
    forget()
    return super.sendKeyEvent(event)
  }

  private fun forget() {
    left = null
    lost = false
  }

  override fun commitText(text: CharSequence, newCursorPosition: Int): Boolean {
    forget()
    if ('\n' !in text && '\r' !in text) return super.commitText(text, newCursorPosition)
    view.commitLines(text.toString())
    return true
  }

  override fun deleteSurroundingText(beforeLength: Int, afterLength: Int): Boolean {
    forget()
    return if (view.field.isEmpty() || (Selection.getSelectionEnd(view.field) <= 0 && afterLength == 0)) {
      deleteForProgram(beforeLength)
    } else {
      super.deleteSurroundingText(beforeLength, afterLength)
    }
  }

  override fun deleteSurroundingTextInCodePoints(beforeLength: Int, afterLength: Int): Boolean {
    forget()
    return if (view.field.isEmpty() || (Selection.getSelectionEnd(view.field) <= 0 && afterLength == 0)) {
      deleteForProgram(beforeLength)
    } else {
      super.deleteSurroundingTextInCodePoints(beforeLength, afterLength)
    }
  }

  /** With nothing of the keyboard's own left to delete, a backspace is for the program. */
  private fun deleteForProgram(beforeLength: Int): Boolean {
    if (beforeLength > 0) view.press(BACKSPACE)
    return true
  }

  override fun closeConnection() {
    super.closeConnection()
    openEdits = 0
  }
}

private class Word(val start: Int, val end: Int, val text: String) {
  fun isAtCursorOf(field: Editable) =
    end <= field.length && Selection.getSelectionEnd(field) == end && field.substring(start, end) == text
}

private const val INITIALS = "ㄱㄲㄴㄷㄸㄹㅁㅂㅃㅅㅆㅇㅈㅉㅊㅋㅌㅍㅎ"
private const val SYLLABLES_PER_INITIAL = 588

/** Which consonant a syllable, or a consonant on its own, starts with; -1 for any other character. */
private fun initialOf(char: Char) =
  if (char in '가'..'힣') (char - '가') / SYLLABLES_PER_INITIAL else INITIALS.indexOf(char)

/**
 * Whether `next` is `word` typed further, or with its last letter taken back. The last syllable of a
 * Korean word may still change, but not the consonant it starts with. A consonant on its own is a new
 * letter, not the syllable before it begun again.
 */
private fun goesOn(word: String, next: CharSequence): Boolean {
  // A Cheonjiin vowel that is not complete yet is replaced by the syllable it completes.
  val stem = word.trimEnd { it in CHEONJIIN_DOTS }
  if (stem.isEmpty()) return false
  val last = stem.length - 1
  if (next.length == last) return last > 0 && stem.startsWith(next)
  if (next.length < stem.length || !next.startsWith(stem.substring(0, last))) return false
  // With an earlier syllable unchanged, the last one may be anything Korean: backspace and cycling keys
  // take it back to a single consonant.
  if (last > 0 && stem[last - 1] in '가'..'힣' && isKorean(next.substring(last, last + 1))) return true
  if (next[last] == stem[last]) return next.length > stem.length
  val initial = initialOf(stem[last])
  return initial >= 0 && next[last] in '가'..'힣' && initialOf(next[last]) == initial
}
