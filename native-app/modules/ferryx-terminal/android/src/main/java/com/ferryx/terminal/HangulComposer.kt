package com.ferryx.terminal

// Some keyboards hand over single letters (ㅎ ㅏ ㄴ) instead of the syllable they form (한). These are
// the rules of the two-set Korean keyboard, as ui/src/remote/hangulComposition.ts has them; both are
// checked against fixtures/hangul.json.

private const val INITIALS = "ㄱㄲㄴㄷㄸㄹㅁㅂㅃㅅㅆㅇㅈㅉㅊㅋㅌㅍㅎ"
private const val VOWELS = "ㅏㅐㅑㅒㅓㅔㅕㅖㅗㅘㅙㅚㅛㅜㅝㅞㅟㅠㅡㅢㅣ"

/** Position 0 stands for a syllable without a final consonant; ㄸ, ㅃ and ㅉ never are one. */
private const val FINALS = "\u0000ㄱㄲㄳㄴㄵㄶㄷㄹㄺㄻㄼㄽㄾㄿㅀㅁㅂㅄㅅㅆㅇㅈㅊㅋㅌㅍㅎ"

private val VOWEL_PAIRS = mapOf("ㅗㅏ" to 'ㅘ', "ㅗㅐ" to 'ㅙ', "ㅗㅣ" to 'ㅚ', "ㅜㅓ" to 'ㅝ', "ㅜㅔ" to 'ㅞ', "ㅜㅣ" to 'ㅟ', "ㅡㅣ" to 'ㅢ')
private val FINAL_PAIRS = mapOf(
  "ㄱㅅ" to 'ㄳ', "ㄴㅈ" to 'ㄵ', "ㄴㅎ" to 'ㄶ', "ㄹㄱ" to 'ㄺ', "ㄹㅁ" to 'ㄻ', "ㄹㅂ" to 'ㄼ',
  "ㄹㅅ" to 'ㄽ', "ㄹㅌ" to 'ㄾ', "ㄹㅍ" to 'ㄿ', "ㄹㅎ" to 'ㅀ', "ㅂㅅ" to 'ㅄ'
)
private val SPLIT_FINALS = FINAL_PAIRS.entries.associate { (pair, final) -> final to pair }

/** The letter as a key would show it, or null for anything else, finished syllables included. */
private fun letterOf(char: Char): Char? = when (char) {
  in 'ㄱ'..'ㅣ' -> char
  // The forms Unicode has for each place in a syllable.
  in '\u1100'..'\u1112' -> INITIALS[char - '\u1100']
  in '\u1161'..'\u1175' -> VOWELS[char - '\u1161']
  in '\u11A8'..'\u11C2' -> FINALS[char - '\u11A8' + 1]
  else -> null
}

internal fun isHangulLetter(char: Char): Boolean = letterOf(char) != null

/** Joins single Hangul letters into syllables and leaves all other text alone. */
internal fun composeHangul(text: String): String {
  if (text.none(::isHangulLetter)) return text
  val composed = StringBuilder(text.length)
  var initial: Char? = null
  var vowel: Char? = null
  var final: Char? = null

  fun finish() {
    val first = initial
    val middle = vowel
    if (first != null && middle != null) {
      val last = final?.let { FINALS.indexOf(it) } ?: 0
      composed.append('가' + (INITIALS.indexOf(first) * VOWELS.length + VOWELS.indexOf(middle)) * FINALS.length + last)
    } else {
      first?.let(composed::append)
    }
    initial = null
    vowel = null
    final = null
  }

  for (char in text) {
    val letter = letterOf(char)
    when {
      letter == null -> {
        finish()
        composed.append(char)
      }
      letter in VOWELS -> {
        val pair = if (final == null) VOWEL_PAIRS["$vowel$letter"] else null
        when {
          initial == null -> composed.append(letter)
          vowel == null -> vowel = letter
          pair != null -> vowel = pair
          else -> {
            // The vowel starts the next syllable and takes the final consonant, or its second half, along.
            val split = SPLIT_FINALS[final]
            val carried = if (split != null) split[1] else final
            final = split?.get(0)
            finish()
            if (carried == null) {
              composed.append(letter)
            } else {
              initial = carried
              vowel = letter
            }
          }
        }
      }
      vowel != null && final == null && letter in FINALS -> final = letter
      vowel != null && FINAL_PAIRS["$final$letter"] != null -> final = FINAL_PAIRS["$final$letter"]
      else -> {
        finish()
        if (letter in INITIALS) initial = letter else composed.append(letter)
      }
    }
  }
  finish()
  return composed.toString()
}
