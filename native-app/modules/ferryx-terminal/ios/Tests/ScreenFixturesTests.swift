import XCTest
@testable import FerryxTerminal

private final class Recorder: TouchActions {
  var done: [[AnyHashable]] = []
  func tapped(x: CGFloat, y: CGFloat) { done.append(["tapped", Double(x), Double(y)]) }
  func dragStarted() { done.append(["dragStarted"]) }
  func scrolled(_ distance: CGFloat) { if distance != 0 { done.append(["scrolled", Double(distance)]) } }
  func flung(_ velocity: CGFloat) { done.append(["flung", Double(velocity)]) }
  func panned(_ distance: CGFloat) { done.append(["panned", Double(distance)]) }
  func swiped(forward: Bool) { done.append(["swiped", forward ? 1.0 : 0.0]) }
  func scaled(_ factor: CGFloat) { done.append(["scaled", Double(factor)]) }
  func scaleEnded() { done.append(["scaleEnded"]) }
  func wordHeld(x: CGFloat, y: CGFloat) { done.append(["wordHeld", Double(x), Double(y)]) }
  func selectionStarted(x: CGFloat, y: CGFloat) { done.append(["selectionStarted", Double(x), Double(y)]) }
  func selectionMoved(x: CGFloat, y: CGFloat) { done.append(["selectionMoved", Double(x), Double(y)]) }
  func handleMoved(_ handle: Handle, x: CGFloat, y: CGFloat) { done.append(["handleMoved", handle.rawValue, Double(x), Double(y)]) }
  func selectionEnded() { done.append(["selectionEnded"]) }
}

/// What the person does to the screen and reads from it. The Kotlin side runs the same cases.
final class ScreenFixturesTests: XCTestCase {
  private func fixture<T>(_ name: String, as type: T.Type = T.self) throws -> T {
    let module = URL(fileURLWithPath: #filePath).deletingLastPathComponent().deletingLastPathComponent().deletingLastPathComponent()
    return try XCTUnwrap(JSONSerialization.jsonObject(with: Data(contentsOf: module.appendingPathComponent("fixtures/\(name)"))) as? T)
  }

  private func number(_ value: Any) -> Double { (value as! NSNumber).doubleValue }
  private func touch(_ id: Int, _ x: Any, _ y: Any) -> Touch { Touch(id: id, x: number(x), y: number(y)) }
  private func cell(_ values: Any) -> Cell {
    let values = values as! [Any]
    return Cell(row: values[0] as! Int, column: values[1] as! Int)
  }

  private func screen(_ frames: [Any]) throws -> Screen {
    try XCTUnwrap(frames.reduce(nil as Screen?) { try Screen(after: $0, GridFrame(String(decoding: JSONSerialization.data(withJSONObject: $1), as: UTF8.self))) })
  }

  func testTouchesMeanWhatTheyShould() throws {
    for example in try fixture("touches.json", as: [[String: Any]].self) {
      let recorder = Recorder()
      let tracker = TouchTracker(recorder)
      for step in example["steps"] as! [[Any]] {
        switch step[0] as! String {
        case "down":
          tracker.began(
            touch(0, step[1], step[2]), time: number(step[3]), precise: example["precise"] != nil,
            handle: (example["handle"] as? String).flatMap(Handle.init), pans: example["pans"] != nil
          )
        case "join": tracker.joined((step.dropFirst() as ArraySlice<Any>).enumerated().map { let at = $1 as! [Any]; return touch($0, at[0], at[1]) })
        case "hold": tracker.held()
        case "move": tracker.moved((step.dropFirst(2) as ArraySlice<Any>).enumerated().map { let at = $1 as! [Any]; return touch($0, at[0], at[1]) }, time: number(step[1]))
        case "up": tracker.ended(touch(0, step[1], step[2]), time: number(step[3]))
        default: tracker.cancelled()
        }
      }
      let name = example["name"] as! String
      let expected = example["actions"] as! [[Any]]
      XCTAssertEqual(recorder.done.map { $0[0] as! String }, expected.map { $0[0] as! String }, name)
      for (want, got) in zip(expected, recorder.done) {
        XCTAssertEqual(want.count, got.count, name)
        for (want, got) in zip(want, got).dropFirst() {
          if let got = got as? Double { XCTAssertEqual(got, number(want), accuracy: 0.01, name) } else { XCTAssertEqual(got as? String, want as? String, name) }
        }
      }
    }
  }

  func testACellIsAPlaceInTheLineOfTheProgram() throws {
    let file = try fixture("text.json", as: [String: Any].self)
    let screen = try screen([file["frame"]!])
    for example in file["offsets"] as! [[Any]] {
      let cell = cell(example)
      XCTAssertEqual(LogicalLine(screen, row: cell.row).offset(of: cell), example[2] as? Int, "\(cell)")
    }
    for example in file["words"] as! [[Any]] {
      let cell = cell(example)
      XCTAssertEqual(screen.word(at: cell).map { screen.text(in: $0) }, example[2] as? String, "\(cell)")
    }
    for example in file["ranges"] as! [[Any]] {
      XCTAssertEqual(screen.text(in: CellRange(start: cell(example[0]), end: cell(example[1]))), example[2] as? String)
    }
    for example in file["finds"] as! [[Any]] {
      let query = example[0] as! String
      XCTAssertEqual(screen.find(query).map { [$0.row, $0.first, $0.last] }, example[1] as? [[Int]], query)
    }
    XCTAssertEqual([screen.bracketedPaste, screen.search], [true, true])
  }

  /// The screens of the daemon's own terminal, and the frames it makes of them.
  func testFramesDrawTheCellsOfTheHost() throws {
    for example in try fixture("golden.json", as: [[String: Any]].self) {
      let name = example["name"] as! String
      let last = try screen(example["frames"] as! [Any])
      XCTAssertEqual([last.cursor.column, last.cursor.row], example["cursor"] as? [Int], name)
      let expected = (example["cells"] as! [[[Any]]]).map { row in row.map { Span(text: $0[1] as! String, column: $0[0] as! Int, cells: $0[2] as! Int) } }
      let drawn = last.lines.map { line in line.spans.flatMap(characters).filter { !$0.text.allSatisfy(\.isWhitespace) } }
      for (cells, spans) in zip(expected, drawn) {
        // A letter and its vowel sign take a cell each on the host and are drawn as one character over both.
        let parts = spans.map { span in cells.filter { (span.column..<span.column + span.cells).contains($0.column) } }
        XCTAssertEqual(parts.map { $0.flatMap(\.text.unicodeScalars) }, spans.map { Array($0.text.unicodeScalars) }, name)
        XCTAssertEqual(parts.map { $0.reduce(0) { $0 + $1.cells } }, spans.map(\.cells), name)
        XCTAssertEqual(parts.map(\.first?.column), spans.map(\.column), name)
        XCTAssertEqual(parts.flatMap { $0 }, cells, name)
      }
      XCTAssertEqual(drawn.count, expected.count, name)
    }
  }

  /// A stretch of ASCII is one span.
  private func characters(_ span: Span) -> [Span] {
    guard span.text.utf8.count == span.cells, span.text.utf8.allSatisfy({ $0 < 0x7F }) else { return [span] }
    return span.text.enumerated().map { Span(text: String($1), column: span.column + $0, cells: 1) }
  }

  func testScrollingIsSentInWholeRowsAndDoesNotPileUp() {
    var meter = ScrollMeter()
    meter.add(0.6)
    XCTAssertEqual(meter.take(0), 0)
    XCTAssertNil(meter.waitFor(0))
    meter.add(0.6)
    XCTAssertEqual(meter.take(0), -1)
    meter.add(25)
    XCTAssertEqual(meter.take(32), 0)
    XCTAssertEqual(meter.waitFor(32), 1)
    XCTAssertEqual([33, 66, 99].map { meter.take($0) }, [-10, -10, -5])
    meter.add(-500)
    XCTAssertEqual((4...16).map { meter.take(Double($0) * 33) }, Array(repeating: 10, count: 12) + [0])
    meter.add(-5)
    meter.clear()
    XCTAssertEqual(meter.take(1_000), 0)
  }

  private func tall(_ cursorRow: Int) throws -> Screen {
    try screen([["type": "grid", "cols": 10, "rows": 30, "cursor": ["x": 0, "y": cursorRow, "visible": true, "blinking": false, "wideTail": false, "visualStyle": "block"] as [String: Any], "lines": [Any]()] as [String: Any]])
  }

  func testAViewThatIsTooLowFollowsTheCursorUntilItIsDragged() throws {
    var viewport = Viewport()
    XCTAssertEqual(viewport.top(try tall(5), height: 100, cellHeight: 10), 0)
    XCTAssertEqual(viewport.top(try tall(25), height: 100, cellHeight: 10), 160)
    XCTAssertEqual(viewport.dragDown(60, try tall(25), height: 100, cellHeight: 10), 0, "nothing is left for the host")
    XCTAssertEqual(viewport.top(try tall(29), height: 100, cellHeight: 10), 100)
    XCTAssertEqual(viewport.dragDown(150, try tall(25), height: 100, cellHeight: 10), 50, "the rest scrolls the host")
    viewport.follow()
    XCTAssertEqual(viewport.top(try tall(29), height: 100, cellHeight: 10), 200)
    _ = viewport.dragDown(60, try tall(29), height: 100, cellHeight: 10)
    viewport.fit(try tall(29), in: CGSize(width: 80, height: 1000), cellWidth: 10, cellHeight: 10)
    XCTAssertEqual(viewport.top(try tall(29), height: 100, cellHeight: 10), 200, "all of the screen was seen")
  }

  func testAGapBeforeTextIsNoLetter() throws {
    let runs = [["text": "", "fg": NSNull(), "bg": NSNull(), "attrs": 0, "cells": 2], ["text": "ab", "fg": NSNull(), "bg": NSNull(), "attrs": 0, "cells": 2]]
    let cursor: [String: Any] = ["x": 0, "y": 0, "visible": true, "blinking": false, "wideTail": false, "visualStyle": "block"]
    let screen = try screen([["type": "grid", "cols": 6, "rows": 1, "cursor": cursor, "lines": [["index": 0, "runs": runs]]]])
    XCTAssertEqual((0..<4).map { screen.lines[0].offset(at: $0) }, [nil, nil, 0, 1])
  }

  func testAMatchOnManyEqualRowsIsMarkedOnceOnEach() {
    var marks = Marks()
    marks.set(matches: (0..<3).map { Match(row: $0, text: "error", first: 0, last: 4) }, current: nil)
    XCTAssertEqual(marks.matches["error"]?.count, 1)
  }

  func testAWideScreenMovesSideways() throws {
    var viewport = Viewport()
    let screen = try tall(0)
    XCTAssertEqual([60, 100].map { viewport.pansSideways(screen, width: $0, cellWidth: 10) }, [true, false])
    viewport.dragSideways(-30, screen, width: 60, cellWidth: 10)
    XCTAssertEqual(viewport.left, 30)
    viewport.dragSideways(-30, screen, width: 60, cellWidth: 10)
    XCTAssertEqual(viewport.left, 40)
    viewport.fit(screen, in: CGSize(width: 80, height: 100), cellWidth: 10, cellHeight: 10)
    XCTAssertEqual(viewport.left, 20)
  }
}
