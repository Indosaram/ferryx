package com.ferryx.terminal

import android.graphics.Rect
import android.view.ActionMode
import android.view.Menu
import android.view.MenuItem
import android.view.View

/** An entry of the menu next to a selection or under a mouse pointer. */
internal class MenuAction(val title: CharSequence, val run: () -> Unit)

/** The system's floating menu. */
internal class SelectionMenu(private val view: View) {
  private var shown: ActionMode? = null

  /** [anchor], in the view, is what the menu does not cover. [closed]: the person sent it away. */
  fun show(actions: List<MenuAction>, anchor: () -> Rect, closed: () -> Unit) {
    hide()
    shown = view.startActionMode(object : ActionMode.Callback2() {
      override fun onCreateActionMode(mode: ActionMode, menu: Menu): Boolean {
        actions.forEachIndexed { index, action -> menu.add(Menu.NONE, index, index, action.title).setShowAsAction(MenuItem.SHOW_AS_ACTION_ALWAYS) }
        return true
      }

      override fun onPrepareActionMode(mode: ActionMode, menu: Menu) = false

      override fun onActionItemClicked(mode: ActionMode, item: MenuItem): Boolean {
        actions[item.itemId].run()
        mode.finish()
        return true
      }

      override fun onDestroyActionMode(mode: ActionMode) {
        if (shown !== mode) return
        shown = null
        closed()
      }

      override fun onGetContentRect(mode: ActionMode, view: View, rect: Rect) = rect.set(anchor())
    }, ActionMode.TYPE_FLOATING)
  }

  fun move() {
    shown?.invalidateContentRect()
  }

  /** Without telling anyone that it closed. */
  fun hide() {
    val mode = shown ?: return
    shown = null
    mode.finish()
  }
}
