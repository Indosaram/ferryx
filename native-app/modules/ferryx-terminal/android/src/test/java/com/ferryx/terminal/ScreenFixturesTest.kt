package com.ferryx.terminal

import org.json.JSONArray
import org.json.JSONObject
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test

/** What the person does to the screen and reads from it. The Swift side runs the same cases. */
class ScreenFixturesTest {
  private fun fixture(name: String) = javaClass.classLoader!!.getResource(name)!!.readText()
  private fun JSONArray.arrays() = List(length()) { getJSONArray(it) }
  private fun JSONArray.objects() = List(length()) { getJSONObject(it) }
  private fun JSONArray.cell() = Cell(getInt(0), getInt(1))
  private fun JSONArray.touch(id: Int = 0) = Touch(id, getDouble(0).toFloat(), getDouble(1).toFloat())
  private fun JSONArray.text(index: Int) = if (isNull(index)) null else getString(index)

  private class Recorder : TouchActions {
    val done = mutableListOf<List<Any>>()
    private fun note(name: String, vararg values: Any) { done += listOf(name, *values) }
    override fun tapped(x: Float, y: Float) = note("tapped", x, y)
    override fun dragStarted() = note("dragStarted")
    override fun scrolled(distance: Float) { if (distance != 0f) note("scrolled", distance) }
    override fun flung(velocity: Float) = note("flung", velocity)
    override fun panned(distance: Float) = note("panned", distance)
    override fun swiped(forward: Boolean) = note("swiped", if (forward) 1f else 0f)
    override fun scaled(factor: Float) = note("scaled", factor)
    override fun scaleEnded() = note("scaleEnded")
    override fun wordHeld(x: Float, y: Float) = note("wordHeld", x, y)
    override fun selectionStarted(x: Float, y: Float) = note("selectionStarted", x, y)
    override fun selectionMoved(x: Float, y: Float) = note("selectionMoved", x, y)
    override fun handleMoved(handle: Handle, x: Float, y: Float) = note("handleMoved", handle.name.lowercase(), x, y)
    override fun selectionEnded() = note("selectionEnded")
  }

  @Test
  fun touchesMeanWhatTheyShould() {
    for (case in JSONArray(fixture("touches.json")).objects()) {
      val recorder = Recorder()
      val tracker = TouchTracker(recorder)
      for (step in case.getJSONArray("steps").arrays()) {
        when (step.getString(0)) {
          "down" -> tracker.began(
            Touch(0, step.getDouble(1).toFloat(), step.getDouble(2).toFloat()), step.getLong(3),
            precise = case.optBoolean("precise"), pans = case.optBoolean("pans"),
            handle = if (case.has("handle")) Handle.valueOf(case.getString("handle").uppercase()) else null
          )
          "join" -> tracker.joined(List(2) { step.getJSONArray(it + 1).touch(it) })
          "hold" -> tracker.held()
          "move" -> tracker.moved(List(step.length() - 2) { step.getJSONArray(it + 2).touch(it) }, step.getLong(1))
          "up" -> tracker.ended(Touch(0, step.getDouble(1).toFloat(), step.getDouble(2).toFloat()), step.getLong(3))
          else -> tracker.cancelled()
        }
      }
      val name = case.getString("name")
      val expected = case.getJSONArray("actions").arrays()
      assertEquals(name, expected.map { it.getString(0) }, recorder.done.map { it[0] })
      for ((want, got) in expected.zip(recorder.done)) {
        for (index in 1 until want.length()) {
          if (got[index] is Float) assertEquals(name, want.getDouble(index), (got[index] as Float).toDouble(), 0.01) else assertEquals(name, want.get(index), got[index])
        }
      }
    }
  }

  private val case by lazy { JSONObject(fixture("text.json")) }
  private val screen by lazy { Screen.after(null, decodeFrame(case.getJSONObject("frame").toString())) }

  @Test
  fun aCellIsAPlaceInTheLineOfTheProgram() {
    for (example in case.getJSONArray("offsets").arrays()) {
      val cell = example.cell()
      assertEquals("$cell", if (example.isNull(2)) null else example.getInt(2), LogicalLine(screen, cell.row).offsetOf(cell))
    }
  }

  @Test
  fun aLongPressFindsTheWord() {
    for (example in case.getJSONArray("words").arrays()) {
      val cell = example.cell()
      assertEquals("$cell", example.text(2), screen.wordAt(cell)?.let(screen::textIn))
    }
  }

  @Test
  fun copiedTextReadsAsTheProgramWroteIt() {
    for (example in case.getJSONArray("ranges").arrays()) {
      assertEquals(example.getString(2), screen.textIn(CellRange(example.getJSONArray(0).cell(), example.getJSONArray(1).cell())))
    }
  }

  @Test
  fun findingIgnoresTheCase() {
    for (example in case.getJSONArray("finds").arrays()) {
      assertEquals(example.getString(0), example.getJSONArray(1).arrays().map { List(3) { index -> it.getInt(index) } }, screen.find(example.getString(0)).map { listOf(it.row, it.first, it.last) })
    }
  }

  @Test
  fun aFrameSaysWhatProgramAndHostCanDo() {
    assertEquals(listOf(true, true), listOf(screen.bracketedPaste, screen.search))
    val diff = """{"type":"gridDiff","cols":10,"rows":7,"cursor":{"x":0,"y":0,"visible":true,"blinking":false,"wideTail":false,"visualStyle":"block"},"lines":[]}"""
    val later = Screen.after(screen, decodeFrame(diff))
    assertEquals(listOf(true, true), listOf(later.bracketedPaste, later.search))
  }

  /** The screens of the daemon's own terminal, and the frames it makes of them. */
  @Test
  fun framesDrawTheCellsOfTheHost() {
    for (example in JSONArray(fixture("golden.json")).objects()) {
      val name = example.getString("name")
      val last = example.getJSONArray("frames").objects().fold(null as Screen?) { screen, frame -> Screen.after(screen, decodeFrame(frame.toString())) }!!
      assertEquals(name, example.getJSONArray("cursor").cell(), Cell(last.cursor.column, last.cursor.row))
      for ((line, row) in last.lines.zip(example.getJSONArray("cells").arrays())) {
        val cells = row.arrays().map { Span(it.getString(1), it.getInt(0), it.getInt(2)) }
        val drawn = line.spans.flatMap(::characters).filter { it.text.isNotBlank() }
        // A letter and its vowel sign take a cell each on the host and are drawn as one character over both.
        val expected = drawn.map { span -> cells.filter { it.column in span.column until span.column + span.cells } }
        assertEquals(name, expected.map { parts -> Span(parts.joinToString("") { it.text }, parts.first().column, parts.sumOf { it.cells }) }, drawn)
        assertEquals(name, cells, expected.flatten())
      }
    }
  }

  /** A stretch of ASCII is one span. */
  private fun characters(span: Span) =
    if (span.text.length == span.cells && span.text.all { it < '\u007F' }) span.text.mapIndexed { index, letter -> Span(letter.toString(), span.column + index, 1) } else listOf(span)

  @Test
  fun scrollingIsSentInWholeRowsAndDoesNotPileUp() {
    val meter = ScrollMeter()
    meter.add(0.6f)
    assertEquals(0, meter.take(0))
    assertNull(meter.waitFor(0))
    meter.add(0.6f)
    assertEquals(-1, meter.take(0))
    meter.add(25f)
    assertEquals(0, meter.take(32))
    assertEquals(1L, meter.waitFor(32))
    assertEquals(-10, meter.take(33))
    assertEquals(-10, meter.take(66))
    assertEquals(-5, meter.take(99))
    meter.add(-500f)
    assertEquals(List(12) { 10 } + 0, (4..16).map { meter.take(it * 33L) })
    meter.add(-5f)
    meter.clear()
    assertEquals(0, meter.take(1_000))
  }

  private fun tall(cursorRow: Int) = Screen.after(null, decodeFrame("""{"type":"grid","cols":10,"rows":30,"cursor":{"x":0,"y":$cursorRow,"visible":true,"blinking":false,"wideTail":false,"visualStyle":"block"},"lines":[]}"""))

  @Test
  fun aViewThatIsTooLowFollowsTheCursorUntilItIsDragged() {
    val viewport = Viewport()
    assertEquals(0f, viewport.top(tall(5), 100, 10))
    assertEquals(160f, viewport.top(tall(25), 100, 10))
    assertEquals("nothing is left for the host", 0f, viewport.dragDown(60f, tall(25), 100, 10))
    assertEquals(100f, viewport.top(tall(29), 100, 10))
    assertEquals("the rest scrolls the host", 50f, viewport.dragDown(150f, tall(25), 100, 10))
    viewport.follow()
    assertEquals(200f, viewport.top(tall(29), 100, 10))
  }

  @Test
  fun aGapBeforeTextIsNoLetter() {
    val cursor = """"cursor":{"x":0,"y":0,"visible":true,"blinking":false,"wideTail":false,"visualStyle":"block"}"""
    val runs = """[{"text":"","fg":null,"bg":null,"attrs":0,"cells":2},{"text":"ab","fg":null,"bg":null,"attrs":0,"cells":2}]"""
    val screen = Screen.after(null, decodeFrame("""{"type":"grid","cols":6,"rows":1,$cursor,"lines":[{"index":0,"runs":$runs}]}"""))
    assertEquals(listOf(null, null, 0, 1), List(4) { screen.lines[0].offsetAt(it) })
    assertEquals(null, screen.wordAt(Cell(0, 0)))
  }

  @Test
  fun aMatchOnManyEqualRowsIsMarkedOnceOnEach() {
    val marks = Marks(matches = List(3) { Match(it, "error", 0, 4) })
    assertEquals(1, marks.matches["error"]?.size)
  }

  @Test
  fun aWideScreenMovesSideways() {
    val viewport = Viewport()
    assertEquals(listOf(true, false), listOf(viewport.pansSideways(tall(0), 60, 10), viewport.pansSideways(tall(0), 100, 10)))
    viewport.dragSideways(-30f, tall(0), 60, 10)
    assertEquals(30f, viewport.left)
    viewport.dragSideways(-30f, tall(0), 60, 10)
    assertEquals(40f, viewport.left)
    viewport.fit(tall(0), 80, 100, 10, 10)
    assertEquals(20f, viewport.left)
  }
}
