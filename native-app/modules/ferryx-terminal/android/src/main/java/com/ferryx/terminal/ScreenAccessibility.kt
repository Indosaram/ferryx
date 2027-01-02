package com.ferryx.terminal

import android.graphics.Rect
import android.os.Bundle
import android.view.accessibility.AccessibilityNodeInfo
import androidx.core.view.accessibility.AccessibilityNodeInfoCompat
import androidx.customview.widget.ExploreByTouchHelper

/** Lets a screen reader read the terminal row by row. */
internal class ScreenAccessibility(private val view: TerminalView) : ExploreByTouchHelper(view) {
  override fun getVirtualViewAt(x: Float, y: Float): Int =
    view.cellAt(x, y)?.row?.takeIf { textOf(it).isNotBlank() } ?: HOST_ID

  override fun getVisibleVirtualViews(ids: MutableList<Int>) {
    for (row in view.screen?.lines.orEmpty().indices) if (textOf(row).isNotBlank()) ids += row
  }

  override fun onPopulateNodeForVirtualView(row: Int, node: AccessibilityNodeInfoCompat) {
    // Asked about a row that is gone by now, a node still needs a text and a size.
    node.text = textOf(row).ifBlank { " " }
    val bounds = view.boundsOf(row)
    // Deprecated, yet the helper takes the bounds in the view from nowhere else.
    @Suppress("DEPRECATION")
    node.setBoundsInParent(if (bounds.isEmpty) Rect(0, 0, 1, 1) else bounds)
    node.addAction(AccessibilityNodeInfoCompat.AccessibilityActionCompat.ACTION_CLICK)
  }

  override fun onPerformActionForVirtualView(row: Int, action: Int, arguments: Bundle?): Boolean {
    if (action != AccessibilityNodeInfo.ACTION_CLICK) return false
    view.tapRow(row)
    return true
  }

  private fun textOf(row: Int) = view.screen?.lines?.getOrNull(row)?.text.orEmpty()
}
