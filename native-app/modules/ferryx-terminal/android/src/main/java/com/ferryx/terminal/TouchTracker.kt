package com.ferryx.terminal

import kotlin.math.abs
import kotlin.math.hypot
import kotlin.math.max

// Distances are in density-independent pixels, times in milliseconds. TouchTracker.swift is the same,
// and both run fixtures/touches.json.

internal data class Touch(val id: Int, val x: Float, val y: Float)

internal enum class Handle { START, END }

/** What fingers do to the terminal. */
internal interface TouchActions {
  fun tapped(x: Float, y: Float)
  /** A drag began that is not about the selection. */
  fun dragStarted()
  fun scrolled(distance: Float)
  fun flung(velocity: Float)
  fun panned(distance: Float)
  fun swiped(forward: Boolean)
  fun scaled(factor: Float)
  fun scaleEnded()
  fun wordHeld(x: Float, y: Float)
  /** A mouse or a pen selects by dragging. */
  fun selectionStarted(x: Float, y: Float)
  fun selectionMoved(x: Float, y: Float)
  fun handleMoved(handle: Handle, x: Float, y: Float)
  fun selectionEnded()
}

internal const val LONG_PRESS_MS = 450L
private const val SLOP = 8f
/** Two fingers mean nothing yet before one of them went this far. */
private const val DECIDE = 24f
private const val PINCH_SCALE = 1.15f
/** Fingers that move apart this much more than they move along are pinching. */
private const val PINCH_LEAN = 2f
private const val SWIPE = 40f
/** Left of this the system's back gesture starts. */
private const val EDGE = 24f
/** In distance per millisecond. */
private const val FLING = 0.15f
private const val STILL_MS = 100L

internal class TouchTracker(private val actions: TouchActions) {
  private enum class Mode { NONE, SYSTEM, UNDECIDED, SCROLL, PAN, SWIPE, TWO, PINCH, SELECT, HANDLE }

  private var mode = Mode.NONE
  private var start = listOf<Touch>()
  private var last = listOf<Touch>()
  private var lastTime = 0L
  private var velocity = 0f
  private var precise = false
  private var pans = false
  private var handle = Handle.START

  /** Whether a long press would still select. */
  val canHold get() = mode == Mode.UNDECIDED

  /** Whether the fingers do something that only the terminal may have. */
  val drags get() = mode != Mode.NONE && mode != Mode.SYSTEM && mode != Mode.UNDECIDED

  /** The first finger. [precise]: a mouse or a pen. [pans]: the screen is wider than the view. */
  fun began(touch: Touch, time: Long, precise: Boolean = false, handle: Handle? = null, pans: Boolean = false) {
    start = listOf(touch)
    last = start
    lastTime = time
    velocity = 0f
    this.precise = precise
    this.pans = pans
    mode = Mode.UNDECIDED
    if (handle != null) {
      this.handle = handle
      mode = Mode.HANDLE
    }
  }

  /** One more finger; [touches] are all of them. */
  fun joined(touches: List<Touch>) {
    if (touches.size != 2 || mode == Mode.SYSTEM || mode == Mode.HANDLE || mode == Mode.SELECT || precise) return
    start = touches
    last = touches
    velocity = 0f
    mode = Mode.TWO
  }

  fun held() {
    if (!canHold) return
    mode = Mode.SELECT
    actions.wordHeld(start[0].x, start[0].y)
  }

  fun moved(touches: List<Touch>, time: Long) {
    when (mode) {
      Mode.NONE, Mode.SYSTEM -> return
      Mode.UNDECIDED -> decide(touches[0])
      Mode.TWO -> decideTwo(touches)
      else -> Unit
    }
    follow(touches, time)
    last = touches
    lastTime = time
  }

  private fun decide(touch: Touch) {
    val x = touch.x - start[0].x
    val y = touch.y - start[0].y
    if (hypot(x, y) <= SLOP) return
    if (precise) {
      mode = Mode.SELECT
      actions.selectionStarted(start[0].x, start[0].y)
      return
    }
    mode = when {
      abs(y) >= abs(x) -> Mode.SCROLL
      start[0].x <= EDGE -> Mode.SYSTEM
      pans -> Mode.PAN
      else -> Mode.SWIPE
    }
    if (mode != Mode.SYSTEM) actions.dragStarted()
  }

  private fun decideTwo(touches: List<Touch>) {
    if (touches.size != 2) return
    val travel = max(distance(start[0], touches[0]), distance(start[1], touches[1]))
    if (travel < DECIDE) return
    val before = distance(start[0], start[1])
    val now = distance(touches[0], touches[1])
    val scale = if (before > 0) now / before else 1f
    val along = hypot(middleX(touches) - middleX(start), middleY(touches) - middleY(start))
    val pinches = scale > PINCH_SCALE || scale <= 1 / PINCH_SCALE || abs(now - before) > PINCH_LEAN * along
    mode = if (pinches) Mode.PINCH else Mode.SCROLL
    // What the fingers did until now was for finding out.
    last = touches
    if (pinches) start = touches
    actions.dragStarted()
  }

  private fun follow(touches: List<Touch>, time: Long) {
    when (mode) {
      // The middle of more fingers is somewhere else, which is no movement.
      Mode.SCROLL -> if (touches.size == last.size) {
        val distance = middleY(touches) - middleY(last)
        val took = time - lastTime
        velocity = when {
          took >= STILL_MS -> 0f
          took <= 0 -> velocity
          velocity == 0f -> distance / took
          else -> velocity * 0.35f + distance / took * 0.65f
        }
        if (distance != 0f) actions.scrolled(distance)
      }
      Mode.PAN -> actions.panned(touches[0].x - last[0].x)
      Mode.PINCH -> if (touches.size == 2) actions.scaled(distance(touches[0], touches[1]) / max(1f, distance(start[0], start[1])))
      Mode.SELECT -> if (touches[0] != last[0]) actions.selectionMoved(touches[0].x, touches[0].y)
      Mode.HANDLE -> actions.handleMoved(handle, touches[0].x, touches[0].y)
      else -> Unit
    }
  }

  /** The first finger that goes up ends what all of them did. */
  fun ended(touch: Touch, time: Long) {
    val was = mode
    mode = Mode.NONE
    when (was) {
      Mode.UNDECIDED -> actions.tapped(touch.x, touch.y)
      Mode.SCROLL -> if (time - lastTime < STILL_MS && abs(velocity) >= FLING) actions.flung(velocity)
      Mode.SWIPE -> {
        val x = touch.x - start[0].x
        if (abs(x) >= SWIPE && abs(x) > abs(touch.y - start[0].y)) actions.swiped(forward = x < 0)
      }
      Mode.PINCH -> actions.scaleEnded()
      Mode.SELECT, Mode.HANDLE -> actions.selectionEnded()
      Mode.NONE, Mode.SYSTEM, Mode.PAN, Mode.TWO -> Unit
    }
  }

  fun cancelled() {
    val was = mode
    mode = Mode.NONE
    if (was == Mode.PINCH) actions.scaleEnded()
    if (was == Mode.SELECT || was == Mode.HANDLE) actions.selectionEnded()
  }

  private fun distance(a: Touch, b: Touch) = hypot(a.x - b.x, a.y - b.y)
  private fun middleX(touches: List<Touch>) = touches.sumOf { it.x.toDouble() }.toFloat() / touches.size
  private fun middleY(touches: List<Touch>) = touches.sumOf { it.y.toDouble() }.toFloat() / touches.size
}

/** Turns distances into the rows the host scrolls by: whole rows, in messages that do not pile up. */
internal class ScrollMeter {
  private var rows = 0f
  private var sentAt: Long? = null

  /** [distance] in rows; down, which shows earlier output, is positive. */
  fun add(distance: Float) {
    rows = (rows - distance).coerceIn(-BACKLOG, BACKLOG)
  }

  /** The rows to send now, or 0. */
  fun take(time: Long): Int {
    if (waitFrom(time) > 0) return 0
    val whole = rows.toInt().coerceIn(-MOST_ROWS, MOST_ROWS)
    if (whole != 0) {
      rows -= whole
      sentAt = time
    }
    return whole
  }

  /** How long what is left has to wait, or null if there is nothing to send. */
  fun waitFor(time: Long): Long? = if (abs(rows) < 1) null else waitFrom(time)

  private fun waitFrom(time: Long) = sentAt?.let { max(0, it + INTERVAL_MS - time) } ?: 0

  fun clear() {
    rows = 0f
  }

  private companion object {
    const val INTERVAL_MS = 33L
    const val MOST_ROWS = 10
    const val BACKLOG = 120f
  }
}
