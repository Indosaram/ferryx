package com.ferryx.terminal

import android.view.inputmethod.BaseInputConnection

/** Lets the on-screen keyboard edit the terminal's hidden text field. */
internal class TerminalInputConnection(private val view: TerminalView) : BaseInputConnection(view, true) {
  private var openEdits = 0

  override fun getEditable() = view.field

  // Every change arrives between these two calls, also a single one: BaseInputConnection makes them itself.
  override fun beginBatchEdit(): Boolean {
    openEdits++
    return true
  }

  override fun endBatchEdit(): Boolean {
    if (openEdits > 0 && --openEdits == 0) view.fieldEdited()
    return openEdits > 0
  }

  override fun commitText(text: CharSequence, newCursorPosition: Int): Boolean {
    if ('\n' !in text) return super.commitText(text, newCursorPosition)
    if (text.length == 1) view.press(ENTER) else view.insertPasted(text.toString())
    return true
  }

  override fun deleteSurroundingText(beforeLength: Int, afterLength: Int): Boolean =
    if (view.field.isEmpty()) deleteForProgram(beforeLength) else super.deleteSurroundingText(beforeLength, afterLength)

  override fun deleteSurroundingTextInCodePoints(beforeLength: Int, afterLength: Int): Boolean =
    if (view.field.isEmpty()) deleteForProgram(beforeLength) else super.deleteSurroundingTextInCodePoints(beforeLength, afterLength)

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
