package com.ferryx.terminal

import android.animation.ValueAnimator
import android.content.ClipboardManager
import android.content.Context
import android.graphics.Canvas
import android.graphics.Rect
import android.os.Build
import android.text.Editable
import android.text.InputType
import android.text.Selection
import android.text.SpannableStringBuilder
import android.view.GestureDetector
import android.view.KeyCharacterMap
import android.view.KeyEvent
import android.view.MotionEvent
import android.view.inputmethod.BaseInputConnection
import android.view.inputmethod.EditorInfo
import android.view.inputmethod.InputConnection
import android.view.inputmethod.InputMethodManager
import expo.modules.kotlin.AppContext
import expo.modules.kotlin.viewevent.EventDispatcher
import expo.modules.kotlin.views.ExpoView
import kotlinx.coroutines.CancellableContinuation
import kotlinx.coroutines.CoroutineDispatcher
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.suspendCancellableCoroutine
import kotlinx.coroutines.withContext
import kotlin.coroutines.resume

private const val MAX_COLS = 512
private const val MAX_ROWS = 256
private const val BLINK_MS = 530L

/** Sent text the keyboard may look back at; typing without an Enter must not grow the field forever. */
private const val MAX_CONTEXT = 1000

/** Shows the screen the host sends and turns what a keyboard does into the characters to send back. */
class TerminalView(context: Context, appContext: AppContext) : ExpoView(context, appContext) {
  private val onInput by EventDispatcher()
  private val onPaste by EventDispatcher()
  private val onGeometryChange by EventDispatcher()

  // What the view takes from the system and reports to JavaScript; tests put their own in place.
  internal var emitInput: (Map<String, Any>) -> Unit = { onInput(it) }
  internal var emitPaste: (Map<String, Any>) -> Unit = { onPaste(it) }
  internal var emitGeometry: (Map<String, Any>) -> Unit = { onGeometryChange(it) }
  internal var keyboardLanguage: () -> String? = {
    keyboard.currentInputMethodSubtype?.let { it.languageTag.ifEmpty { it.locale } }
  }
  internal var deviceLanguages: () -> List<String> = {
    val locales = resources.configuration.locales
    List(locales.size()) { locales[it].toLanguageTag() }
  }
  internal var unicodeOf: (KeyEvent, Int) -> Int = { event, meta -> event.getUnicodeChar(meta) }

  private val renderer = ScreenRenderer()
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

  private val gestures = GestureDetector(context, object : GestureDetector.SimpleOnGestureListener() {
    override fun onDown(event: MotionEvent) = true
    override fun onSingleTapUp(event: MotionEvent): Boolean {
      showKeyboard()
      return true
    }
  })

  init {
    setWillNotDraw(false)
    isFocusable = true
    isFocusableInTouchMode = true
  }

  // Screen

  internal fun setTheme(theme: Theme) {
    renderer.theme = theme
    invalidate()
  }

  /** In density-independent pixels, like every size in React Native. */
  fun setFontSize(size: Float) {
    renderer.setTextSize(size * resources.displayMetrics.density)
    reportGeometry()
    invalidate()
  }

  /**
   * Applies a `grid` or `gridDiff` frame. Returns when it was drawn, on the clock of [now], or null
   * if the terminal is out of sight.
   */
  suspend fun applyFrame(text: String): Double? {
    val asked = generation
    val frame = withContext(decoding) { decodeFrame(text) }
    if (asked != generation) return null
    screen = Screen.after(screen, frame)
    restartBlink()
    invalidate()
    return awaitDrawing()
  }

  /** Forgets the screen, for a terminal that now shows another session. */
  fun reset() {
    generation++
    screen = null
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
    reportGeometry()
  }

  private var geometry: Pair<Int, Int>? = null

  private fun reportGeometry() {
    if (width == 0 || height == 0) return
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
    renderer.draw(canvas, height, screen, sink.pending, cursorShown)
    canvas.restore()
  }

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
    send(sink.finish(field.toString()) + text)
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

  private fun send(text: String) {
    if (text.isNotEmpty()) emitInput(mapOf("data" to text, "timeStamp" to now()))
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
    return TerminalInputConnection(this)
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
    val char = when {
      // Letters and digits come from the key, so that they stay Latin on a Korean or Russian layout.
      // What Shift makes of a digit is the layout's to say.
      keyCode in KeyEvent.KEYCODE_A..KeyEvent.KEYCODE_Z -> 'a' + (keyCode - KeyEvent.KEYCODE_A)
      keyCode in KeyEvent.KEYCODE_0..KeyEvent.KEYCODE_9 && !event.isShiftPressed -> '0' + (keyCode - KeyEvent.KEYCODE_0)
      else -> unicodeOf(event, event.metaState and (KeyEvent.META_CTRL_MASK or KeyEvent.META_ALT_MASK).inv())
        .takeIf { it in 0x20..0x7E }?.toChar() ?: return false
    }
    if (!ctrl) {
      press(metaSequence(if (event.isShiftPressed) char.uppercaseChar() else char))
      return true
    }
    // Ctrl+V pastes and Ctrl+Shift+C is left for copying, as in the web client.
    if (char == 'v') {
      val clipboard = context.getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
      clipboard.primaryClip?.getItemAt(0)?.coerceToText(context)?.let { paste(it.toString()) }
      return true
    }
    if (char == 'c' && event.isShiftPressed) return false
    press(controlCharacter(char) ?: return false)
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

  override fun onTouchEvent(event: MotionEvent) = gestures.onTouchEvent(event)

  /** Milliseconds on the clock of input and drawing times. */
  private fun now() = System.nanoTime() / 1e6
}
