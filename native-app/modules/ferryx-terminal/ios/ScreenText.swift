import Foundation

/// A place on the grid; cells are in reading order.
struct Cell: Comparable, Hashable {
  let row: Int
  let column: Int

  static func < (a: Cell, b: Cell) -> Bool { (a.row, a.column) < (b.row, b.column) }
}

/// Cells in reading order, both ends included.
struct CellRange: Equatable {
  let start: Cell
  let end: Cell
}

/// Where a search found something: cells `first` to `last` of a row that reads `text`.
struct Match: Equatable {
  let row: Int
  let text: String
  let first: Int
  let last: Int
}

private let maxSearchCharacters = 160

// Offsets into a text count UTF-16, as JavaScript does.

extension Line {
  var spans: [Span] { runs.flatMap(\.spans) }
  var text: String { spans.map(\.text).joined() }
  var cells: Int { spans.last.map { $0.column + $0.cells } ?? 0 }

  /// The text that a search of the host compares rows by.
  var searchText: String {
    String(String.UnicodeScalarView(trimmedEnd(text).unicodeScalars.prefix(maxSearchCharacters)))
  }

  /// The place in `text` of the character that is drawn at `column`, or nil right of the text.
  func offset(at column: Int) -> Int? {
    var offset = 0
    for span in spans {
      if column < span.column { return nil }
      if column < span.column + span.cells { return offset + (span.isLetters ? column - span.column : 0) }
      offset += span.text.utf16.count
    }
    return nil
  }

  /// The cells of the character at `offset` of `text`.
  func columns(at offset: Int) -> ClosedRange<Int> {
    var start = 0
    for span in spans {
      let length = span.text.utf16.count
      if offset < start + length {
        if span.isLetters { return (span.column + offset - start)...(span.column + offset - start) }
        return span.column...(span.column + max(1, span.cells) - 1)
      }
      start += length
    }
    return cells...cells
  }

  /// What is drawn in the cells from `first` to `last`, a character that is only touched included.
  func text(from first: Int, to last: Int) -> String {
    spans.reduce(into: "") { text, span in
      if span.column > last || span.column + span.cells <= first { return }
      guard span.isLetters else { return text += span.text }
      let from = max(0, first - span.column)
      text += span.text.dropFirst(from).prefix(min(span.cells, last - span.column + 1) - from)
    }
  }
}

private extension Span {
  /// A stretch of ASCII has one character in each cell.
  var isLetters: Bool { text.utf8.count == cells && text.utf8.first! < 0x7F }
}

/// A line of the program, which may fill several rows. Frames leave out blanks at the end of a row; here they count.
struct LogicalLine {
  private let screen: Screen
  private let first: Int
  private let starts: [Int]
  let text: String

  init(_ screen: Screen, row: Int) {
    self.screen = screen
    var top = row
    while top > 0, screen.lines[top - 1].wrapped { top -= 1 }
    first = top
    var starts: [Int] = []
    var text = ""
    for line in screen.lines[top...] {
      starts.append(text.utf16.count)
      text += line.text
      if !line.wrapped { break }
      text += String(repeating: " ", count: max(0, screen.cols - line.cells))
    }
    self.starts = starts
    self.text = text
  }

  /// Nil right of the text.
  func offset(of cell: Cell) -> Int? {
    screen.lines[cell.row].offset(at: cell.column).map { starts[cell.row - first] + $0 }
  }

  func cells(at offset: Int) -> CellRange {
    let index = starts.lastIndex { $0 <= offset }!
    let columns = screen.lines[first + index].columns(at: offset - starts[index])
    return CellRange(start: Cell(row: first + index, column: columns.lowerBound), end: Cell(row: first + index, column: columns.upperBound))
  }
}

extension Screen {
  /// The word at `cell`, also across rows; a sign on its own; nil on a blank.
  func word(at cell: Cell) -> CellRange? {
    let line = LogicalLine(self, row: cell.row)
    guard let at = line.offset(of: cell) else { return nil }
    let text = line.text as NSString
    var range = text.rangeOfComposedCharacterSequence(at: at)
    let sign = text.substring(with: range)
    if sign.allSatisfy(\.isWhitespace) { return nil }
    if isWordPart(sign) {
      while range.location > 0 {
        let before = text.rangeOfComposedCharacterSequence(at: range.location - 1)
        guard isWordPart(text.substring(with: before)) else { break }
        range = NSUnionRange(before, range)
      }
      while NSMaxRange(range) < text.length {
        let after = text.rangeOfComposedCharacterSequence(at: NSMaxRange(range))
        guard isWordPart(text.substring(with: after)) else { break }
        range = NSUnionRange(range, after)
      }
    }
    return CellRange(start: line.cells(at: range.location).start, end: line.cells(at: NSMaxRange(range) - 1).end)
  }

  /// Rows that the terminal broke come out as the one line the program wrote.
  func text(in range: CellRange) -> String {
    var text = ""
    for row in range.start.row...max(range.start.row, min(range.end.row, lines.count - 1)) where row < lines.count {
      let line = lines[row]
      let from = row == range.start.row ? range.start.column : 0
      let piece = line.text(from: from, to: row == range.end.row ? range.end.column : cols)
      if line.wrapped && row < range.end.row {
        text += piece + String(repeating: " ", count: max(0, cols - max(line.cells, from)))
      } else {
        text += trimmedEnd(piece) + "\n"
      }
    }
    return trimmedEnd(text)
  }

  var all: CellRange { CellRange(start: Cell(row: 0, column: 0), end: Cell(row: lines.count - 1, column: cols)) }

  /// Every place on screen that reads `query`, whatever the case.
  func find(_ query: String) -> [Match] {
    if query.isEmpty { return [] }
    return lines.enumerated().flatMap { row, line -> [Match] in
      let text = line.text as NSString
      var found: [Match] = []
      var from = 0
      while from < text.length {
        let range = text.range(of: query, options: [.caseInsensitive, .literal], range: NSRange(location: from, length: text.length - from))
        if range.location == NSNotFound { break }
        found.append(Match(row: row, text: line.searchText, first: line.columns(at: range.location).lowerBound, last: line.columns(at: NSMaxRange(range) - 1).upperBound))
        from = NSMaxRange(range)
      }
      return found
    }
  }
}

/// Paths and addresses are words as a whole.
private func isWordPart(_ character: String) -> Bool {
  guard let first = character.unicodeScalars.first else { return false }
  return CharacterSet.alphanumerics.contains(first) || "_./:~-".unicodeScalars.contains(first)
}

private func trimmedEnd(_ text: String) -> String {
  guard let last = text.lastIndex(where: { !$0.isWhitespace }) else { return "" }
  return String(text[...last])
}
