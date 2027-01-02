package com.ferryx.terminal

import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.assertEquals
import org.junit.Assert.assertSame
import org.junit.Assert.assertThrows
import org.junit.Test

/** The cases in fixtures/ also run on the Swift side, and in part against the web client. */
class TerminalFixturesTest {
  private fun fixture(name: String) = javaClass.classLoader!!.getResource(name)!!.readText()

  private fun <T> JSONArray.map(read: JSONArray.(Int) -> T) = List(length()) { read(it) }

  private fun Screen.text() = lines.map { line -> line.runs.joinToString("") { run -> run.spans.joinToString("") { it.text } } }

  @Test
  fun lettersBecomeSyllables() {
    for (case in JSONArray(fixture("hangul.json")).map(JSONArray::getJSONArray)) {
      assertEquals(case.getString(1), composeHangul(case.getString(0)))
      assertEquals(case.getString(1), composeHangul(case.getString(1)))
    }
    // A second vowel that does not combine stands alone.
    assertEquals("가ㅓ", composeHangul("ㄱㅏㅓ"))
  }

  @Test
  fun keyboardEditsBecomeInput() {
    for (case in JSONArray(fixture("input.json")).map(JSONArray::getJSONObject)) {
      val sink = InputSink()
      for ((number, step) in case.getJSONArray("steps").map(JSONArray::getJSONObject).withIndex()) {
        val at = "${case.getString("name")}, step ${number + 1}"
        assertEquals(at, step.getString("send"), sink.update(step.getString("text"), step.getInt("open")))
        assertEquals(at, step.getString("pending"), sink.pending)
      }
    }
  }

  @Test
  fun aKeyboardThatMarksNothingSendsNoUnfinishedLetters() {
    for (case in JSONArray(fixture("uncomposed.json")).map(JSONArray::getJSONObject)) {
      val sink = InputSink()
      val sent = case.getJSONArray("texts").map(JSONArray::getString).joinToString("") { sink.update(it, settledWithoutComposing(it)) }
      assertEquals(case.getString("name"), case.getString("sent"), sent)
      assertEquals(case.getString("name"), case.getString("pending"), sink.pending)
    }
  }

  @Test
  fun aLongTextIsNoCorrectionAndTakesNoTable() {
    assertEquals(false, corrects("a".repeat(100_000), "b".repeat(200_000)))
  }

  @Test
  fun aComposingLatinWordIsNotHeldBack() {
    assertEquals(5, openWhileComposing("ls -l", 3, "en_US"))
    assertEquals(5, openWhileComposing("ls -l", 3, null))
    assertEquals(0, openWhileComposing("nihao", 0, "zh_CN"))
    assertEquals(1, openWhileComposing("a안녕", 1, "ko_KR"))
  }

  @Test
  fun finishingSendsWhatWasHeldBackOnce() {
    val sink = InputSink()
    assertEquals("", sink.update("값", 0))
    assertEquals("값", sink.finish("값"))
    assertEquals("", sink.pending)
    assertEquals("", sink.finish("값"))
    sink.reset()
    assertEquals("값", sink.finish("값"))
  }

  @Test
  fun charactersGetTheCellsTheHostGaveThem() {
    for (case in JSONArray(fixture("cells.json")).map(JSONArray::getJSONObject)) {
      val expected = case.getJSONArray("spans").map(JSONArray::getJSONArray).map { Span(it.getString(0), it.getInt(1), it.getInt(2)) }
      assertEquals(expected, layoutCells(case.getString("text"), case.getInt("cells"), 0))
    }
  }

  @Test
  fun framesUpdateTheScreen() {
    for (case in JSONObject(fixture("frames.json")).getJSONArray("apply").map(JSONArray::getJSONObject)) {
      val name = case.getString("name")
      val screen = case.getJSONArray("frames").map(JSONArray::getJSONObject)
        .fold(null as Screen?) { screen, frame -> Screen.after(screen, decodeFrame(frame.toString())) }!!
      val expected = case.getJSONObject("screen")
      assertEquals(name, expected.getInt("cols") to expected.getInt("rows"), screen.cols to screen.rows)
      assertEquals(name, expected.getJSONArray("cursor").map(JSONArray::getInt), listOf(screen.cursor.column, screen.cursor.row))
      assertEquals(name, expected.getJSONArray("text").map(JSONArray::getString), screen.text())
    }
  }

  @Test
  fun aRunKeepsItsStyleAndPlace() {
    val frame = """{"type":"grid","cols":9,"rows":1,"cursor":{"x":4,"y":0,"visible":true,"blinking":true,"wideTail":false,"visualStyle":"blockHollow"},
      "lines":[{"index":0,"runs":[{"text":"한글","fg":[1,2,3],"bg":null,"attrs":5,"cells":4},{"text":"ok","fg":null,"bg":[255,0,128],"attrs":10,"cells":2}]}]}"""
    val decoded = decodeFrame(frame)
    val (first, second) = decoded.lines.single().second.runs
    assertEquals(Run(listOf(Span("한", 0, 2), Span("글", 2, 2)), 0, 4, 0xFF010203.toInt(), THEME_COLOR, 5), first)
    assertEquals(Run(listOf(Span("ok", 4, 2)), 4, 2, THEME_COLOR, 0xFFFF0080.toInt(), 10), second)
    assertEquals(listOf(true, false, true, false), listOf(first.bold, first.italic, first.underline, first.inverse))
    assertEquals(listOf(false, true, false, true), listOf(second.bold, second.italic, second.underline, second.inverse))
    assertEquals(Cursor(4, 0, visible = true, blinking = true, CursorStyle.BLOCK_HOLLOW), decoded.cursor)
  }

  @Test
  fun rowsADiffLeavesAloneAreNotReplaced() {
    val frames = JSONObject(fixture("recorded.json")).getJSONArray("session").map(JSONArray::getJSONObject)
    var screen = Screen.after(null, decodeFrame(frames[0].toString()))
    for (frame in frames.drop(1)) {
      val next = decodeFrame(frame.toString())
      val changed = next.lines.map { it.first }.toSet()
      val after = Screen.after(screen, next)
      if (next.isDiff) for (row in 0 until after.rows) if (row !in changed) assertSame(screen.lines[row], after.lines[row])
      screen = after
    }
    assertEquals("> 안녕", screen.text().last())
  }

  @Test
  fun otherMessagesAreRefused() {
    for (text in JSONObject(fixture("frames.json")).getJSONArray("refuse").map(JSONArray::getString)) {
      assertThrows(text, InvalidFrameException::class.java) { decodeFrame(text) }
    }
  }
}
