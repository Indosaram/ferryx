package com.ferryx.terminal

import android.view.KeyEvent

internal const val ENTER = "\r"
internal const val BACKSPACE = "\u007F"

/** What the terminal receives for a key that types no text, or null for a key that has no meaning there. */
internal fun keySequence(keyCode: Int, shift: Boolean): String? = when (keyCode) {
  KeyEvent.KEYCODE_ENTER, KeyEvent.KEYCODE_NUMPAD_ENTER -> ENTER
  KeyEvent.KEYCODE_TAB -> if (shift) "\u001B[Z" else "\t"
  KeyEvent.KEYCODE_ESCAPE -> "\u001B"
  KeyEvent.KEYCODE_DPAD_UP -> "\u001B[A"
  KeyEvent.KEYCODE_DPAD_DOWN -> "\u001B[B"
  KeyEvent.KEYCODE_DPAD_RIGHT -> "\u001B[C"
  KeyEvent.KEYCODE_DPAD_LEFT -> "\u001B[D"
  KeyEvent.KEYCODE_MOVE_HOME -> "\u001B[H"
  KeyEvent.KEYCODE_MOVE_END -> "\u001B[F"
  KeyEvent.KEYCODE_FORWARD_DEL -> "\u001B[3~"
  KeyEvent.KEYCODE_PAGE_UP -> "\u001B[5~"
  KeyEvent.KEYCODE_PAGE_DOWN -> "\u001B[6~"
  else -> null
}
