import Foundation

// Some keyboards hand over single letters (ㅎ ㅏ ㄴ) instead of the syllable they form (한). These are
// the rules of the two-set Korean keyboard, as ui/src/remote/hangulComposition.ts has them; both are
// checked against fixtures/hangul.json.

private let initials = Array("ㄱㄲㄴㄷㄸㄹㅁㅂㅃㅅㅆㅇㅈㅉㅊㅋㅌㅍㅎ".unicodeScalars)
private let vowels = Array("ㅏㅐㅑㅒㅓㅔㅕㅖㅗㅘㅙㅚㅛㅜㅝㅞㅟㅠㅡㅢㅣ".unicodeScalars)

/// Position 0 stands for a syllable without a final consonant; ㄸ, ㅃ and ㅉ never are one.
private let finals = Array("\0ㄱㄲㄳㄴㄵㄶㄷㄹㄺㄻㄼㄽㄾㄿㅀㅁㅂㅄㅅㅆㅇㅈㅊㅋㅌㅍㅎ".unicodeScalars)

private struct Pair: Hashable {
  let first, second: Unicode.Scalar
}

private func pairs(_ list: String) -> [Pair: Unicode.Scalar] {
  Dictionary(uniqueKeysWithValues: list.split(separator: " ").map { entry in
    let letters = Array(entry.unicodeScalars)
    return (Pair(first: letters[0], second: letters[1]), letters[2])
  })
}

private let vowelPairs = pairs("ㅗㅏㅘ ㅗㅐㅙ ㅗㅣㅚ ㅜㅓㅝ ㅜㅔㅞ ㅜㅣㅟ ㅡㅣㅢ")
private let finalPairs = pairs("ㄱㅅㄳ ㄴㅈㄵ ㄴㅎㄶ ㄹㄱㄺ ㄹㅁㄻ ㄹㅂㄼ ㄹㅅㄽ ㄹㅌㄾ ㄹㅍㄿ ㄹㅎㅀ ㅂㅅㅄ")
private let splitFinals = Dictionary(uniqueKeysWithValues: finalPairs.map { ($0.value, $0.key) })

/// The letter as a key would show it, or nil for anything else, finished syllables included.
private func letter(of scalar: Unicode.Scalar) -> Unicode.Scalar? {
  switch scalar.value {
  case 0x3131...0x3163: return scalar
  // The forms Unicode has for each place in a syllable.
  case 0x1100...0x1112: return initials[Int(scalar.value - 0x1100)]
  case 0x1161...0x1175: return vowels[Int(scalar.value - 0x1161)]
  case 0x11A8...0x11C2: return finals[Int(scalar.value - 0x11A8) + 1]
  default: return nil
  }
}

func isHangulLetter(_ scalar: Unicode.Scalar) -> Bool { letter(of: scalar) != nil }

func isHangulSyllable(_ scalar: Unicode.Scalar) -> Bool { (0xAC00...0xD7A3).contains(scalar.value) }

/// Joins single Hangul letters into syllables and leaves all other text alone.
func composeHangul(_ text: String) -> String {
  guard text.unicodeScalars.contains(where: isHangulLetter) else { return text }
  var composed = String.UnicodeScalarView()
  var syllable = Syllable()

  func finish() {
    composed.append(contentsOf: syllable.text)
    syllable = Syllable()
  }

  for scalar in text.unicodeScalars {
    guard let letter = letter(of: scalar) else {
      finish()
      composed.append(scalar)
      continue
    }
    if syllable.add(letter) { continue }
    if vowels.contains(letter) {
      // The vowel starts the next syllable and takes the final consonant, or its second half, along.
      let carried = syllable.removeLastFinal()
      finish()
      if let carried {
        syllable = Syllable(initial: carried, vowel: letter)
      } else {
        composed.append(letter)
      }
    } else {
      finish()
      if initials.contains(letter) { syllable.initial = letter } else { composed.append(letter) }
    }
  }
  finish()
  return String(composed)
}

private struct Syllable {
  var initial: Unicode.Scalar?
  var vowel: Unicode.Scalar?
  var final: Unicode.Scalar?

  var text: [Unicode.Scalar] {
    guard let initial else { return [] }
    guard let vowel else { return [initial] }
    let last = final.flatMap(finals.firstIndex(of:)) ?? 0
    let index = (initials.firstIndex(of: initial)! * vowels.count + vowels.firstIndex(of: vowel)!) * finals.count + last
    return [Unicode.Scalar(UInt32(0xAC00 + index))!]
  }

  /// Adds the letter if it can be part of this syllable.
  mutating func add(_ letter: Unicode.Scalar) -> Bool {
    guard initial != nil else { return false }
    if vowels.contains(letter) {
      guard final == nil else { return false }
      guard let vowel else {
        self.vowel = letter
        return true
      }
      guard let pair = vowelPairs[Pair(first: vowel, second: letter)] else { return false }
      self.vowel = pair
      return true
    }
    guard vowel != nil else { return false }
    guard let final else {
      guard finals.contains(letter) else { return false }
      self.final = letter
      return true
    }
    guard let pair = finalPairs[Pair(first: final, second: letter)] else { return false }
    self.final = pair
    return true
  }

  mutating func removeLastFinal() -> Unicode.Scalar? {
    let pair = final.flatMap { splitFinals[$0] }
    defer { final = pair?.first }
    return pair?.second ?? final
  }
}
