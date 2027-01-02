package com.ferryx.terminal

import android.animation.ValueAnimator
import android.content.ClipboardManager
import android.content.Context
import android.graphics.Canvas
import android.graphics.Paint
import android.graphics.Rect
import android.net.Uri
import android.os.Build
import android.text.Editable
import android.text.InputType
import android.text.Selection
import android.text.SpannableStringBuilder
import android.view.HapticFeedbackConstants
import android.view.InputDevice
import android.view.KeyCharacterMap
import android.view.KeyEvent
import android.view.MotionEvent
import android.view.inputmethod.BaseInputConnection
import android.view.inputmethod.EditorInfo
import android.view.inputmethod.InputConnection
import android.view.inputmethod.InputMethodManager
import androidx.core.view.ViewCompat
import expo.modules.kotlin.AppContext
import expo.modules.kotlin.viewevent.EventDispatcher
import expo.modules.kotlin.views.ExpoView
import kotlinx.coroutines.CancellableContinuation
import kotlinx.coroutines.CoroutineDispatcher
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.isActive
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.launch
import kotlinx.coroutines.suspendCancellableCoroutine
import kotlinx.coroutines.withContext
import kotlin.coroutines.resume
import kotlin.math.abs
import kotlin.math.hypot
import kotlin.math.pow
import kotlin.math.roundToInt

private const val MAX_COLS = 512
private const val MAX_ROWS = 256
private const val BLINK_MS = 530L

/** The sizes that pinching gives. */
internal const val MIN_FONT_SIZE = 12f
internal const val MAX_FONT_SIZE = 36f

/** In density-independent pixels. */
private const val HANDLE_RADIUS = 7f
private const val HANDLE_REACH = 24f

/** What is left of a fling's speed after a millisecond, and the speed (per millisecond) at which it ends. */
private const val FLING_DECAY = 0.998f
private const val FLING_END = 0.02f

/** Sent text the keyboard may look back at; typing without an Enter must not grow the field forever. */
private const val MAX_CONTEXT = 1000

/** Shows the screen the host sends and turns what a keyboard does into the characters to send back. */
class TerminalView(context: Context, appContext: AppContext) : ExpoView(context, appContext) {
  private val onInput by EventDispatcher()
  private val onPaste by EventDispatcher()
  private val onGeometryChange by EventDispatcher()
  private val onTap by EventDispatcher()
  private val onScroll by EventDispatcher()
  private val onSwipe by EventDispatcher()
  private val onFontSize by EventDispatcher<Map<String, Any?>>()
  private val onModes by EventDispatcher()
  private val onPasteImage by EventDispatcher()

  // What the view takes from the system and reports to JavaScript; tests put their own in place.
  internal var emitInput: (Map<String, Any>) -> Unit = { onInput(it) }
  internal var emitPaste: (Map<String, Any>) -> Unit = { onPaste(it) }
  internal var emitGeometry: (Map<String, Any>) -> Unit = { onGeometryChange(it) }
  internal var emitTap: (Map<String, Any>) -> Unit = { onTap(it) }
  internal var emitScroll: (Map<String, Any>) -> Unit = { onScroll(it) }
  internal var emitSwipe: (Map<String, Any>) -> Unit = { onSwipe(it) }
  internal var emitFontSize: (Map<String, Any?>) -> Unit = { onFontSize(it) }
  internal var emitModes: (Map<String, Any>) -> Unit = { onModes(it) }
  internal var emitPasteImage: (Map<String, Any>) -> Unit = { onPasteImage(it) }
  internal var keyboardLanguage: () -> String? = {
    keyboard.currentInputMethodSubtype?.let { it.languageTag.ifEmpty { it.locale } }
  }
  internal var deviceLanguages: () -> List<String> = {
    val locales = resources.configuration.locales
    List(locales.size()) { locales[it].toLanguageTag() }
  }
  internal var unicodeOf: (KeyEvent, Int) -> Int = { event, meta -> event.getUnicodeChar(meta) }

  private val renderer = ScreenRenderer(symbolFont(context))
  private val viewport = Viewport()
  private val accessibility = ScreenAccessibility(this)
  internal var screen: Screen? = null
    private set

  /** One thread at a time, so frames are applied in the order they came. */
  internal var decoding: CoroutineDispatcher = Dispatchers.Default.limitedParallelism(1)

  /** Counts resets, so that a frame decoded before one is not shown after it. */
  private var generation = 0

  /** Frames that were applied but are not on screen yet. */
  private val undrawn = LinkedHashSet<CancellableContinuation<Double?>>()
  private var visible = false

  /** What the keyboard edits. It holds recent text because keyboards look at what is before the cursor. */
  internal val field: Editable = SpannableStringBuilder().also { Selection.setSelection(it, 0) }
  private val sink = InputSink()

  /** The accent of a dead key, waiting for the letter it belongs to; 0 if there is none. */
  private var accent = 0
  private val keyboard = context.getSystemService(Context.INPUT_METHOD_SERVICE) as InputMethodManager

  private var cursorShown = true
  private val blink = Runnable {
    cursorShown = !cursorShown
    invalidate()
    scheduleBlink()
  }

  private val background = CoroutineScope(SupervisorJob() + Dispatchers.Main)

  init {
    setWillNotDraw(false)
    isFocusable = true
    isFocusableInTouchMode = true
    ViewCompat.setAccessibilityDelegate(this, accessibility)
  }

  // Screen

  internal fun setTheme(theme: Theme) {
    renderer.theme = theme
    invalidate()
  }

  /** In density-independent pixels, like every size in React Native. */
  fun setFontSize(size: Float) {
    if (pinchedFrom != null) return
    fontSize = size
    applyFontSize(size)
  }

  private var fontSize = 13f

  /** The size when two fingers started to change it. */
  private var pinchedFrom: Float? = null

  private fun applyFontSize(size: Float) {
    renderer.setTextSize(size * density)
    lettersChanged()
  }

  fun setFontFamilies(families: List<String>) {
    renderer.setFamilies(families)
    lettersChanged()
  }

  private fun lettersChanged() {
    viewport.fit(screen, width, height, renderer.cellWidth, renderer.cellHeight)
    reportGeometry()
    menu.move()
    invalidate()
  }

  private val density get() = resources.displayMetrics.density

  /** What a search found, from the host or from [find], and the row in view that the person is at. */
  internal fun setMatches(matches: List<Match>, current: Cell?) {
    this.matches = matches
    currentMatch = current
    marks = Marks(selection, matches, current)
    invalidate()
  }

  private var matches = emptyList<Match>()
  private var currentMatch: Cell? = null
  private var marks = Marks()

  internal var menuLabels: Map<String, String> = emptyMap()

  /**
   * Applies a `grid` or `gridDiff` frame. Returns when it was drawn, on the clock of [now], or null
   * if the terminal is out of sight.
   */
  suspend fun applyFrame(text: String): Double? {
    val asked = generation
    val frame = withContext(decoding) { decodeFrame(text) }
    if (asked != generation) return null
    show(Screen.after(screen, frame))
    restartBlink()
    invalidate()
    return awaitDrawing()
  }

  private fun show(next: Screen) {
    val previous = screen
    // A selection stands for its text. Output that changes it must not be copied in its place.
    val selected = selection
    if (selected != null && previous?.textIn(selected) != next.textIn(selected)) select(null)
    screen = next
    if (previous?.cols != next.cols || previous?.rows != next.rows) viewport.fit(next, width, height, renderer.cellWidth, renderer.cellHeight)
    if (previous?.bracketedPaste != next.bracketedPaste || previous?.search != next.search) {
      emitModes(mapOf("bracketedPaste" to next.bracketedPaste, "search" to next.search))
    }
    accessibility.invalidateRoot()
  }

  /** Forgets the screen, for a terminal that now shows another session. */
  fun reset() {
    generation++
    stopFling()
    select(null)
    screen = null
    viewport.fit(screen, width, height, renderer.cellWidth, renderer.cellHeight)
    clearField()
    // Also a keyboard that composed nothing remembers the other session's text until it starts over.
    keyboard.restartInput(this)
    invalidate()
  }

  private suspend fun awaitDrawing(): Double? {
    if (!visible) return null
    return suspendCancellableCoroutine { frame ->
      undrawn += frame
      frame.invokeOnCancellation { undrawn -= frame }
      val drawn = Runnable { if (undrawn.remove(frame)) frame.resume(now()) }
      if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.Q) {
        viewTreeObserver.registerFrameCommitCallback(drawn)
      } else {
        postOnAnimation { post(drawn) }
      }
    }
  }

  override fun onVisibilityAggregated(isVisible: Boolean) {
    super.onVisibilityAggregated(isVisible)
    visible = isVisible
    if (!isVisible) {
      val waiting = undrawn.toList()
      undrawn.clear()
      waiting.forEach { it.resume(null) }
    }
    restartBlink()
  }

  override fun onSizeChanged(width: Int, height: Int, oldWidth: Int, oldHeight: Int) {
    super.onSizeChanged(width, height, oldWidth, oldHeight)
    viewport.fit(screen, width, height, renderer.cellWidth, renderer.cellHeight)
    menu.move()
    reportGeometry()
  }

  private var geometry: Pair<Int, Int>? = null

  private fun reportGeometry() {
    // The program would draw everything anew for each size between the fingers.
    if (width == 0 || height == 0 || pinchedFrom != null) return
    val fits = (width / renderer.cellWidth).coerceIn(1, MAX_COLS) to (height / renderer.cellHeight).coerceIn(1, MAX_ROWS)
    if (fits == geometry) return
    geometry = fits
    emitGeometry(mapOf("cols" to fits.first, "rows" to fits.second))
  }

  override fun onDraw(canvas: Canvas) {
    super.onDraw(canvas)
    // React Native lets views draw outside their bounds, and the renderer fills all it is given.
    canvas.save()
    canvas.clipRect(0, 0, width, height)
    renderer.draw(canvas, viewport.left, top, screen, marks, sink.pending, cursorShown)
    for (handle in Handle.entries) drawHandle(canvas, handle)
    canvas.restore()
  }

  private val top get() = screen?.let { viewport.top(it, height, renderer.cellHeight) } ?: 0f

  private fun restartBlink() {
    removeCallbacks(blink)
    cursorShown = true
    scheduleBlink()
  }

  private fun scheduleBlink() {
    val cursor = screen?.cursor ?: return
    val animated = Build.VERSION.SDK_INT < Build.VERSION_CODES.O || ValueAnimator.areAnimatorsEnabled()
    if (visible && cursor.visible && cursor.blinking && animated) postDelayed(blink, BLINK_MS)
  }

  // Selection

  private var selection: CellRange? = null
  private val menu = SelectionMenu(this)
  private val handlePaint = Paint(Paint.ANTI_ALIAS_FLAG)

  private fun select(range: CellRange?) {
    if (range == selection) return
    selection = range
    marks = Marks(range, matches, currentMatch)
    if (range == null) menu.hide() else menu.move()
    invalidate()
  }

  /** The cell at a point of the view, the nearest one for a point outside the screen; null without a screen. */
  internal fun cellAt(x: Float, y: Float): Cell? {
    val screen = screen ?: return null
    return Cell(
      ((y + top) / renderer.cellHeight).toInt().coerceIn(0, screen.lines.lastIndex),
      ((x + viewport.left) / renderer.cellWidth).toInt().coerceIn(0, screen.cols - 1)
    )
  }

  internal fun boundsOf(row: Int): Rect {
    val y = (row * renderer.cellHeight - top).roundToInt()
    return Rect(0, y, width, y + renderer.cellHeight).apply { if (!intersect(0, 0, width, height)) setEmpty() }
  }

  /** Where the round part of a handle is: below the edge of the selection that it moves. */
  private fun handleAt(handle: Handle): Pair<Float, Float>? {
    val range = selection ?: return null
    val (row, column) = if (handle == Handle.START) range.start else Cell(range.end.row, minOf(range.end.column, screen!!.cols - 1) + 1)
    return column * renderer.cellWidth - viewport.left to (row + 1) * renderer.cellHeight - top + HANDLE_RADIUS * density
  }

  private fun drawHandle(canvas: Canvas, handle: Handle) {
    val (x, y) = handleAt(handle) ?: return
    handlePaint.color = renderer.theme.selection or 0xFF000000.toInt()
    val radius = HANDLE_RADIUS * density
    canvas.drawRect(x - density, y - radius - renderer.cellHeight, x + density, y, handlePaint)
    canvas.drawCircle(x, y, radius, handlePaint)
  }

  private fun handleNear(x: Float, y: Float): Handle? = Handle.entries
    .mapNotNull { handle -> handleAt(handle)?.let { handle to hypot(it.first - x, it.second - y) } }
    .filter { it.second <= HANDLE_REACH * density }
    .minByOrNull { it.second }?.first

  private fun showSelectionMenu() {
    if (selection == null || !isAttachedToWindow) return
    menu.show(
      listOf(
        MenuAction(context.getText(android.R.string.copy)) { copySelection() },
        MenuAction(context.getText(android.R.string.paste)) { pasteClipboard() },
        MenuAction(context.getText(android.R.string.selectAll)) {
          // This menu takes its selection along when it closes, right after this.
          post {
            screen?.let { select(it.all()) }
            showSelectionMenu()
          }
        }
      ),
      anchor = {
        val range = selection
        if (range == null) Rect() else boundsOf(range.start.row).apply { union(boundsOf(range.end.row)) }
      },
      closed = { select(null) }
    )
  }

  /** What a mouse's second button shows. */
  private fun showPointerMenu(x: Float, y: Float) {
    val copy = MenuAction(context.getText(android.R.string.copy)) { copySelection() }
    menu.show(
      listOfNotNull(
        copy.takeIf { selection != null },
        menuLabels["copyScreen"]?.let { MenuAction(it) { copyScreen() } },
        MenuAction(context.getText(android.R.string.paste)) { pasteClipboard() },
        menuLabels["resetFontSize"]?.let { MenuAction(it) { emitFontSize(mapOf("size" to null, "done" to true)) } }
      ),
      anchor = { Rect(x.toInt(), y.toInt(), x.toInt() + 1, y.toInt() + 1) },
      closed = {}
    )
  }

  private fun copySelection() {
    val range = selection ?: return
    screen?.textIn(range)?.takeIf { it.isNotEmpty() }?.let { copy(context, it) }
    select(null)
  }

  /** False if there is nothing on the screen. */
  fun copyScreen(): Boolean {
    val text = screen?.let { it.textIn(it.all()) }.orEmpty()
    if (text.isNotEmpty()) copy(context, text)
    return text.isNotEmpty()
  }

  internal fun find(query: String): List<Match> = screen?.find(query).orEmpty()

  // Touch

  private val meter = ScrollMeter()
  private val sendScroll = Runnable { flushScroll() }
  private val hold = Runnable { tracker.held() }
  private var fling: Runnable? = null

  private fun flushScroll() {
    removeCallbacks(sendScroll)
    val time = clock()
    meter.take(time).takeIf { it != 0 }?.let { emitScroll(mapOf("rows" to it)) }
    meter.waitFor(time)?.let { postDelayed(sendScroll, maxOf(1, it)) }
  }

  private fun clock() = System.nanoTime() / 1_000_000

  /** Moves what is hidden into view first, then asks the host for other rows. [distance] in pixels. */
  private fun scroll(distance: Float) {
    val screen = screen ?: return
    val rest = viewport.dragDown(distance, screen, height, renderer.cellHeight)
    if (rest != distance) invalidate()
    if (rest == 0f) return
    meter.add(rest / renderer.cellHeight)
    flushScroll()
  }

  private fun stopFling() {
    fling?.let(::removeCallbacks)
    fling = null
    removeCallbacks(sendScroll)
    meter.clear()
  }

  private val animated get() = Build.VERSION.SDK_INT < Build.VERSION_CODES.O || ValueAnimator.areAnimatorsEnabled()

  private val tracker = TouchTracker(object : TouchActions {
    /** The end of the selection that stays while the other one moves. */
    private var anchor: CellRange? = null

    private fun cell(x: Float, y: Float) = cellAt(x * density, y * density)

    override fun tapped(x: Float, y: Float) {
      if (selection != null) select(null) else tapAt(x * density, y * density)
    }

    override fun dragStarted() = select(null)

    override fun scrolled(distance: Float) = scroll(distance * density)

    override fun flung(velocity: Float) {
      if (!animated) return
      var speed = velocity
      var before = clock()
      fling = object : Runnable {
        override fun run() {
          val time = clock()
          val took = (time - before).toFloat()
          before = time
          speed *= FLING_DECAY.pow(took)
          scroll(speed * took * density)
          if (abs(speed) > FLING_END) postOnAnimation(this) else fling = null
        }
      }.also(::postOnAnimation)
    }

    override fun panned(distance: Float) {
      viewport.dragSideways(distance * density, screen ?: return, width, renderer.cellWidth)
      invalidate()
    }

    override fun swiped(forward: Boolean) = emitSwipe(mapOf("direction" to if (forward) "next" else "previous"))

    override fun scaled(factor: Float) {
      val from = pinchedFrom ?: fontSize.also { pinchedFrom = it }
      val size = (from * factor).roundToInt().toFloat().coerceIn(MIN_FONT_SIZE, MAX_FONT_SIZE)
      if (size == fontSize) return
      fontSize = size
      applyFontSize(size)
      emitFontSize(mapOf("size" to size, "done" to false))
    }

    override fun scaleEnded() {
      val changed = pinchedFrom != null
      pinchedFrom = null
      if (!changed) return
      reportGeometry()
      emitFontSize(mapOf("size" to fontSize, "done" to true))
    }

    override fun wordHeld(x: Float, y: Float) {
      performHapticFeedback(HapticFeedbackConstants.LONG_PRESS)
      val cell = cell(x, y)
      // A blank has nothing to copy, yet this is where people look for Paste.
      val word = cell?.let { screen?.wordAt(it) ?: CellRange(it, it) }
      anchor = word
      select(word)
    }

    override fun selectionStarted(x: Float, y: Float) {
      anchor = cell(x, y)?.let { CellRange(it, it) }
      select(anchor)
    }

    override fun selectionMoved(x: Float, y: Float) {
      val anchor = anchor ?: return
      val cell = cell(x, y) ?: return
      select(CellRange(minOf(anchor.start, cell), maxOf(anchor.end, cell)))
    }

    override fun handleMoved(handle: Handle, x: Float, y: Float) {
      val range = selection ?: return
      // The finger is on the handle, which hangs below the row it stands for.
      val cell = cell(x, y - HANDLE_RADIUS - renderer.cellHeight / density / 2) ?: return
      select(
        if (handle == Handle.START) CellRange(minOf(cell, range.end), range.end)
        else CellRange(range.start, maxOf(range.start, cell))
      )
    }

    override fun selectionEnded() {
      if (selection != null) showSelectionMenu()
    }
  })

  internal fun tapRow(row: Int) = tapAt(width / 2f, boundsOf(row).exactCenterY())

  /** JavaScript decides what a tap means: it knows links, and shows the keyboard otherwise. */
  private fun tapAt(x: Float, y: Float) {
    val cell = cellAt(x, y)
    val line = cell?.let { LogicalLine(screen!!, it.row) }
    emitTap(mapOf("text" to line?.text.orEmpty(), "offset" to (cell?.let { line?.offsetOf(it) } ?: -1)))
  }

  private fun MotionEvent.touches(except: Int = -1) =
    (0 until pointerCount).filter { it != except }.map { Touch(getPointerId(it), getX(it) / density, getY(it) / density) }

  override fun onTouchEvent(event: MotionEvent): Boolean {
    val time = event.eventTime
    when (event.actionMasked) {
      MotionEvent.ACTION_DOWN -> {
        stopFling()
        val tool = event.getToolType(0)
        if (tool == MotionEvent.TOOL_TYPE_MOUSE && event.buttonState and MotionEvent.BUTTON_SECONDARY != 0) {
          showPointerMenu(event.x, event.y)
          return true
        }
        tracker.began(
          event.touches()[0], time,
          precise = tool == MotionEvent.TOOL_TYPE_MOUSE || tool == MotionEvent.TOOL_TYPE_STYLUS,
          handle = handleNear(event.x, event.y),
          pans = screen?.let { viewport.pansSideways(it, width, renderer.cellWidth) } == true
        )
        postDelayed(hold, LONG_PRESS_MS)
      }
      MotionEvent.ACTION_POINTER_DOWN -> tracker.joined(event.touches())
      MotionEvent.ACTION_MOVE -> tracker.moved(event.touches(), time)
      MotionEvent.ACTION_POINTER_UP, MotionEvent.ACTION_UP ->
        tracker.ended(Touch(event.getPointerId(event.actionIndex), event.getX(event.actionIndex) / density, event.getY(event.actionIndex) / density), time)
      MotionEvent.ACTION_CANCEL -> tracker.cancelled()
    }
    if (!tracker.canHold) removeCallbacks(hold)
    // What is a drag to the terminal is not one to what lies around it.
    if (event.actionMasked == MotionEvent.ACTION_MOVE && tracker.drags) parent?.requestDisallowInterceptTouchEvent(true)
    return true
  }

  override fun onGenericMotionEvent(event: MotionEvent): Boolean {
    if (event.actionMasked != MotionEvent.ACTION_SCROLL || !event.isFromSource(InputDevice.SOURCE_CLASS_POINTER)) return super.onGenericMotionEvent(event)
    // One notch is three rows, as on a desktop.
    scroll(event.getAxisValue(MotionEvent.AXIS_VSCROLL) * 3 * renderer.cellHeight)
    return true
  }

  override fun dispatchHoverEvent(event: MotionEvent) = accessibility.dispatchHoverEvent(event) || super.dispatchHoverEvent(event)

  override fun onDetachedFromWindow() {
    super.onDetachedFromWindow()
    stopFling()
    removeCallbacks(hold)
    tracker.cancelled()
    select(null)
  }

  /** The view is gone for good. */
  fun dispose() = background.cancel()

  // Input

  fun showKeyboard() {
    requestFocus()
    keyboard.showSoftInput(this, 0)
  }

  fun hideKeyboard() {
    keyboard.hideSoftInputFromWindow(windowToken, 0)
    clearFocus()
  }

  /** Sends [text] after everything typed before it, also what the keyboard was still composing. */
  fun press(text: String) {
    val composing = BaseInputConnection.getComposingSpanStart(field) >= 0
    send(sink.finish(field.toString()) + text, written = true)
    clearField()
    // A keyboard that was composing would go on with text that is gone.
    if (composing) keyboard.restartInput(this)
  }

  /** Text that came in one piece, such as from the clipboard. What of it may be sent is not decided here. */
  private fun paste(text: String) {
    endComposition()
    emitPaste(mapOf("text" to text))
  }

  /**
   * Committed text that has line breaks. A bare break is the Enter key. So is one break after the word
   * the keyboard was composing, which it may have corrected while committing it (see [corrects]). Anything else is
   * pasted, as it may come from the clipboard and must not run by itself, after what was composing.
   */
  internal fun commitLines(text: String) {
    val start = BaseInputConnection.getComposingSpanStart(field)
    val end = BaseInputConnection.getComposingSpanEnd(field)
    val composing = if (start < 0) "" else field.substring(start, end)
    val head = when {
      text.endsWith("\r\n") -> text.dropLast(2)
      text.endsWith('\n') || text.endsWith('\r') -> text.dropLast(1)
      else -> null
    }
    if (head != null) {
      val word = corrects(composing, head)
      if (word) {
        BaseInputConnection.removeComposingSpans(field)
        field.replace(start, end, head)
      }
      if (word || head.isEmpty()) return press(ENTER)
    }
    // What was composing is the user's, so it is sent and stays on the line, before the paste.
    paste(text)
  }

  /** The keyboard changed [field]. */
  internal fun fieldEdited() {
    val composing = BaseInputConnection.getComposingSpanStart(field)
    send(sink.update(field.toString(), openFrom(composing)))
    if (composing < 0 && sink.pending.isEmpty() && field.length > MAX_CONTEXT) clearField() else reportField()
    invalidate()
  }

  private fun openFrom(composing: Int): Int {
    val language = keyboardLanguage()
    return when {
      composing >= 0 -> openWhileComposing(field, composing, language, deviceLanguages())
      language?.startsWith("ko") == true -> settledWithoutComposing(field)
      else -> field.length
    }
  }

  private fun clearField() {
    accent = 0
    BaseInputConnection.removeComposingSpans(field)
    field.clear()
    Selection.setSelection(field, 0)
    sink.reset()
    reportField()
    invalidate()
  }

  private fun reportField() = keyboard.updateSelection(
    this,
    Selection.getSelectionStart(field),
    Selection.getSelectionEnd(field),
    BaseInputConnection.getComposingSpanStart(field),
    BaseInputConnection.getComposingSpanEnd(field)
  )

  private fun send(text: String, written: Boolean = false) {
    if (text.isEmpty()) return
    // Whoever types wants to see where.
    viewport.follow()
    select(null)
    emitInput(mapOf("data" to text, "timeStamp" to now(), "written" to written))
  }

  override fun onCheckIsTextEditor() = true

  override fun onCreateInputConnection(info: EditorInfo): InputConnection {
    // A keyboard that suggests words also holds them back and corrects them, which a terminal cannot use.
    info.inputType = InputType.TYPE_CLASS_TEXT or InputType.TYPE_TEXT_FLAG_NO_SUGGESTIONS
    info.imeOptions = EditorInfo.IME_ACTION_NONE or EditorInfo.IME_FLAG_NO_ENTER_ACTION or
      EditorInfo.IME_FLAG_NO_FULLSCREEN or EditorInfo.IME_FLAG_NO_EXTRACT_UI
    // What is typed into a terminal includes secrets.
    if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.O) {
      info.imeOptions = info.imeOptions or EditorInfo.IME_FLAG_NO_PERSONALIZED_LEARNING
    }
    info.initialSelStart = Selection.getSelectionStart(field)
    info.initialSelEnd = Selection.getSelectionEnd(field)
    if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.R) info.setInitialSurroundingText(field)
    if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.N_MR1) info.contentMimeTypes = IMAGE_TYPES
    return TerminalInputConnection(this)
  }

  /** Pastes what the clipboard holds. False if that is neither a text nor a picture. */
  fun pasteClipboard(): Boolean {
    val clipboard = context.getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
    val item = clipboard.primaryClip?.takeIf { it.itemCount > 0 }?.getItemAt(0) ?: return false
    val uri = item.uri
    val type = if (uri != null) try { context.contentResolver.getType(uri) } catch (_: SecurityException) { null } else null
    if (uri != null && type in IMAGE_TYPES) {
      pasteImage(uri)
      return true
    }
    val text = item.coerceToText(context)
    if (text.isNullOrEmpty()) return false
    paste(text.toString())
    return true
  }

  /** [done] runs once the picture has been copied or could not be. */
  internal fun pasteImage(uri: Uri, done: () -> Unit = {}) {
    // What was typed before goes first, as with any paste.
    endComposition()
    background.launch {
      // Finished even if the view goes away meanwhile: nobody else could return the permission or delete the copy.
      val kept = withContext(NonCancellable) { withContext(Dispatchers.IO) { PastedImages.keep(context, uri) } }
      done()
      if (!isActive) kept?.let { PastedImages.discard(it.token) }
      else emitPasteImage(if (kept == null) emptyMap() else mapOf("token" to kept.token, "mimeType" to kept.mimeType, "size" to kept.size.toDouble()))
    }
  }

  // On-screen keyboards send some keys this way too, not only hardware ones.
  override fun onKeyDown(keyCode: Int, event: KeyEvent): Boolean {
    if (event.isMetaPressed) return super.onKeyDown(keyCode, event)
    val ctrl = event.isCtrlPressed
    val alt = event.isAltPressed
    if (keyCode == KeyEvent.KEYCODE_DEL) {
      when {
        accent != 0 -> accent = 0
        ctrl || alt -> press(BACKSPACE)
        else -> deleteBackward()
      }
      return true
    }
    val sequence = keySequence(keyCode, event.isShiftPressed, ctrl, alt)
    if (sequence != null) {
      press(sequence)
      return true
    }
    val character = unicodeOf(event, event.metaState)
    // The right Alt key is AltGr where the layout has a character of its own for it.
    val altGr = !ctrl && event.metaState and KeyEvent.META_ALT_RIGHT_ON != 0 && character != 0 &&
      character != unicodeOf(event, event.metaState and KeyEvent.META_ALT_MASK.inv())
    if ((ctrl || alt) && !altGr) return chord(keyCode, event) || super.onKeyDown(keyCode, event)
    if (character == 0) return super.onKeyDown(keyCode, event)
    type(character)
    return true
  }

  /** A key held with Ctrl or with Alt. False if the terminal has nothing to send for it. */
  private fun chord(keyCode: Int, event: KeyEvent): Boolean {
    val ctrl = event.isCtrlPressed
    if (ctrl && event.isAltPressed) return false
    val unicode = unicodeOf(event, event.metaState and (KeyEvent.META_CTRL_MASK or KeyEvent.META_ALT_MASK).inv())
    val char = when {
      unicode in 0x20..0x7E -> unicode.toChar()
      // Letters and digits come from the key, so that they stay Latin on a Korean or Russian layout.
      // What Shift makes of a digit is the layout's to say.
      keyCode in KeyEvent.KEYCODE_A..KeyEvent.KEYCODE_Z -> 'a' + (keyCode - KeyEvent.KEYCODE_A)
      keyCode in KeyEvent.KEYCODE_0..KeyEvent.KEYCODE_9 && !event.isShiftPressed -> '0' + (keyCode - KeyEvent.KEYCODE_0)
      else -> return false
    }
    if (!ctrl) {
      press(metaSequence(if (event.isShiftPressed) char.uppercaseChar() else char))
      return true
    }
    val lower = char.lowercaseChar()
    // Ctrl+V pastes and Ctrl+Shift+C is left for copying, as in the web client.
    if (lower == 'v') {
      pasteClipboard()
      return true
    }
    if (lower == 'c' && event.isShiftPressed) {
      copySelection()
      return true
    }
    press(controlCharacter(lower) ?: return false)
    return true
  }

  /** A character from a key, which a dead key before it may still change. */
  private fun type(character: Int) {
    val held = accent
    val dead = character and KeyCharacterMap.COMBINING_ACCENT != 0
    val code = character and KeyCharacterMap.COMBINING_ACCENT_MASK
    val composed = if (held == 0) 0 else KeyCharacterMap.getDeadChar(held, code)
    accent = 0
    val text = when {
      composed != 0 -> String(Character.toChars(composed))
      dead -> {
        accent = code
        if (held == 0) return
        String(Character.toChars(held))
      }
      held != 0 -> String(Character.toChars(held)) + String(Character.toChars(code))
      else -> String(Character.toChars(code))
    }
    BaseInputConnection.removeComposingSpans(field)
    field.append(text)
    fieldEdited()
  }

  private fun deleteBackward() {
    val end = Selection.getSelectionEnd(field)
    if (end <= 0) {
      press(BACKSPACE)
    } else {
      field.delete(Character.offsetByCodePoints(field, end, -1), end)
      fieldEdited()
    }
  }

  override fun onFocusChanged(gained: Boolean, direction: Int, previous: Rect?) {
    super.onFocusChanged(gained, direction, previous)
    if (!gained) endComposition()
  }

  /**
   * Unconverted text was never meant for the program, so what ends a composition from outside (losing
   * focus, a paste) drops what of it was not sent. Anything else the keyboard holds is sent.
   */
  private fun endComposition() {
    if (holdsUnconverted()) {
      clearField()
      keyboard.restartInput(this)
    } else {
      press("")
    }
  }

  /**
   * Whether the keyboard holds text it has not yet turned into Japanese or Chinese. That was never
   * meant for the program, so losing focus drops what of it was not sent. A Korean syllable, or a word
   * of a keyboard that converts nothing, is what the user typed.
   */
  private fun holdsUnconverted(): Boolean {
    val start = BaseInputConnection.getComposingSpanStart(field)
    val end = BaseInputConnection.getComposingSpanEnd(field)
    return start >= 0 && sink.pending.isNotEmpty() && !isKorean(field.substring(start, end)) &&
      converts(keyboardLanguage(), deviceLanguages())
  }

  /** Milliseconds on the clock of input and drawing times. */
  private fun now() = System.nanoTime() / 1e6
}
