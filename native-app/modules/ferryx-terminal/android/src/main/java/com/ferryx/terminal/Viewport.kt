package com.ferryx.terminal

import kotlin.math.max
import kotlin.math.min

/**
 * Which part of the screen the view shows, in pixels. A screen that is higher than the view, as while
 * the keyboard is open, follows the cursor until someone drags it.
 */
internal class Viewport {
  var left = 0f
    private set
  private var draggedTop: Float? = null

  fun top(screen: Screen, height: Int, cellHeight: Int): Float {
    return draggedTop?.coerceAtMost(most(screen.rows, cellHeight, height)) ?: followed(screen, height, cellHeight)
  }

  private fun followed(screen: Screen, height: Int, cellHeight: Int) =
    min(most(screen.rows, cellHeight, height), max(0, (screen.cursor.row + 1) * cellHeight - height).toFloat())

  /** Moves the content by [distance]; returns what of it there was no room for. */
  fun dragDown(distance: Float, screen: Screen, height: Int, cellHeight: Int): Float {
    val before = top(screen, height, cellHeight)
    val after = (before - distance).coerceIn(0f, most(screen.rows, cellHeight, height))
    draggedTop = after.takeIf { it != followed(screen, height, cellHeight) }
    return distance - (before - after)
  }

  fun pansSideways(screen: Screen, width: Int, cellWidth: Int) = most(screen.cols, cellWidth, width) > 0

  fun dragSideways(distance: Float, screen: Screen, width: Int, cellWidth: Int) {
    left = (left - distance).coerceIn(0f, most(screen.cols, cellWidth, width))
  }

  /** After the view, the letters or the screen changed their size. */
  fun fit(screen: Screen?, width: Int, height: Int, cellWidth: Int, cellHeight: Int) {
    if (screen == null || most(screen.rows, cellHeight, height) == 0f) follow()
    left = if (screen == null) 0f else left.coerceIn(0f, most(screen.cols, cellWidth, width))
  }

  /** Shows the cursor again. */
  fun follow() {
    draggedTop = null
  }

  private fun most(count: Int, cell: Int, room: Int) = max(0, count * cell - room).toFloat()
}
