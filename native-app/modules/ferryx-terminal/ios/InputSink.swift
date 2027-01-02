import Foundation

/// The dots a Cheonjiin keyboard shows until the vowel they belong to is complete.
private let cheonjiinDots: Set<Unicode.Scalar> = ["\u{318D}", "\u{119E}", "\u{11A2}"]

private func isUnfinished(_ scalar: Unicode.Scalar) -> Bool { isHangulLetter(scalar) || cheonjiinDots.contains(scalar) }

func isKorean(_ text: String) -> Bool { text.unicodeScalars.allSatisfy { isUnfinished($0) || isHangulSyllable($0) } }

/// Languages whose keyboards turn Latin letters into others.
private let converting = ["zh", "ja", "yue"]

/// Whether the keyboard turns Latin letters into others. A keyboard that names no language may be such a
/// one if the user reads such a language.
func converts(language: String?, deviceLanguages: [String]) -> Bool {
  let languages = language.flatMap { $0.isEmpty ? nil : [$0] } ?? deviceLanguages
  return languages.contains { tag in converting.contains { tag.hasPrefix($0) } }
}

/// Whether `committed` plausibly is `composing` corrected: the same but for case, or few edits away for
/// its length. Korean is compared letter by letter. Correction.kt has the same rule, and
/// fixtures/corrections.json the cases of both.
func corrects(_ composing: String, _ committed: String) -> Bool {
  if composing.isEmpty || committed.unicodeScalars.contains(where: { $0 == "\r" || $0 == "\n" }) { return false }
  // Separate Korean letters are joined first, as they are when sent.
  let first = composeHangul(composing).lowercased()
  let second = composeHangul(committed).lowercased()
  let a = Array(first.decomposedStringWithCanonicalMapping.unicodeScalars)
  let b = Array(second.decomposedStringWithCanonicalMapping.unicodeScalars)
  if a == b { return true }
  // A short word must be equal: a command must not run by accident.
  if min(first.unicodeScalars.count, second.unicodeScalars.count) < 3 { return false }
  let allowed = max(1, a.count / 3)
  return abs(a.count - b.count) <= allowed && editDistance(a, b) <= allowed
}

/// Insertions, deletions, replacements and swaps of neighbours that turn `a` into `b`.
private func editDistance(_ a: [Unicode.Scalar], _ b: [Unicode.Scalar]) -> Int {
  var d = (0...a.count).map { i in (0...b.count).map { j in i == 0 ? j : j == 0 ? i : 0 } }
  for i in stride(from: 1, through: a.count, by: 1) {
    for j in stride(from: 1, through: b.count, by: 1) {
      d[i][j] = min(d[i - 1][j] + 1, d[i][j - 1] + 1, d[i - 1][j - 1] + (a[i - 1] == b[j - 1] ? 0 : 1))
      if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] { d[i][j] = min(d[i][j], d[i - 2][j - 2] + 1) }
    }
  }
  return d[a.count][b.count]
}

/// The control character Ctrl makes of `character`, or nil where there is none.
func controlCharacter(_ character: String) -> String? {
  let others: [String: UInt8] = [
    " ": 0, "@": 0, "2": 0, "[": 27, "3": 27, "\\": 28, "4": 28, "]": 29, "5": 29, "^": 30, "6": 30, "_": 31, "7": 31, "?": 127, "8": 127
  ]
  let letter = character.lowercased().unicodeScalars.first.flatMap { ("a"..."z").contains($0) ? UInt8($0.value - 96) : nil }
  return (letter ?? others[character]).map { String(UnicodeScalar($0)) }
}

/// Accents that a dead key writes before it knows the letter.
private let deadKeys: Set<UInt16> = Set("`^~\"'".utf16)

/// Where the part a keyboard may still change starts, in UTF-16, given its marked text from `marked` on.
/// Keyboards may keep whole Latin words marked, but a program has to get every key as it is typed; a
/// correction reaches it as backspaces. Not so for keyboards that turn Latin letters into others.
func openWhileComposing(_ text: String, marked: Int, language: String?, deviceLanguages: [String] = []) -> Int {
  let latin = text.utf16.dropFirst(marked).allSatisfy { (0x20...0x7E).contains($0) }
  let held = text.utf16.dropFirst(marked)
  let dead = held.count == 1 && deadKeys.contains(held.first!)
  return latin && !dead && !converts(language: language, deviceLanguages: deviceLanguages) ? text.utf16.count : marked
}

/// How much of `text`, in UTF-16, is settled when a Korean keyboard marks nothing as composing: it still
/// rewrites its last syllable, and the single letters after it, by deleting and inserting them.
func settledWithoutComposing(_ text: String) -> Int {
  var settled = Substring(text).unicodeScalars
  while let last = settled.last, isUnfinished(last) { settled.removeLast() }
  if let last = settled.last, isHangulSyllable(last) { settled.removeLast() }
  return String(settled).utf16.count
}

/// Decides which characters the terminal receives while a keyboard edits a hidden text field.
///
/// A keyboard does not type characters: it edits text, and may still change what it wrote last. That
/// part is held back and shown at the cursor as `pending`; everything before it is sent, once. If the
/// keyboard changes text that was already sent, backspaces take that text off the program's line and
/// the new text follows.
struct InputSink {
  /// What the program received of the field's text.
  private var sent: [Unicode.Scalar] = []

  private(set) var pending = ""

  /// The characters to send now that the field holds `text`, of which the keyboard may still change
  /// what follows `open`, counted in UTF-16 as UIKit does.
  mutating func update(_ text: String, open: Int) -> String {
    var settled = Substring((text as NSString).substring(to: open)).unicodeScalars
    // Single letters are only settled by what follows them: the next one may complete a syllable.
    while let last = settled.last, isUnfinished(last) { settled.removeLast() }
    return advance(typed(text), settled: typed(String(settled)).count)
  }

  /// The characters to send when the keyboard may no longer change any of `text`.
  mutating func finish(_ text: String) -> String {
    let line = typed(text)
    return advance(line, settled: line.count)
  }

  /// The field starts over empty, and so does what it knows about the program's line.
  mutating func reset() {
    sent = []
    pending = ""
  }

  private mutating func advance(_ line: [Unicode.Scalar], settled: Int) -> String {
    var kept = zip(sent, line).prefix { $0 == $1 }.count
    // A backspace removes a letter together with its accents, so a changed accent takes its letter along.
    while kept > 0, kept < sent.count, isZeroWidth(sent[kept]) { kept -= 1 }
    let removed = sent[kept...].filter { !isZeroWidth($0) }.count
    let end = max(kept, settled)
    sent = Array(line[..<end])
    pending = String(String.UnicodeScalarView(line[end...]))
    return String(repeating: "\u{7F}", count: removed) + String(String.UnicodeScalarView(line[kept..<end]))
  }

  private func typed(_ text: String) -> [Unicode.Scalar] {
    composeHangul(text).unicodeScalars.map { $0 == "\u{A0}" ? " " : $0 }
  }
}
