package com.ferryx.terminal

import android.view.KeyEvent

internal const val ENTER = "\r"
internal const val BACKSPACE = "\u007F"
private const val ESCAPE = "\u001B"

// The bytes of modified keys are those of ui/src/remote/RemoteTerminal.tsx, and of TerminalView.swift.

/** What the terminal receives for a key that types no text, or null for a key that has no meaning there. */
internal fun keySequence(keyCode: Int, shift: Boolean, ctrl: Boolean, alt: Boolean): String? {
  // Only Ctrl and Alt are told to the program, and only on the keys that move the cursor.
  fun cursor(final: Char) =
    if (ctrl || alt) "$ESCAPE[1;${1 + (if (alt) 2 else 0) + (if (ctrl) 4 else 0)}$final" else "$ESCAPE[$final"
  return when (keyCode) {
    KeyEvent.KEYCODE_ENTER, KeyEvent.KEYCODE_NUMPAD_ENTER -> ENTER
    KeyEvent.KEYCODE_TAB -> if (shift) "$ESCAPE[Z" else "\t"
    KeyEvent.KEYCODE_ESCAPE -> ESCAPE
    KeyEvent.KEYCODE_DPAD_UP -> cursor('A')
    KeyEvent.KEYCODE_DPAD_DOWN -> cursor('B')
    KeyEvent.KEYCODE_DPAD_RIGHT -> cursor('C')
    KeyEvent.KEYCODE_DPAD_LEFT -> cursor('D')
    KeyEvent.KEYCODE_MOVE_HOME -> cursor('H')
    KeyEvent.KEYCODE_MOVE_END -> cursor('F')
    KeyEvent.KEYCODE_FORWARD_DEL -> "$ESCAPE[3~"
    KeyEvent.KEYCODE_PAGE_UP -> "$ESCAPE[5~"
    KeyEvent.KEYCODE_PAGE_DOWN -> "$ESCAPE[6~"
    else -> null
  }
}

/** The control character Ctrl makes of `char`, or null where there is none. */
internal fun controlCharacter(char: Char): String? {
  val code = when (char) {
    in 'a'..'z' -> char - 'a' + 1
    in 'A'..'Z' -> char - 'A' + 1
    ' ', '@', '2' -> 0
    '[', '3' -> 27
    '\\', '4' -> 28
    ']', '5' -> 29
    '^', '6' -> 30
    '_', '7' -> 31
    '?', '8' -> 127
    else -> return null
  }
  return code.toChar().toString()
}

/** Alt is sent as an Escape before the key. */
internal fun metaSequence(char: Char) = "$ESCAPE$char"
