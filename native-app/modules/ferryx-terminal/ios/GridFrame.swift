import Foundation

enum CursorStyle: String, Decodable {
  case bar, block, underline, blockHollow
}

struct Cursor: Decodable, Equatable {
  let column: Int
  let row: Int
  let visible: Bool
  let blinking: Bool
  let style: CursorStyle

  init(column: Int, row: Int, visible: Bool, blinking: Bool, style: CursorStyle) {
    self.column = column
    self.row = row
    self.visible = visible
    self.blinking = blinking
    self.style = style
  }

  private enum CodingKeys: String, CodingKey { case x, y, visible, blinking, visualStyle }

  init(from decoder: Decoder) throws {
    let cursor = try decoder.container(keyedBy: CodingKeys.self)
    column = try cursor.decodeCount(.x)
    row = try cursor.decodeCount(.y)
    visible = try cursor.decode(Bool.self, forKey: .visible)
    blinking = try cursor.decode(Bool.self, forKey: .blinking)
    style = try cursor.decode(CursorStyle.self, forKey: .visualStyle)
  }
}

struct RGB: Hashable {
  let red, green, blue: UInt8
}

/// Cells in one style. A color that is nil is left to the theme.
struct Run: Equatable {
  let spans: [Span]
  let column: Int
  let cells: Int
  var foreground: RGB?
  var background: RGB?
  var attributes = 0

  var bold: Bool { attributes & 1 != 0 }
  var italic: Bool { attributes & 2 != 0 }
  var underline: Bool { attributes & 4 != 0 }
  var inverse: Bool { attributes & 8 != 0 }
}

/// One row. `wrapped` says that its text goes on in the row below.
struct Line: Equatable {
  let runs: [Run]
  var wrapped = false
}

/// A `grid` frame, which replaces the screen, or a `gridDiff` frame, which replaces the rows it names.
struct GridFrame {
  let isDiff: Bool
  let cols: Int
  let rows: Int
  let cursor: Cursor
  let lines: [(row: Int, line: Line)]
  /// Nil where the frame says nothing about it.
  var bracketedPaste: Bool?
  var search: Bool?

  /// Reads a frame as the gateway sends it (`RemoteGridFrame` in ferryx-daemon-client).
  init(_ text: String) throws {
    self = try JSONDecoder().decode(GridFrame.self, from: Data(text.utf8))
  }
}

/// What the terminal shows.
struct Screen {
  let cols: Int
  let rows: Int
  let cursor: Cursor
  let lines: [Line]
  /// The program wants to know where a paste starts and ends.
  let bracketedPaste: Bool
  /// The host can search its history.
  let search: Bool

  init(after previous: Screen?, _ frame: GridFrame) {
    var lines = frame.isDiff ? Array(previous?.lines.prefix(frame.rows) ?? []) : []
    lines += Array(repeating: Line(runs: []), count: frame.rows - lines.count)
    for (row, line) in frame.lines where row < frame.rows { lines[row] = line }
    cols = frame.cols
    rows = frame.rows
    cursor = frame.cursor
    self.lines = lines
    // A diff names a flag only when it changed; a full frame without it clears it.
    let before = frame.isDiff ? previous : nil
    bracketedPaste = frame.bracketedPaste ?? before?.bracketedPaste ?? false
    search = frame.search ?? before?.search ?? false
  }
}

extension GridFrame: Decodable {
  private enum Kind: String, Decodable { case grid, gridDiff }
  private enum CodingKeys: String, CodingKey { case type, cols, rows, cursor, lines, bracketedPaste, search }

  init(from decoder: Decoder) throws {
    let frame = try decoder.container(keyedBy: CodingKeys.self)
    isDiff = try frame.decode(Kind.self, forKey: .type) == .gridDiff
    cols = try frame.decodeCount(.cols)
    rows = try frame.decodeCount(.rows)
    if cols == 0 || rows == 0 {
      throw DecodingError.dataCorruptedError(forKey: .cols, in: frame, debugDescription: "A grid without cells")
    }
    cursor = try frame.decode(Cursor.self, forKey: .cursor)
    lines = try frame.decode([WireLine].self, forKey: .lines).map { line in
      var column = 0
      let runs = line.runs.map { run in
        let spans = layoutCells(run.text, cells: run.cells, column: column)
        let cells = run.cells ?? spans.reduce(0) { $0 + $1.cells }
        defer { column += cells }
        return Run(spans: spans, column: column, cells: cells, foreground: run.foreground, background: run.background, attributes: run.attributes)
      }
      return (line.index, Line(runs: runs, wrapped: line.wrapped))
    }
    bracketedPaste = try? frame.decodeIfPresent(Bool.self, forKey: .bracketedPaste)
    search = try? frame.decodeIfPresent(Bool.self, forKey: .search)
  }
}

private struct WireLine: Decodable {
  let index: Int
  let runs: [WireRun]
  let wrapped: Bool

  private enum CodingKeys: String, CodingKey { case index, runs, wrapped }

  init(from decoder: Decoder) throws {
    let line = try decoder.container(keyedBy: CodingKeys.self)
    index = try line.decodeCount(.index)
    runs = try line.decode([WireRun].self, forKey: .runs)
    wrapped = (try? line.decode(Bool.self, forKey: .wrapped)) ?? false
  }
}

private struct WireRun: Decodable {
  let text: String
  let foreground: RGB?
  let background: RGB?
  let attributes: Int
  /// Hosts from before the field was added leave it out.
  let cells: Int?

  private enum CodingKeys: String, CodingKey { case text, fg, bg, attrs, cells }

  init(from decoder: Decoder) throws {
    let run = try decoder.container(keyedBy: CodingKeys.self)
    text = try run.decode(String.self, forKey: .text)
    foreground = try run.decodeColor(.fg)
    background = try run.decodeColor(.bg)
    attributes = try run.decodeCount(.attrs)
    cells = run.contains(.cells) ? try run.decodeCount(.cells) : nil
  }
}

private extension KeyedDecodingContainer {
  /// The host counts cells and rows in 16 bits.
  func decodeCount(_ key: Key) throws -> Int {
    Int(try decode(UInt16.self, forKey: key))
  }

  /// A color is always present, as null when it is the theme's.
  func decodeColor(_ key: Key) throws -> RGB? {
    guard let channels = try decode([UInt8]?.self, forKey: key) else { return nil }
    guard channels.count == 3 else {
      throw DecodingError.dataCorruptedError(forKey: key, in: self, debugDescription: "Not a color")
    }
    return RGB(red: channels[0], green: channels[1], blue: channels[2])
  }
}
