package com.ferryx.terminal

import android.content.Context
import android.view.KeyEvent
import expo.modules.kotlin.AppContext
import expo.modules.kotlin.viewevent.EventDispatcher
import expo.modules.kotlin.views.ExpoView

/** Around a text field whose Enter sends: Shift+Enter on a hardware keyboard, which the field takes for Enter too, is a line break. */
internal class LineKeys(context: Context, appContext: AppContext) : ExpoView(context, appContext) {
  private val onLineBreak by EventDispatcher()

  override fun dispatchKeyEvent(event: KeyEvent): Boolean {
    val enter = event.keyCode == KeyEvent.KEYCODE_ENTER || event.keyCode == KeyEvent.KEYCODE_NUMPAD_ENTER
    if (!enter || !event.isShiftPressed) return super.dispatchKeyEvent(event)
    if (event.action == KeyEvent.ACTION_DOWN) onLineBreak(emptyMap<String, Any>())
    return true
  }
}
