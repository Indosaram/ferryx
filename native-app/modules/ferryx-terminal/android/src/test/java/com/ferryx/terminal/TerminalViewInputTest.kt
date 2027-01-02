package com.ferryx.terminal

import android.app.Activity
import android.content.ClipData
import android.content.ClipboardManager
import android.content.ContentProvider
import android.content.ContentValues
import android.content.Context
import android.database.Cursor
import android.net.Uri
import android.os.Looper
import android.os.ParcelFileDescriptor
import android.view.ActionMode
import android.view.KeyEvent
import android.view.MotionEvent
import android.view.View
import android.view.ViewGroup
import android.view.accessibility.AccessibilityNodeInfo
import android.view.inputmethod.EditorInfo
import android.view.inputmethod.InputConnection
import android.view.inputmethod.InputContentInfo
import android.widget.FrameLayout
import android.widget.PopupMenu
import expo.modules.kotlin.AppContext
import io.mockk.every
import io.mockk.mockk
import kotlinx.coroutines.CoroutineDispatcher
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.async
import kotlinx.coroutines.CoroutineScope
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotEquals
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.Robolectric
import org.robolectric.RobolectricTestRunner
import org.robolectric.Shadows.shadowOf
import org.robolectric.annotation.Config
import org.robolectric.shadows.ShadowContentResolver
import java.io.File
import java.time.Duration
import kotlin.coroutines.CoroutineContext

private const val SECOND_DOWN = MotionEvent.ACTION_POINTER_DOWN or (1 shl MotionEvent.ACTION_POINTER_INDEX_SHIFT)
private const val SECOND_UP = MotionEvent.ACTION_POINTER_UP or (1 shl MotionEvent.ACTION_POINTER_INDEX_SHIFT)
private const val CTRL = KeyEvent.META_CTRL_ON or KeyEvent.META_CTRL_LEFT_ON
private const val ALT = KeyEvent.META_ALT_ON or KeyEvent.META_ALT_LEFT_ON
private const val ALT_GR = KeyEvent.META_ALT_ON or KeyEvent.META_ALT_RIGHT_ON
private const val SHIFT = KeyEvent.META_SHIFT_ON or KeyEvent.META_SHIFT_LEFT_ON
private const val ACCENT = android.view.KeyCharacterMap.COMBINING_ACCENT

/** Edit sequences as a keyboard makes them on the real view and input connection, and what JavaScript hears. */
@RunWith(RobolectricTestRunner::class)
@Config(sdk = [34])
class TerminalViewInputTest {
  private lateinit var view: TerminalView
  private lateinit var keyboard: InputConnection
  private val events = mutableListOf<String>()
  private var language: String? = "en_US"

  /** A layout: what each key types alone, and with the right Alt key held. */
  private val plain = mutableMapOf<Int, Int>()
  private val altGr = mutableMapOf<Int, Int>()
  private val shifted = mutableMapOf<Int, Int>()

  @Before
  fun setUp() {
    val activity = Robolectric.buildActivity(Activity::class.java).setup().get()
    view = TerminalView(activity, mockk<AppContext>(relaxed = true))
    view.emitInput = { events += "input:${it["data"]}" }
    view.emitPaste = { events += "paste:${it["text"]}" }
    view.emitGeometry = {}
    view.emitScroll = {}
    view.emitSwipe = {}
    view.keyboardLanguage = { language }
    view.deviceLanguages = { listOf("en-US") }
    for (code in KeyEvent.KEYCODE_A..KeyEvent.KEYCODE_Z) plain[code] = 'a'.code + code - KeyEvent.KEYCODE_A
    for (code in KeyEvent.KEYCODE_0..KeyEvent.KEYCODE_9) plain[code] = '0'.code + code - KeyEvent.KEYCODE_0
    plain[KeyEvent.KEYCODE_SPACE] = ' '.code
    plain[KeyEvent.KEYCODE_PERIOD] = '.'.code
    plain[KeyEvent.KEYCODE_LEFT_BRACKET] = '['.code
    view.unicodeOf = { event, meta ->
      val code = event.keyCode
      val right = meta and KeyEvent.META_ALT_RIGHT_ON != 0
      val character = (if (right) altGr[code] else null) ?: plain[code] ?: 0
      val shiftedCharacter = if (meta and SHIFT != 0) shifted[code] else null
      shiftedCharacter ?: if (meta and SHIFT != 0 && character in 'a'.code..'z'.code) character - 32 else character
    }
    activity.setContentView(view)
    view.requestFocus()
    keyboard = view.onCreateInputConnection(EditorInfo())
    events.clear()
  }

  private fun assertEvents(vararg expected: String, message: String = "") {
    assertEquals(message, expected.toList(), events)
    events.clear()
  }

  private fun key(code: Int, meta: Int = 0) =
    view.onKeyDown(code, KeyEvent(0, 0, KeyEvent.ACTION_DOWN, code, 0, meta))

  private fun composeHan() {
    language = "ko_KR"
    for (text in listOf("ㅎ", "하", "한")) keyboard.setComposingText(text, 1)
  }

  @Test
  fun composeThenEnter() {
    composeHan()
    key(KeyEvent.KEYCODE_ENTER)
    assertEvents("input:한\r")
  }

  @Test
  fun controlAndAltChords() {
    val chords = listOf(
      Triple(KeyEvent.KEYCODE_C, CTRL, "\u0003"), Triple(KeyEvent.KEYCODE_D, CTRL, "\u0004"),
      Triple(KeyEvent.KEYCODE_A, CTRL or SHIFT, "\u0001"), Triple(KeyEvent.KEYCODE_SPACE, CTRL, "\u0000"),
      Triple(KeyEvent.KEYCODE_LEFT_BRACKET, CTRL, "\u001B"), Triple(KeyEvent.KEYCODE_B, ALT, "\u001Bb"),
      Triple(KeyEvent.KEYCODE_B, ALT or SHIFT, "\u001BB"), Triple(KeyEvent.KEYCODE_PERIOD, ALT, "\u001B."),
      Triple(KeyEvent.KEYCODE_DPAD_LEFT, CTRL, "\u001B[1;5D"), Triple(KeyEvent.KEYCODE_DPAD_UP, ALT, "\u001B[1;3A"),
      Triple(KeyEvent.KEYCODE_DPAD_RIGHT, CTRL or ALT, "\u001B[1;7C"), Triple(KeyEvent.KEYCODE_DPAD_LEFT, SHIFT, "\u001B[D"),
      Triple(KeyEvent.KEYCODE_DPAD_UP, CTRL or SHIFT, "\u001B[1;5A"), Triple(KeyEvent.KEYCODE_MOVE_END, SHIFT, "\u001B[F"),
      Triple(KeyEvent.KEYCODE_TAB, CTRL, "\t"), Triple(KeyEvent.KEYCODE_ENTER, CTRL, "\r"),
      Triple(KeyEvent.KEYCODE_DEL, CTRL, "\u007F")
    )
    for ((code, meta, bytes) in chords) {
      key(code, meta)
      assertEvents("input:$bytes", message = "${KeyEvent.keyCodeToString(code)} $meta")
    }
    key(KeyEvent.KEYCODE_C, CTRL or SHIFT)
    key(KeyEvent.KEYCODE_C, CTRL or ALT)
    assertEvents()
  }

  @Test
  fun aChordComesAfterTheHeldSyllable() {
    composeHan()
    key(KeyEvent.KEYCODE_C, CTRL)
    assertEvents("input:한\u0003")
  }

  @Test
  fun controlVPastesAfterTheHeldSyllable() {
    val clipboard = view.context.getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
    clipboard.setPrimaryClip(ClipData.newPlainText("", "a\nb"))
    composeHan()
    key(KeyEvent.KEYCODE_V, CTRL)
    assertEvents("input:한", "paste:a\nb")
  }

  @Test
  fun altGrTypesTheCharacterOfTheLayout() {
    altGr[KeyEvent.KEYCODE_Q] = '@'.code
    key(KeyEvent.KEYCODE_Q, ALT_GR)
    assertEvents("input:@")
    // A key the layout gives nothing else with the right Alt key is an Alt chord.
    key(KeyEvent.KEYCODE_B, ALT_GR)
    assertEvents("input:\u001Bb")
  }

  @Test
  fun deadKeysGiveTheirAccentToTheNextLetter() {
    plain[KeyEvent.KEYCODE_APOSTROPHE] = ACCENT or '´'.code
    key(KeyEvent.KEYCODE_APOSTROPHE)
    assertEvents()
    key(KeyEvent.KEYCODE_SHIFT_LEFT, SHIFT)
    key(KeyEvent.KEYCODE_E)
    assertEvents("input:é")
    key(KeyEvent.KEYCODE_APOSTROPHE)
    key(KeyEvent.KEYCODE_Q)
    assertEvents("input:´q")
    key(KeyEvent.KEYCODE_APOSTROPHE)
    key(KeyEvent.KEYCODE_SPACE)
    assertEvents("input:´")
    key(KeyEvent.KEYCODE_APOSTROPHE)
    key(KeyEvent.KEYCODE_DEL)
    key(KeyEvent.KEYCODE_E)
    assertEvents("input:e")
    key(KeyEvent.KEYCODE_APOSTROPHE)
    view.press("")
    key(KeyEvent.KEYCODE_E)
    assertEvents("input:e")
  }

  @Test
  fun lineBreaksInCommittedTextArePasted() {
    for (text in listOf("a\r\nb", "a\rb", "a\nb")) {
      keyboard.commitText(text, 1)
      assertEvents("paste:$text")
    }
    for (text in listOf("\n", "\r", "\r\n")) {
      keyboard.commitText(text, 1)
      assertEvents("input:\r")
    }
  }

  @Test
  fun aCommitEndingInANewlineIsSentOnce() {
    language = "ko_KR"
    keyboard.setComposingText("한", 1)
    keyboard.commitText("한\n", 1)
    assertEvents("input:한\r", message = "korean")
    language = "en_US"
    keyboard.setComposingText("ls", 1)
    keyboard.commitText("ls\n", 1)
    assertEvents("input:ls", "input:\r", message = "latin")
    keyboard.setComposingText("x", 1)
    keyboard.commitText("a\nb", 1)
    assertEvents("input:x", "paste:a\nb", message = "clipboard over composing text")
  }

  @Test
  fun losingFocusDropsUnconvertedText() {
    for ((name, text) in listOf("ja_JP" to "にほん", "zh_CN" to "ni", "zh_TW" to "ㄋㄧ")) {
      language = name
      view.requestFocus()
      keyboard.setComposingText(text, 1)
      view.clearFocus()
      assertEvents(message = name)
    }
    view.requestFocus()
    composeHan()
    view.clearFocus()
    assertEvents("input:한")
    view.requestFocus()
    language = "en_US"
    keyboard.setComposingText("ls", 1)
    view.clearFocus()
    assertEvents("input:ls")
  }

  @Test
  fun sendingFlushesWhatIsComposedFirst() {
    composeHan()
    view.press("x")
    assertEvents("input:한x")
  }

  @Test
  fun keyboardsThatConvertLatinLetters() {
    for ((name, locales) in listOf("yue_HK" to listOf("en-US"), "" to listOf("zh-Hans-CN"), null to listOf("en-US", "ja-JP"))) {
      language = name
      view.deviceLanguages = { locales }
      keyboard.setComposingText("nei", 1)
      assertEvents(message = "$name $locales")
      view.reset()
    }
    for (name in listOf("", null)) {
      language = name
      view.deviceLanguages = { listOf("ko-KR", "en-US") }
      keyboard.setComposingText("ls", 1)
      assertEvents("input:ls", message = "$name types as it goes")
      view.reset()
    }
  }

  @Test
  fun theKeyboardIsAskedNotToLearnWhatIsTyped() {
    // Samsung Keyboard too, which was once exempt.
    android.provider.Settings.Secure.putString(
      view.context.contentResolver,
      android.provider.Settings.Secure.DEFAULT_INPUT_METHOD,
      "com.samsung.android.honeyboard/.service.HoneyBoardService"
    )
    val info = EditorInfo()
    view.onCreateInputConnection(info)
    assertNotEquals(0, info.imeOptions and EditorInfo.IME_FLAG_NO_PERSONALIZED_LEARNING)
  }

  /** What is left on the program's line after the bytes received so far. */
  private fun line(): String {
    val line = StringBuilder()
    for (event in events) for (char in event.removePrefix("input:")) if (char == '\u007F') line.setLength(line.length - 1) else line.append(char)
    events.clear()
    return line.toString()
  }

  @Test
  fun altShiftedDigitsAreTheOnesOfTheLayout() {
    shifted[KeyEvent.KEYCODE_7] = '/'.code
    key(KeyEvent.KEYCODE_7, ALT or SHIFT)
    assertEvents("input:\u001B/")
  }

  @Test
  fun aCorrectedWordWithItsLineBreakIsSentNotPasted() {
    language = "en_US"
    keyboard.setComposingText("teh", 1)
    keyboard.commitText("the\n", 1)
    assertEvents("input:teh", "input:\u007F\u007Fhe\r")
    keyboard.setComposingText("x", 1)
    keyboard.commitText("rm -rf\n", 1)
    assertEvents("input:x", "paste:rm -rf\n", message = "more than the word")
    keyboard.commitText("ls\n", 1)
    assertEvents("paste:ls\n", message = "nothing composing")
  }

  @Test
  fun losingFocusKeepsWhatALatinKeyboardComposes() {
    language = "fr_FR"
    for (text in listOf("caf", "café")) keyboard.setComposingText(text, 1)
    view.clearFocus()
    assertEquals("café", line())
  }

  @Test
  fun losingFocusNeverTakesSentTextBack() {
    language = "en_US"
    keyboard.setComposingText("ni", 1)
    assertEvents("input:ni")
    language = "ja_JP"
    keyboard.setComposingText("niほん", 1)
    view.clearFocus()
    assertEvents()
  }

  @Test
  fun heldLettersAreSentBeforeAPasteOverComposingText() {
    language = "ko_KR"
    keyboard.commitText("ㅎ", 1)
    keyboard.setComposingText("ㄴ", 1)
    assertEvents()
    keyboard.commitText("a\nb", 1)
    assertEvents("input:ㅎㄴ", "paste:a\nb")
  }

  private fun compose(vararg texts: String) = texts.forEach { keyboard.setComposingText(it, 1) }

  /** What Samsung Keyboard does after a pause when it is asked not to learn (SM-N981N). */
  private fun pause() {
    keyboard.finishComposingText()
    keyboard.finishComposingText()
    keyboard.setComposingRegion(0, 0)
  }

  @Test
  fun aWordIsNotWrittenTwiceWhenTheKeyboardForgetsWhereItWas() {
    language = "ko_KR"
    compose("ㅇ", "이", "아", "안")
    pause()
    compose("안ㄴ", "안ㄴㆍ", "안녀", "안녕", "안녕ㅎ", "안녕히", "안녕하")
    pause()
    compose("안녕핫", "안녕하서", "안녕하세", "안녕하셍", "안녕하세요")
    pause()
    compose("안녕하세요ㄱ", "안녕하세요기", "안녕하세요가")
    key(KeyEvent.KEYCODE_ENTER)
    assertEquals("안녕하세요가\r", line())
  }

  @Test
  fun aFinalConsonantMovesOnAfterAPause() {
    language = "ko_KR"
    compose("ㄷ", "다", "달")
    pause()
    compose("다라")
    key(KeyEvent.KEYCODE_ENTER)
    assertEquals("다라\r", line())
  }

  @Test
  fun backspaceAndCyclingAfterAPauseDoNotRepeatTheWord() {
    language = "ko_KR"
    for ((held, next) in listOf("안녕하" to "안녕ㅎ", "안녕ㅅ" to "안녕ㅎ")) {
      view.reset()
      events.clear()
      compose(held)
      pause()
      compose(next)
      key(KeyEvent.KEYCODE_ENTER)
      assertEquals("$next\r", line())
    }
  }

  @Test
  fun onlyACorrectionOfTheWordRunsWithItsLineBreak() {
    val cases = org.json.JSONArray(javaClass.classLoader!!.getResource("corrections.json").readText())
    for (i in 0 until cases.length()) {
      val case = cases.getJSONObject(i)
      val composing = case.getString("composing")
      val committed = case.getString("committed")
      language = if (composing[0] > '~') "ko_KR" else "en_US"
      view.reset()
      events.clear()
      compose(composing)
      keyboard.commitText("$committed\n", 1)
      if (case.getBoolean("corrects")) {
        assertEquals("$composing to $committed", "$committed\r", line())
      } else {
        assertEquals("$composing to $committed", "paste:$committed\n", events.last())
        events.removeAt(events.lastIndex)
        assertEquals("$composing is kept", composing, line())
      }
    }
  }

  @Test
  fun anAsciiDeadKeyIsHeldUntilItIsResolved() {
    language = "en_US"
    for (dead in listOf("`", "^", "~", "\"", "'")) {
      view.reset()
      events.clear()
      compose(dead)
      assertEvents(message = dead)
      keyboard.commitText("à", 1)
      assertEvents("input:à", message = dead)
    }
  }

  @Test
  fun aPasteDropsUnconvertedText() {
    for ((name, text) in listOf("ja_JP" to "ni", "zh_CN" to "hao")) {
      language = name
      view.reset()
      events.clear()
      compose(text)
      keyboard.commitText("a\nb", 1)
      assertEvents("paste:a\nb", message = name)
    }
  }

  @Test
  fun aWordThatIsDoneIsLeftAlone() {
    language = "ko_KR"
    val between = listOf<Pair<String, () -> Unit>>(
      "space" to { keyboard.commitText(" ", 1) },
      "Enter" to { key(KeyEvent.KEYCODE_ENTER) },
      "cursor move" to { keyboard.setSelection(0, 0); keyboard.setSelection(view.field.length, view.field.length) }
    )
    for ((name, done) in between) {
      view.reset()
      events.clear()
      compose("안")
      keyboard.finishComposingText()
      done()
      keyboard.setComposingRegion(0, 0)
      compose("안")
      key(KeyEvent.KEYCODE_ENTER)
      assertEquals(name, "안안", line().filter { it == '안' })
    }
    // Text that does not go on with the word is new text, also a single letter of the same consonant.
    for ((next, result) in listOf("나" to "안나\r", "ㅇ" to "안ㅇ\r", "a" to "안a\r")) {
      view.reset()
      events.clear()
      compose("안")
      pause()
      compose(next)
      key(KeyEvent.KEYCODE_ENTER)
      assertEquals(result, line())
    }
  }

  @Test
  fun aResetDuringAFrameKeepsItOffTheScreen() {
    // Holds the decoding back until the reset has happened.
    val waiting = ArrayDeque<Runnable>()
    view.decoding = object : CoroutineDispatcher() {
      override fun dispatch(context: CoroutineContext, block: Runnable) {
        waiting.add(block)
      }
    }
    val frame = """{"type":"grid","cols":4,"rows":1,"cursor":{"x":0,"y":0,"visible":true,"blinking":false,"wideTail":false,"visualStyle":"block"},
      "lines":[{"index":0,"runs":[{"text":"ab","fg":null,"bg":null,"attrs":0,"cells":2}]}]}"""
    val drawn = CoroutineScope(Dispatchers.Unconfined).async(start = CoroutineStart.UNDISPATCHED) { view.applyFrame(frame) }
    view.reset()
    while (waiting.isNotEmpty()) waiting.removeFirst().run()
    assertTrue(drawn.isCompleted)
    @OptIn(kotlinx.coroutines.ExperimentalCoroutinesApi::class)
    assertNull(drawn.getCompleted())
    assertNull(view.screen)
  }

  private fun show(width: Int = 1000) {
    view.layout(0, 0, width, 1000)
    view.decoding = Dispatchers.Unconfined
    val frame = """{"type":"grid","cols":12,"rows":2,"cursor":{"x":0,"y":0,"visible":true,"blinking":false,"wideTail":false,"visualStyle":"block"},"bracketedPaste":true,
      "lines":[{"index":0,"runs":[{"text":"see a.b/c","fg":null,"bg":null,"attrs":0,"cells":9}]}]}"""
    CoroutineScope(Dispatchers.Unconfined).async(start = CoroutineStart.UNDISPATCHED) { view.applyFrame(frame) }
    assertNotNull(view.screen)
  }

  /** Fingers next to each other, at these distances from the left. */
  private fun fingers(action: Int, at: Long, vararg x: Float) {
    val properties = Array(x.size) { MotionEvent.PointerProperties().apply { id = it } }
    val places = Array(x.size) { index -> MotionEvent.PointerCoords().apply { this.x = x[index]; y = 200f } }
    val event = MotionEvent.obtain(0, at, action, x.size, properties, places, 0, 0, 1f, 1f, 0, 0, 0, 0)
    view.dispatchTouchEvent(event)
    event.recycle()
  }

  private fun touch(action: Int, x: Float, y: Float, at: Long) {
    val event = MotionEvent.obtain(0, at, action, x, y, 0)
    view.dispatchTouchEvent(event)
    event.recycle()
  }

  @Test
  fun aTapTellsTheLineAndThePlaceInIt() {
    view.emitModes = { events += "modes:${it["bracketedPaste"]},${it["search"]}" }
    view.emitTap = { events += "tap:${it["text"]}@${it["offset"]}" }
    show()
    val cell = view.boundsOf(0)
    touch(MotionEvent.ACTION_DOWN, 0f, cell.exactCenterY(), 0)
    touch(MotionEvent.ACTION_UP, 0f, cell.exactCenterY(), 20)
    assertEvents("modes:true,false", "tap:see a.b/c@0")
  }

  @Test
  fun aScreenReaderReadsRowsAndActivatesThem() {
    view.emitTap = { events += "tap:${it["text"]}" }
    show()
    val rows = view.accessibilityNodeProvider
    assertEquals("see a.b/c", rows.createAccessibilityNodeInfo(0)?.text?.toString())
    rows.performAction(0, AccessibilityNodeInfo.ACTION_CLICK, null)
    assertEvents("tap:see a.b/c")
  }

  @Test
  fun theCursorIsFollowedAgainOnceAllOfTheScreenWasSeen() {
    show()
    val low = view.boundsOf(1).top
    view.layout(0, 0, 1000, low)
    val before = view.boundsOf(1)
    touch(MotionEvent.ACTION_DOWN, 500f, low - 1f, 0)
    touch(MotionEvent.ACTION_MOVE, 500f, low - 12f, 50)
    touch(MotionEvent.ACTION_UP, 500f, low - 12f, 400)
    assertNotEquals(before, view.boundsOf(1))
    view.layout(0, 0, 1000, 1000)
    view.layout(0, 0, 1000, low)
    assertEquals(before, view.boundsOf(1))
  }

  @Test
  fun aTextSizeThatArrivesDuringAPinchDoesNotUndoIt() {
    view.emitFontSize = { events += "size:${it["size"]},${it["done"]}" }
    view.setFontSize(14f)
    show()
    fingers(MotionEvent.ACTION_DOWN, 0, 400f)
    fingers(SECOND_DOWN, 1, 400f, 600f)
    fingers(MotionEvent.ACTION_MOVE, 2, 300f, 700f)
    fingers(MotionEvent.ACTION_MOVE, 3, 250f, 750f)
    view.setFontSize(14f)
    fingers(SECOND_UP, 4, 250f, 750f)
    val (before, after) = events.takeLast(2)
    assertTrue("$events", before.endsWith("false") && after.endsWith("true"))
    assertEquals(before.substringBefore(","), after.substringBefore(","))
  }

  @Test
  fun anotherSessionStartsAtItsFirstColumn() {
    // A letter is one pixel wide here.
    show(6)
    touch(MotionEvent.ACTION_DOWN, 100f, 500f, 0)
    touch(MotionEvent.ACTION_MOVE, 60f, 500f, 50)
    touch(MotionEvent.ACTION_UP, 60f, 500f, 400)
    assertNotEquals(0, view.cellAt(0f, 0f)?.column)
    view.reset()
    show(6)
    assertEquals(0, view.cellAt(0f, 0f)?.column)
  }

  @Test
  fun controlShiftCCopiesTheSelection() {
    show()
    val clipboard = view.context.getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
    clipboard.setPrimaryClip(ClipData.newPlainText("", "before"))
    key(KeyEvent.KEYCODE_C, CTRL or SHIFT)
    assertEquals("before", clipboard.primaryClip?.getItemAt(0)?.text?.toString())
    val row = view.boundsOf(0)
    touch(MotionEvent.ACTION_DOWN, 1f, row.exactCenterY(), 0)
    shadowOf(Looper.getMainLooper()).idleFor(Duration.ofMillis(LONG_PRESS_MS + 10))
    touch(MotionEvent.ACTION_UP, 1f, row.exactCenterY(), LONG_PRESS_MS + 20)
    key(KeyEvent.KEYCODE_C, CTRL or SHIFT)
    assertEquals("see", clipboard.primaryClip?.getItemAt(0)?.text?.toString())
    assertEvents()
  }

  @Test
  fun replacingAnEmojiSharingAHighSurrogateSendsTheWholeReplacement() {
    val sink = InputSink()
    assertEquals("\uD83D\uDE00", sink.update("\uD83D\uDE00", 2))
    assertEquals("\u007F\uD83D\uDE01", sink.update("\uD83D\uDE01", 2))
  }

  @Test
  fun chordsUseTheActiveLatinLayoutAndFallBackForNonAscii() {
    // AZERTY: physical Z is W, physical Q is A, physical 2 is é.
    plain[KeyEvent.KEYCODE_Z] = 'w'.code
    plain[KeyEvent.KEYCODE_Q] = 'a'.code
    plain[KeyEvent.KEYCODE_2] = 'é'.code
    key(KeyEvent.KEYCODE_Z, CTRL)
    key(KeyEvent.KEYCODE_Q, ALT)
    key(KeyEvent.KEYCODE_2, CTRL)
    assertEvents("input:\u0017", "input:\u001Ba", "input:\u0000")
  }

  @Test
  fun backspaceAtOffsetZeroOfNonEmptyFieldSendsDeleteToProgram() {
    keyboard.commitText("abc", 1)
    assertEvents("input:abc")
    keyboard.setSelection(0, 0)
    keyboard.deleteSurroundingText(1, 0)
    assertEvents("input:\u007F")
    keyboard.commitText("abc", 1)
    assertEvents("input:abc")
    keyboard.setSelection(0, 0)
    keyboard.deleteSurroundingTextInCodePoints(1, 0)
    assertEvents("input:\u007F")
  }

  @Test
  fun restrictedContentUrisDoNotCrashPasteOrCommitContent() {
    val authority = "restricted.terminal.test"
    ShadowContentResolver.registerProviderInternal(authority, object : ContentProvider() {
      override fun onCreate() = true
      override fun getType(uri: Uri): String = throw SecurityException("denied")
      override fun query(uri: Uri, p: Array<out String>?, s: String?, a: Array<out String>?, o: String?): Cursor? = null
      override fun insert(uri: Uri, v: ContentValues?): Uri? = null
      override fun delete(uri: Uri, s: String?, a: Array<out String>?) = 0
      override fun update(uri: Uri, v: ContentValues?, s: String?, a: Array<out String>?) = 0
    })
    val uri = Uri.parse("content://$authority/image.png")
    val clipboard = view.context.getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
    clipboard.setPrimaryClip(ClipData.newRawUri("", uri))
    view.pasteClipboard()
    assertEvents("paste:$uri")

    val content = mockk<InputContentInfo>(relaxed = true)
    every { content.requestPermission() } throws SecurityException("denied")
    assertFalse(keyboard.commitContent(content, InputConnection.INPUT_CONTENT_GRANT_READ_URI_PERMISSION, null))
  }

  @Test
  fun selectAllDoesNotOpenMenuAfterReset() {
    var started = 0
    var lastCallback: ActionMode.Callback? = null
    var lastMode: ActionMode? = null
    var lastMenu: android.view.Menu? = null
    val host = object : FrameLayout(view.context) {
      override fun startActionModeForChild(originalView: View, callback: ActionMode.Callback, type: Int): ActionMode {
        started++
        lastCallback = callback
        val mode = mockk<ActionMode>(relaxed = true)
        val menu = PopupMenu(context, this).menu
        callback.onCreateActionMode(mode, menu)
        lastMode = mode
        lastMenu = menu
        return mode
      }
    }
    (view.parent as ViewGroup).removeView(view)
    host.addView(view)
    (view.context as Activity).setContentView(host)
    show()
    val row = view.boundsOf(0)
    touch(MotionEvent.ACTION_DOWN, 1f, row.exactCenterY(), 0)
    shadowOf(Looper.getMainLooper()).idleFor(Duration.ofMillis(LONG_PRESS_MS + 10))
    touch(MotionEvent.ACTION_UP, 1f, row.exactCenterY(), LONG_PRESS_MS + 20)
    assertEquals(1, started)
    val selectAllTitle = view.context.getText(android.R.string.selectAll)
    val selectAll = (0 until lastMenu!!.size()).map { lastMenu!!.getItem(it) }.first { it.title == selectAllTitle }
    lastCallback!!.onActionItemClicked(lastMode, selectAll)
    view.reset()
    shadowOf(Looper.getMainLooper()).idle()
    assertEquals(1, started)
  }

  @Test
  fun asciiWithEmojiPresentationIsNotSplitAsAscii() {
    view.decoding = Dispatchers.Unconfined
    val frame = """{"type":"grid","cols":4,"rows":1,"cursor":{"x":0,"y":0,"visible":true,"blinking":false,"wideTail":false,"visualStyle":"block"},
      "lines":[{"index":0,"runs":[{"text":"1\uFE0F","fg":null,"bg":null,"attrs":0,"cells":2}]}]}"""
    CoroutineScope(Dispatchers.Unconfined).async(start = CoroutineStart.UNDISPATCHED) { view.applyFrame(frame) }
    val line = view.screen!!.lines[0]
    assertEquals(0, line.offsetAt(1))
    assertEquals(0..1, line.columnsAt(0))
    assertEquals("1\uFE0F", line.textBetween(1, 1))
  }

  @Test
  fun pastedImagesValidatesRangeAndHandlesEvictedCacheFile() {
    val source = File.createTempFile("paste-test", ".png", view.context.cacheDir).apply { writeBytes(byteArrayOf(1, 2, 3)) }
    val authority = "image.terminal.test"
    ShadowContentResolver.registerProviderInternal(authority, object : ContentProvider() {
      override fun onCreate() = true
      override fun getType(uri: Uri) = "image/png"
      override fun openFile(uri: Uri, mode: String) = ParcelFileDescriptor.open(source, ParcelFileDescriptor.MODE_READ_ONLY)
      override fun query(uri: Uri, p: Array<out String>?, s: String?, a: Array<out String>?, o: String?): Cursor? = null
      override fun insert(uri: Uri, v: ContentValues?): Uri? = null
      override fun delete(uri: Uri, s: String?, a: Array<out String>?) = 0
      override fun update(uri: Uri, v: ContentValues?, s: String?, a: Array<out String>?) = 0
    })
    try {
      val kept = PastedImages.keep(view.context, Uri.parse("content://$authority/pic.png"))!!
      assertThrows(IllegalArgumentException::class.java) { PastedImages.read(kept.token, -1, 1) }
      assertThrows(IllegalArgumentException::class.java) { PastedImages.read(kept.token, 0, -1) }
      assertTrue(File(File(view.context.cacheDir, "terminal-pastes"), kept.token).delete())
      assertThrows(ImageGoneException::class.java) { PastedImages.read(kept.token, 0, 3) }
    } finally {
      PastedImages.clear(view.context)
      source.delete()
    }
  }
}
