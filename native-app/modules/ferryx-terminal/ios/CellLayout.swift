import Foundation

/// A piece of a line that is drawn at its own column: a stretch of ASCII or one character.
struct Span: Equatable {
  let text: String
  let column: Int
  let cells: Int
}

/// Places the text of a run on the grid. A run names only the `cells` it fills as a whole, but every
/// character has to be drawn at its own column.
///
/// The host measures text in one of two ways, chosen by the program it runs: a whole character
/// (a flag, a family emoji) takes at most two cells, or every code point in it takes its own. The
/// total tells which one it was.
func layoutCells(_ text: String, cells: Int?, column: Int) -> [Span] {
  let scalars = Array(text.unicodeScalars)
  let characters = split(scalars, column: column, wholeCharacters: true)
  guard let cells, characters.reduce(0, { $0 + $1.cells }) != cells else { return characters }
  let codePoints = split(scalars, column: column, wholeCharacters: false)
  return codePoints.reduce(0, { $0 + $1.cells }) == cells ? codePoints : characters
}

private func split(_ text: [Unicode.Scalar], column: Int, wholeCharacters: Bool) -> [Span] {
  var spans: [Span] = []
  var at = 0
  var next = column
  while at < text.count {
    var end = at
    while end < text.count, (" "..."~").contains(text[end]) { end += 1 }
    // What follows may belong to the last letter, as an accent does.
    if end > at, end < text.count, joins(text, start: end - 1, at: end, wholeCharacters) { end -= 1 }
    let cells: Int
    if end > at {
      cells = end - at
    } else {
      end = at + 1
      while end < text.count, joins(text, start: at, at: end, wholeCharacters) { end += 1 }
      cells = cellsOf(text[at..<end], wholeCharacters)
    }
    spans.append(Span(text: String(text[at..<end]), column: next, cells: cells))
    next += cells
    at = end
  }
  return spans
}

/// Whether the code point at `at` belongs to the character that starts at `start`.
private func joins(_ text: [Unicode.Scalar], start: Int, at: Int, _ wholeCharacters: Bool) -> Bool {
  let scalar = text[at]
  if isZeroWidth(scalar) { return true }
  if !wholeCharacters { return false }
  if scalar.properties.isEmojiModifier || scalar.properties.generalCategory == .spacingMark { return true }
  let previous = text[at - 1]
  if previous == "\u{200D}" { return !scalar.isASCII }
  return isRegionalIndicator(scalar) && isRegionalIndicator(previous) && at - start == 1
}

private func isRegionalIndicator(_ scalar: Unicode.Scalar) -> Bool {
  ("\u{1F1E6}"..."\u{1F1FF}").contains(scalar)
}

private func cellsOf(_ text: ArraySlice<Unicode.Scalar>, _ wholeCharacter: Bool) -> Int {
  if wholeCharacter, text.contains("\u{FE0F}") { return 2 }
  let cells = text.reduce(0) { $0 + (isZeroWidth($1) ? 0 : isWide($1) ? 2 : 1) }
  return min(max(cells, 1), 2)
}

/// Whether a code point takes no cell of its own but changes the one before it.
func isZeroWidth(_ scalar: Unicode.Scalar) -> Bool {
  if scalar.isASCII { return false }
  switch scalar.properties.generalCategory {
  case .nonspacingMark, .enclosingMark, .format: return true
  // The vowels and final consonants of Hangul syllables written as separate letters.
  default: return (0x1160...0x11FF).contains(scalar.value) || (0xD7B0...0xD7FF).contains(scalar.value)
  }
}

private func isWide(_ scalar: Unicode.Scalar) -> Bool {
  let value = scalar.value
  if value < wide[0].lowerBound { return false }
  var low = 0
  var high = wide.count - 1
  while low <= high {
    let middle = (low + high) / 2
    if value < wide[middle].lowerBound {
      high = middle - 1
    } else if value > wide[middle].upperBound {
      low = middle + 1
    } else {
      return true
    }
  }
  return false
}

/// The code points two cells wide: East Asian Wide and Fullwidth, and flags.
private let wide: [ClosedRange<UInt32>] = [
  0x1100...0x115F, 0x231A...0x231B, 0x2329...0x232A, 0x23E9...0x23EC, 0x23F0...0x23F0,
  0x23F3...0x23F3, 0x25FD...0x25FE, 0x2614...0x2615, 0x2648...0x2653, 0x267F...0x267F,
  0x2693...0x2693, 0x26A1...0x26A1, 0x26AA...0x26AB, 0x26BD...0x26BE, 0x26C4...0x26C5,
  0x26CE...0x26CE, 0x26D4...0x26D4, 0x26EA...0x26EA, 0x26F2...0x26F3, 0x26F5...0x26F5,
  0x26FA...0x26FA, 0x26FD...0x26FD, 0x2705...0x2705, 0x270A...0x270B, 0x2728...0x2728,
  0x274C...0x274C, 0x274E...0x274E, 0x2753...0x2755, 0x2757...0x2757, 0x2795...0x2797,
  0x27B0...0x27B0, 0x27BF...0x27BF, 0x2B1B...0x2B1C, 0x2B50...0x2B50, 0x2B55...0x2B55,
  0x2E80...0x303E, 0x3041...0x3247, 0x3250...0x4DBF, 0x4E00...0xA4C6, 0xA960...0xA97C,
  0xAC00...0xD7A3, 0xF900...0xFAD9, 0xFE10...0xFE19, 0xFE30...0xFE6B, 0xFF01...0xFF60,
  0xFFE0...0xFFE6, 0x16FE0...0x1B2FB, 0x1F004...0x1F004, 0x1F0CF...0x1F0CF, 0x1F18E...0x1F18E,
  0x1F191...0x1F19A, 0x1F1E6...0x1F320, 0x1F32D...0x1F335, 0x1F337...0x1F37C, 0x1F37E...0x1F393,
  0x1F3A0...0x1F3CA, 0x1F3CF...0x1F3D3, 0x1F3E0...0x1F3F0, 0x1F3F4...0x1F3F4, 0x1F3F8...0x1F43E,
  0x1F440...0x1F440, 0x1F442...0x1F4FC, 0x1F4FF...0x1F53D, 0x1F54B...0x1F54E, 0x1F550...0x1F567,
  0x1F57A...0x1F57A, 0x1F595...0x1F596, 0x1F5A4...0x1F5A4, 0x1F5FB...0x1F64F, 0x1F680...0x1F6C5,
  0x1F6CC...0x1F6CC, 0x1F6D0...0x1F6D2, 0x1F6D5...0x1F6DF, 0x1F6EB...0x1F6EC, 0x1F6F4...0x1F6FC,
  0x1F7E0...0x1F7F0, 0x1F90C...0x1F93A, 0x1F93C...0x1F945, 0x1F947...0x1F9FF, 0x1FA70...0x1FAF8,
  0x20000...0x323AF
]

private extension String {
  init(_ scalars: ArraySlice<Unicode.Scalar>) {
    self.init(String.UnicodeScalarView(scalars))
  }
}
