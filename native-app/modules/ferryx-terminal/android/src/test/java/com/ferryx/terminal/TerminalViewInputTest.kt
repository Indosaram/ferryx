package com.ferryx.terminal

import android.app.Activity
import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.view.KeyEvent
import android.view.inputmethod.EditorInfo
import android.view.inputmethod.InputConnection
import expo.modules.kotlin.AppContext
import io.mockk.mockk
import kotlinx.coroutines.CoroutineDispatcher
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.async
import kotlinx.coroutines.CoroutineScope
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNotEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Before
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.Robolectric
import org.robolectric.RobolectricTestRunner
import org.robolectric.annotation.Config
import kotlin.coroutines.CoroutineContext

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

  @Before
  fun setUp() {
    val activity = Robolectric.buildActivity(Activity::class.java).setup().get()
    view = TerminalView(activity, mockk<AppContext>(relaxed = true))
    view.emitInput = { events += "input:${it["data"]}" }
    view.emitPaste = { events += "paste:${it["text"]}" }
    view.emitGeometry = {}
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
      if (meta and SHIFT != 0 && character in 'a'.code..'z'.code) character - 32 else character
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
    assertEvents("input:x", "input:\u007F", "paste:a\nb", message = "clipboard over composing text")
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
    view.keyboardApp = { "com.google.android.inputmethod.latin" }
    val info = EditorInfo()
    view.onCreateInputConnection(info)
    assertNotEquals(0, info.imeOptions and EditorInfo.IME_FLAG_NO_PERSONALIZED_LEARNING)
  }

  /** The flag makes Samsung Keyboard write a composed word twice, which only a device shows. */
  @Test
  fun samsungKeyboardIsNotGivenTheNoLearningFlag() {
    view.keyboardApp = { "com.samsung.android.honeyboard" }
    val info = EditorInfo()
    view.onCreateInputConnection(info)
    assertEquals(0, info.imeOptions and EditorInfo.IME_FLAG_NO_PERSONALIZED_LEARNING)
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
}
