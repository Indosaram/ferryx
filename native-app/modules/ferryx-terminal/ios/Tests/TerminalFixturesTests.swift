import XCTest
@testable import FerryxTerminal

/// The cases in fixtures/ also run on the Kotlin side, and in part against the web client.
final class TerminalFixturesTests: XCTestCase {
  private func fixture(_ name: String) throws -> Data {
    let module = URL(fileURLWithPath: #filePath).deletingLastPathComponent().deletingLastPathComponent().deletingLastPathComponent()
    return try Data(contentsOf: module.appendingPathComponent("fixtures/\(name)"))
  }

  private func frames(_ values: [Any]) throws -> [GridFrame] {
    try values.map { try GridFrame(String(decoding: JSONSerialization.data(withJSONObject: $0), as: UTF8.self)) }
  }

  // Swift finds an accented letter equal to the letter and its accent, but the terminal does not.
  private func assertSame(_ actual: String, _ expected: String, _ message: String = "", line: UInt = #line) {
    XCTAssertEqual(Array(actual.unicodeScalars), Array(expected.unicodeScalars), message, line: line)
  }

  func testLettersBecomeSyllables() throws {
    for pair in try JSONDecoder().decode([[String]].self, from: fixture("hangul.json")) {
      assertSame(composeHangul(pair[0]), pair[1])
      assertSame(composeHangul(pair[1]), pair[1])
    }
    // A second vowel that does not combine stands alone.
    assertSame(composeHangul("ㄱㅏㅓ"), "가ㅓ")
  }

  func testKeyboardEditsBecomeInput() throws {
    struct Step: Decodable { let text: String, open: Int, send: String, pending: String }
    struct Case: Decodable { let name: String, steps: [Step] }
    for example in try JSONDecoder().decode([Case].self, from: fixture("input.json")) {
      var sink = InputSink()
      for (number, step) in example.steps.enumerated() {
        let at = "\(example.name), step \(number + 1)"
        assertSame(sink.update(step.text, open: step.open), step.send, at)
        assertSame(sink.pending, step.pending, at)
      }
    }
  }

  func testAKeyboardThatMarksNothingSendsNoUnfinishedLetters() throws {
    struct Case: Decodable { let name: String, texts: [String], sent: String, pending: String }
    for example in try JSONDecoder().decode([Case].self, from: fixture("uncomposed.json")) {
      var sink = InputSink()
      let sent = example.texts.map { sink.update($0, open: settledWithoutComposing($0)) }.joined()
      assertSame(sent, example.sent, example.name)
      assertSame(sink.pending, example.pending, example.name)
    }
  }

  func testAComposingLatinWordIsNotHeldBack() {
    XCTAssertEqual(openWhileComposing("ls -l", marked: 3, language: "en-US"), 5)
    XCTAssertEqual(openWhileComposing("ls -l", marked: 3, language: nil), 5)
    XCTAssertEqual(openWhileComposing("nihao", marked: 0, language: "zh-Hans"), 0)
    XCTAssertEqual(openWhileComposing("a안녕", marked: 1, language: "ko-KR"), 1)
  }

  func testFinishingSendsWhatWasHeldBackOnce() {
    var sink = InputSink()
    XCTAssertEqual(sink.update("값", open: 0), "")
    XCTAssertEqual(sink.finish("값"), "값")
    XCTAssertEqual(sink.pending, "")
    XCTAssertEqual(sink.finish("값"), "")
    sink.reset()
    XCTAssertEqual(sink.finish("값"), "값")
  }

  func testCharactersGetTheCellsTheHostGaveThem() throws {
    for example in try XCTUnwrap(JSONSerialization.jsonObject(with: fixture("cells.json")) as? [[String: Any]]) {
      let text = try XCTUnwrap(example["text"] as? String)
      let expected = try XCTUnwrap(example["spans"] as? [[Any]]).map { span in
        Span(text: try XCTUnwrap(span[0] as? String), column: try XCTUnwrap(span[1] as? Int), cells: try XCTUnwrap(span[2] as? Int))
      }
      XCTAssertEqual(layoutCells(text, cells: example["cells"] as? Int, column: 0), expected)
    }
  }

  func testFramesUpdateTheScreen() throws {
    let file = try XCTUnwrap(JSONSerialization.jsonObject(with: fixture("frames.json")) as? [String: Any])
    for example in try XCTUnwrap(file["apply"] as? [[String: Any]]) {
      let name = try XCTUnwrap(example["name"] as? String)
      let screen = try XCTUnwrap(frames(XCTUnwrap(example["frames"] as? [Any])).reduce(nil as Screen?) { Screen(after: $0, $1) })
      let expected = try XCTUnwrap(example["screen"] as? [String: Any])
      XCTAssertEqual([screen.cols, screen.rows], [expected["cols"] as? Int, expected["rows"] as? Int], name)
      XCTAssertEqual([screen.cursor.column, screen.cursor.row], expected["cursor"] as? [Int], name)
      XCTAssertEqual(screen.text, expected["text"] as? [String], name)
    }
  }

  func testARunKeepsItsStyleAndPlace() throws {
    let frame = try GridFrame("""
      {"type":"grid","cols":9,"rows":1,"cursor":{"x":4,"y":0,"visible":true,"blinking":true,"wideTail":false,"visualStyle":"blockHollow"},
      "lines":[{"index":0,"runs":[{"text":"한글","fg":[1,2,3],"bg":null,"attrs":5,"cells":4},{"text":"ok","fg":null,"bg":[255,0,128],"attrs":10,"cells":2}]}]}
      """)
    let runs = try XCTUnwrap(frame.lines.first).line.runs
    XCTAssertEqual(runs, [
      Run(spans: [Span(text: "한", column: 0, cells: 2), Span(text: "글", column: 2, cells: 2)], column: 0, cells: 4, foreground: RGB(red: 1, green: 2, blue: 3), attributes: 5),
      Run(spans: [Span(text: "ok", column: 4, cells: 2)], column: 4, cells: 2, background: RGB(red: 255, green: 0, blue: 128), attributes: 10)
    ])
    XCTAssertEqual(runs.map { [$0.bold, $0.italic, $0.underline, $0.inverse] }, [[true, false, true, false], [false, true, false, true]])
    XCTAssertEqual(frame.cursor, Cursor(column: 4, row: 0, visible: true, blinking: true, style: .blockHollow))
  }

  func testARecordedSessionEndsOnItsLastScreen() throws {
    let file = try XCTUnwrap(JSONSerialization.jsonObject(with: fixture("recorded.json")) as? [String: Any])
    let screen = try frames(XCTUnwrap(file["session"] as? [Any])).reduce(nil as Screen?) { Screen(after: $0, $1) }
    XCTAssertEqual(screen?.text.last, "> 안녕")
  }

  func testOtherMessagesAreRefused() throws {
    let file = try XCTUnwrap(JSONSerialization.jsonObject(with: fixture("frames.json")) as? [String: Any])
    for text in try XCTUnwrap(file["refuse"] as? [String]) { XCTAssertThrowsError(try GridFrame(text), text) }
  }
}

private extension Screen {
  var text: [String] { lines.map(\.text) }

  func testALongTextIsNoCorrectionAndTakesNoTable() {
    XCTAssertFalse(corrects(String(repeating: "a", count: 20_000), String(repeating: "b", count: 40_000)))
  }
}
