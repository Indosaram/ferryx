import ExpoModulesCore
import UIKit
import XCTest
@testable import FerryxTerminal

private final class Key: UIKey {
  private let code: UIKeyboardHIDUsage
  private let typed: String
  private let plain: String
  private let flags: UIKeyModifierFlags
  init(_ typed: String, _ plain: String, _ flags: UIKeyModifierFlags, _ code: UIKeyboardHIDUsage = .keyboardA) {
    (self.typed, self.plain, self.flags, self.code) = (typed, plain, flags, code)
    super.init()
  }
  required init?(coder: NSCoder) { fatalError("not used") }
  override var keyCode: UIKeyboardHIDUsage { code }
  override var characters: String { typed }
  override var charactersIgnoringModifiers: String { plain }
  override var modifierFlags: UIKeyModifierFlags { flags }
}

private final class Press: UIPress {
  private let pressed: UIKey
  init(_ pressed: UIKey) {
    self.pressed = pressed
    super.init()
  }
  override var key: UIKey? { pressed }
}

/// Edit sequences as UIKit makes them on the view, and the exact order of what JavaScript hears.
final class TerminalViewInputTests: XCTestCase {
  private var view: TerminalView!
  private var events: [String] = []
  private var language: String? = "en-US"

  override func setUp() {
    view = TerminalView(appContext: nil)
    events = []
    language = "en-US"
    view.onInput.handler = { [unowned self] in events.append("input:\($0["data"] as! String)") }
    view.onPaste.handler = { [unowned self] in events.append("paste:\($0["text"] as! String)") }
    view.keyboardLanguage = { [unowned self] in language }
    view.deviceLanguages = { ["en-US"] }
  }

  private func assertEvents(_ expected: [String], _ message: String = "", line: UInt = #line) {
    XCTAssertEqual(events.map { Array($0.unicodeScalars) }, expected.map { Array($0.unicodeScalars) }, "\(message) got \(events.map { $0.debugDescription })", line: line)
    events = []
  }

  /// Presses a hardware key the way UIKit does: through the key command the view offers for it.
  @discardableResult
  private func key(_ input: String, _ flags: UIKeyModifierFlags = []) -> Bool {
    guard let command = view.keyCommands?.first(where: { $0.input == input && $0.modifierFlags == flags }), let action = command.action else { return false }
    _ = view.perform(action, with: command)
    return true
  }

  /// A key that has no command of its own: `typed` is what the layout makes of it with the modifiers
  /// held, `plain` what it makes without.
  private func press(_ typed: String, _ plain: String, _ flags: UIKeyModifierFlags, _ code: UIKeyboardHIDUsage = .keyboardSlash) {
    view.pressesBegan([Press(Key(typed, plain, flags, code))], with: nil)
  }

  private func mark(_ text: String) {
    view.setMarkedText(text, selectedRange: NSRange(location: (text as NSString).length, length: 0))
  }

  private func composeHan() {
    language = "ko-KR"
    view.insertText("ㅎ")
    view.deleteBackward()
    view.insertText("하")
    view.deleteBackward()
    view.insertText("한")
  }

  func testComposeThenEnter() {
    composeHan()
    view.insertText("\n")
    assertEvents(["input:한\r"])
  }

  func testControlAndAltChords() {
    let chords: [(String, UIKeyModifierFlags, String)] = [
      ("c", .control, "\u{3}"), ("d", .control, "\u{4}"), ("c", [], ""), ("a", [.control, .shift], "\u{1}"),
      (" ", .control, "\u{0}"), ("[", .control, "\u{1B}"), ("\\", .control, "\u{1C}"),
      (UIKeyCommand.inputLeftArrow, .control, "\u{1B}[1;5D"), (UIKeyCommand.inputUpArrow, .alternate, "\u{1B}[1;3A"),
      (UIKeyCommand.inputRightArrow, [.control, .alternate], "\u{1B}[1;7C"),
      (UIKeyCommand.inputLeftArrow, .shift, "\u{1B}[D"), (UIKeyCommand.inputUpArrow, [.control, .shift], "\u{1B}[1;5A"),
      (UIKeyCommand.inputEnd, .shift, "\u{1B}[F"), ("\t", .control, "\t"), ("\r", .control, "\r")
    ]
    for (input, flags, bytes) in chords where !bytes.isEmpty {
      if input.unicodeScalars.count == 1 && input >= " " {
        press(flags.contains(.shift) ? input.uppercased() : input, input, flags)
      } else {
        XCTAssertTrue(key(input, flags), "no key command for \(input.debugDescription) \(flags.rawValue)")
      }
      assertEvents(["input:\(bytes)"], input.debugDescription)
    }
    XCTAssertFalse(key("c", [.control, .shift]), "Ctrl+Shift+C is left for copying")
    XCTAssertFalse(key("c", .command))
  }

  func testOptionTypesWhatTheLayoutHasThere() {
    for input in "abcdefghijklmnopqrstuvwxyz0123456789 `-=[]\\;',./" {
      for flags in [[.alternate], [.alternate, .shift]] as [UIKeyModifierFlags] {
        XCTAssertFalse(key(String(input), flags), "Option+\(input) was taken from the layout")
      }
    }
    // German: Option+L is @, Option+Shift+7 a backslash.
    press("@", "l", .alternate)
    press("\\", "7", [.alternate, .shift])
    assertEvents([])
    XCTAssertTrue(key(UIKeyCommand.inputLeftArrow, .alternate))
    XCTAssertTrue(key("\u{8}", .alternate))
    XCTAssertTrue(key("\r", .alternate))
    assertEvents(["input:\u{1B}[1;3D", "input:\u{7F}", "input:\r"])
  }

  func testBackspaceIsNotForwardDelete() {
    // Without modifiers Backspace arrives as text, which the terminal turns into DEL.
    XCTAssertFalse(key("\u{8}"))
    XCTAssertTrue(key("\u{8}", .control))
    assertEvents(["input:\u{7F}"])
    view.pressesBegan([Press(Key("\u{7F}", "\u{7F}", [], .keyboardDeleteForward))], with: nil)
    assertEvents(["input:\u{1B}[3~"])
  }

  func testOptionAsMeta() {
    view.optionAsMeta = true
    press("b", "b", .alternate)
    press("b", "b", [.alternate, .shift])
    press("7", "7", .alternate)
    assertEvents(["input:\u{1B}b", "input:\u{1B}B", "input:\u{1B}7"])
    // A German layout: Shift+7 is a slash, which the key says itself.
    press("/", "7", [.alternate, .shift])
    assertEvents(["input:\u{1B}/"])
  }

  func testShiftedCharactersComeFromTheLayout() {
    // German: Ctrl+Shift+7 is Ctrl+/, which has no control character; Shift+ß is "?".
    press("?", "ß", [.control, .shift], .keyboardHyphen)
    assertEvents(["input:\u{7F}"])
  }

  func testControlShiftCIsLeftForCopying() {
    press("C", "c", [.control, .shift])
    press("\u{3}", "c", [.control, .shift])
    assertEvents([])
  }

  func testHeldForwardDeleteRepeats() {
    var tick: (() -> Void)?
    var stopped = 0
    view.repeating = { action in
      tick = action
      return { stopped += 1 }
    }
    let presses: Set<UIPress> = [Press(Key("\u{7F}", "\u{7F}", [], .keyboardDeleteForward))]
    view.pressesBegan(presses, with: nil)
    tick?()
    tick?()
    view.pressesEnded(presses, with: nil)
    XCTAssertEqual(stopped, 1)
    assertEvents(Array(repeating: "input:\u{1B}[3~", count: 3))
  }

  func testOnlyACorrectionOfTheWordRunsWithItsLineBreak() throws {
    let url = URL(fileURLWithPath: #filePath).deletingLastPathComponent().appendingPathComponent("../../fixtures/corrections.json")
    let cases = try XCTUnwrap(JSONSerialization.jsonObject(with: Data(contentsOf: url)) as? [[String: Any]])
    for item in cases {
      let composing = item["composing"] as! String
      let committed = item["committed"] as! String
      language = composing.unicodeScalars.first!.value > 126 ? "ko-KR" : "en-US"
      view.reset()
      events = []
      mark(composing)
      view.insertText(committed + "\n")
      if item["corrects"] as! Bool {
        XCTAssertEqual(line(), committed + "\r", composing)
      } else {
        XCTAssertEqual(events.popLast(), "paste:" + committed + "\n", composing)
        XCTAssertEqual(line(), composing, "kept")
      }
    }
  }

  func testAnAsciiDeadKeyIsHeldUntilItIsResolved() {
    for dead in ["`", "^", "~", "\"", "'"] {
      view.reset()
      events = []
      mark(dead)
      assertEvents([], dead)
      view.insertText("à")
      assertEvents(["input:à"], dead)
    }
  }

  func testCharacterChordsHaveNoKeyCommand() {
    for input in ["c", "d", "a", " ", "[", "7"] {
      XCTAssertFalse(key(input, .control), input)
    }
    press("\u{3}", "c", .control)
    assertEvents(["input:\u{3}"])
  }

  func testChordsOnAKoreanHardwareLayout() {
    press("ㅊ", "ㅊ", .control, .keyboardC)
    press("ㅊ", "ㅊ", [.control, .shift], .keyboardC)
    press("ㅁ", "ㅁ", [.control, .shift], .keyboardA)
    assertEvents(["input:\u{3}", "input:\u{1}"])
    // AZERTY: the layout's letter, not the key's position.
    press("a", "a", .control, .keyboardQ)
    assertEvents(["input:\u{1}"])
  }

  private func fakeRepeat() -> (tick: () -> Void, stopped: () -> Int) {
    var action: (() -> Void)?
    var stops = 0
    view.repeating = { next in
      action = next
      return { stops += 1; action = nil }
    }
    return ({ action?() }, { stops })
  }

  private var forward: Set<UIPress> { [Press(Key("\u{7F}", "\u{7F}", [], .keyboardDeleteForward))] }

  func testAHeldChordRepeatsUntilItIsReleased() {
    let timer = fakeRepeat()
    let held: Set<UIPress> = [Press(Key("\u{4}", "d", .control, .keyboardD))]
    view.pressesBegan(held, with: nil)
    timer.tick()
    view.pressesEnded(held, with: nil)
    timer.tick()
    assertEvents(["input:\u{4}", "input:\u{4}"])
  }

  func testResetBackgroundAndRemovalStopARepeat() {
    let window = UIWindow(frame: CGRect(x: 0, y: 0, width: 100, height: 100))
    window.addSubview(view)
    let ways: [(String, () -> Void)] = [
      ("reset", { self.view.reset() }),
      ("background", { NotificationCenter.default.post(name: UIApplication.didEnterBackgroundNotification, object: nil) }),
      ("resigning active", { NotificationCenter.default.post(name: UIApplication.willResignActiveNotification, object: nil) }),
      ("scene deactivation", { NotificationCenter.default.post(name: UIScene.willDeactivateNotification, object: nil) }),
      ("window resigning key", { NotificationCenter.default.post(name: UIWindow.didResignKeyNotification, object: window) }),
      ("removal", { self.view.removeFromSuperview() })
    ]
    for (name, way) in ways {
      let timer = fakeRepeat()
      view.pressesBegan(forward, with: nil)
      way()
      XCTAssertEqual(timer.stopped(), 1, name)
      events = []
      timer.tick()
      assertEvents([], name)
    }
  }

  func testDeinitStopsARepeat() {
    var stops = 0
    autoreleasepool {
      let other = TerminalView(appContext: nil)
      other.repeating = { _ in { stops += 1 } }
      other.pressesBegan(forward, with: nil)
    }
    XCTAssertEqual(stops, 1)
  }

  func testAPasteDropsUnconvertedText() {
    for (name, text) in [("ja-JP", "ni"), ("zh-Hans", "hao")] {
      language = name
      view.reset()
      events = []
      mark(text)
      view.insertText("a\nb")
      assertEvents(["paste:a\nb"], name)
    }
  }

  func testMetaKeepsShiftOnEveryLayout() {
    view.optionAsMeta = true
    press("ㅠ", "ㅠ", [.alternate, .shift], .keyboardB)
    assertEvents(["input:\u{1B}B"])
  }

  func testAControlCharacterTheKeyGivesIsSentAsItIs() {
    press("\u{1F}", "-", [.control, .shift], .keyboardHyphen)
    assertEvents(["input:\u{1F}"])
    // Tab has a command, which sends it.
    press("\t", "\t", .control, .keyboardTab)
    assertEvents([])
  }

  func testAccentedDigitKeysOfAZERTYAreDigitsAsInTheWebClient() {
    view.optionAsMeta = true
    press("é", "é", .control, .keyboard2)
    press("é", "é", .alternate, .keyboard2)
    assertEvents(["input:\u{0}", "input:\u{1B}2"])
  }

  func testTheEndOfAHandledPressStaysInTheView() {
    final class Parent: UIView {
      var ended = 0
      var cancelled = 0
      override func pressesBegan(_ presses: Set<UIPress>, with event: UIPressesEvent?) {}
      override func pressesEnded(_ presses: Set<UIPress>, with event: UIPressesEvent?) { ended += presses.count }
      override func pressesCancelled(_ presses: Set<UIPress>, with event: UIPressesEvent?) { cancelled += presses.count }
    }
    let parent = Parent()
    parent.addSubview(view)
    let handled: Set<UIPress> = [Press(Key("\u{3}", "c", .control, .keyboardC))]
    view.pressesBegan(handled, with: nil)
    view.pressesEnded(handled, with: nil)
    view.pressesBegan(handled, with: nil)
    view.pressesCancelled(handled, with: nil)
    XCTAssertEqual([parent.ended, parent.cancelled], [0, 0])
    let other: Set<UIPress> = [Press(Key("x", "x", [], .keyboardX))]
    view.pressesBegan(other, with: nil)
    view.pressesEnded(other, with: nil)
    XCTAssertEqual(parent.ended, 1)
  }

  func testAChordComesAfterTheHeldSyllable() {
    composeHan()
    press("c", "c", .control)
    assertEvents(["input:한\u{3}"])
  }

  func testControlVPastesAfterTheHeldSyllable() {
    // A test bundle without an app is refused the system pasteboard.
    view.clipboard = { "a\nb" }
    composeHan()
    press("v", "v", .control)
    assertEvents(["input:한", "paste:a\nb"])
  }

  func testMarkedTextKeepsTheKeysForTheKeyboard() {
    for (name, text) in [("ja-JP", "にほん"), ("zh-Hans", "ni"), ("yue-Hant", "nei")] {
      language = name
      mark(text)
      for input in [UIKeyCommand.inputUpArrow, UIKeyCommand.inputDownArrow, UIKeyCommand.inputLeftArrow, UIKeyCommand.inputRightArrow, "\t", UIKeyCommand.inputEscape] {
        XCTAssertFalse(key(input), "\(name) \(input.debugDescription) was taken from the keyboard")
      }
      assertEvents([], name)
      view.reset()
    }
    XCTAssertTrue(key(UIKeyCommand.inputUpArrow))
    assertEvents(["input:\u{1B}[A"])
  }

  func testLineBreaksInInsertedTextArePasted() {
    for text in ["a\r\nb", "a\rb", "a\nb"] {
      view.insertText(text)
      assertEvents(["paste:\(text)"], text.debugDescription)
    }
    for text in ["\n", "\r", "\r\n"] {
      view.insertText(text)
      assertEvents(["input:\r"], text.debugDescription)
    }
  }

  func testReplacedTextWithLineBreaksIsPasted() {
    view.replace(view.textRange(from: view.beginningOfDocument, to: view.endOfDocument)!, withText: "a\rb")
    assertEvents(["paste:a\rb"])
  }

  func testACommitEndingInANewlineIsSentOnce() {
    language = "ko-KR"
    mark("한")
    view.insertText("한\n")
    assertEvents(["input:한\r"], "korean")
    language = "en-US"
    mark("ls")
    view.insertText("ls\n")
    assertEvents(["input:ls", "input:\r"], "latin")
    mark("x")
    view.insertText("a\nb")
    assertEvents(["input:x", "paste:a\nb"], "clipboard over marked text")
  }

  func testLosingFocusDropsUnconvertedText() {
    for (name, text) in [("ja-JP", "にほん"), ("zh-Hans", "ni"), ("zh-Hant", "ㄋㄧ")] {
      language = name
      mark(text)
      _ = view.resignFirstResponder()
      assertEvents([], name)
    }
    composeHan()
    _ = view.resignFirstResponder()
    assertEvents(["input:한"])
    language = "ko-KR"
    mark("글")
    _ = view.resignFirstResponder()
    assertEvents(["input:글"])
    language = "en-US"
    mark("ls")
    _ = view.resignFirstResponder()
    assertEvents(["input:ls"])
  }

  func testACorrectedWordWithItsLineBreakIsSentNotPasted() {
    mark("teh")
    view.insertText("the\n")
    assertEvents(["input:teh", "input:\u{7F}\u{7F}he\r"])
    mark("x")
    view.insertText("rm -rf\n")
    assertEvents(["input:x", "paste:rm -rf\n"], "more than the word")
    view.insertText("ls\n")
    assertEvents(["paste:ls\n"], "nothing marked")
  }

  private func line() -> String {
    var line: [Unicode.Scalar] = []
    for event in events {
      for scalar in event.dropFirst("input:".count).unicodeScalars {
        if scalar == "\u{7F}" { line.removeLast() } else { line.append(scalar) }
      }
    }
    events = []
    return String(String.UnicodeScalarView(line))
  }

  func testAnotherKeyboardDoesNotSendUnconvertedText() {
    let window = UIWindow(frame: CGRect(x: 0, y: 0, width: 200, height: 100))
    window.addSubview(view)
    window.makeKeyAndVisible()
    XCTAssertTrue(view.becomeFirstResponder())
    language = "ja-JP"
    mark("nihon")
    language = "en-US"
    NotificationCenter.default.post(name: UITextInputMode.currentInputModeDidChangeNotification, object: nil)
    view.insertText("a")
    assertEvents(["input:a"])
  }

  func testSelectionsAndPlacesOutsideTheTextAreMovedIntoIt() {
    language = "ko-KR"
    mark("한")
    view.setMarkedText(nil, selectedRange: NSRange(location: NSNotFound, length: 0))
    view.setMarkedText("글", selectedRange: NSRange(location: 9, length: 9))
    let end = view.endOfDocument
    view.reset()
    XCTAssertEqual(view.characterRange(byExtending: end, in: .right).flatMap(view.text(in:)), "")
    view.insertText("a")
    assertEvents(["input:a"])
  }

  func testLosingFocusKeepsWhatALatinKeyboardMarks() {
    language = "fr-FR"
    mark("caf")
    mark("café")
    _ = view.resignFirstResponder()
    XCTAssertEqual(line(), "café")
  }

  func testLosingFocusNeverTakesSentTextBack() {
    mark("ni")
    assertEvents(["input:ni"])
    language = "ja-JP"
    mark("niほん")
    _ = view.resignFirstResponder()
    assertEvents([])
  }

  func testHeldLettersAreSentBeforeAPasteOverMarkedText() {
    language = "ko-KR"
    view.insertText("ㅎ")
    mark("ㄴ")
    assertEvents([])
    view.insertText("a\nb")
    assertEvents(["input:ㅎㄴ", "paste:a\nb"])
  }

  func testAVisibleFrameResolvesWithTheTimeItWasDrawn() {
    let window = UIWindow(frame: CGRect(x: 0, y: 0, width: 100, height: 100))
    window.addSubview(view)
    view.frame = window.bounds
    window.isHidden = false
    let resolved = expectation(description: "drawn")
    let asked = CACurrentMediaTime() * 1000
    apply { value in
      XCTAssertGreaterThanOrEqual(value as? Double ?? -1, asked)
      resolved.fulfill()
    }
    wait(for: [resolved], timeout: 5)
  }

  func testSendingFlushesWhatIsComposedFirst() {
    composeHan()
    view.press("x")
    assertEvents(["input:한x"])
  }

  func testKeyboardsThatConvertLatinLetters() {
    for (name, locales) in [("yue-Hant-HK", ["en-US"]), ("", ["zh-Hans-CN"]), (nil, ["en-US", "ja-JP"])] as [(String?, [String])] {
      language = name
      view.deviceLanguages = { locales }
      mark("nei")
      assertEvents([], "\(name ?? "nil") \(locales)")
      view.reset()
    }
    for name in ["", nil] as [String?] {
      language = name
      view.deviceLanguages = { ["ko-KR", "en-US"] }
      mark("ls")
      assertEvents(["input:ls"], "\(name ?? "nil") types as it goes")
      view.reset()
    }
  }

  private func frame(_ text: String) -> String {
    """
    {"type":"grid","cols":4,"rows":1,"cursor":{"x":0,"y":0,"visible":true,"blinking":false,"wideTail":false,"visualStyle":"block"},
    "lines":[{"index":0,"runs":[{"text":"\(text)","fg":null,"bg":null,"attrs":0,"cells":\(text.count)}]}]}
    """
  }

  private func apply(_ done: @escaping (Any?) -> Void) {
    view.applyFrame(frame("ab"), Promise(resolve: done, reject: { XCTFail($0) }))
  }

  private func assertResolvesWithNil(_ name: String, line: UInt = #line) {
    let resolved = expectation(description: name)
    apply { value in
      XCTAssertNil(value as? Double, name, line: line)
      resolved.fulfill()
    }
    wait(for: [resolved], timeout: 5)
  }

  func testAResetDuringAFrameKeepsItOffTheScreen() {
    let resolved = expectation(description: "frame")
    apply { value in
      XCTAssertNil(value as? Double)
      resolved.fulfill()
    }
    view.reset()
    wait(for: [resolved], timeout: 5)
    XCTAssertNil(view.screen)
  }

  func testAFrameUnderAHiddenAncestorResolvesWithNil() {
    let window = UIWindow(frame: CGRect(x: 0, y: 0, width: 100, height: 100))
    let parent = UIView(frame: window.bounds)
    window.addSubview(parent)
    parent.addSubview(view)
    view.frame = parent.bounds
    window.isHidden = false
    parent.isHidden = true
    assertResolvesWithNil("hidden ancestor")
  }

  func testAFrameInTheBackgroundResolvesWithNil() {
    let window = UIWindow(frame: CGRect(x: 0, y: 0, width: 100, height: 100))
    window.addSubview(view)
    view.frame = window.bounds
    NotificationCenter.default.post(name: UIApplication.didEnterBackgroundNotification, object: nil)
    assertResolvesWithNil("background")
  }

  /// Hidden, the view answers as soon as it has the screen.
  private func show() {
    let resolved = expectation(description: "frame")
    let text = frame("ab c").replacingOccurrences(of: "\"rows\"", with: "\"bracketedPaste\":true,\"rows\"")
    view.applyFrame(text, Promise(resolve: { _ in resolved.fulfill() }, reject: { XCTFail($0) }))
    wait(for: [resolved], timeout: 5)
  }

  func testATapTellsTheLineAndThePlaceInIt() {
    view.frame = CGRect(x: 0, y: 0, width: 200, height: 100)
    view.onModes.handler = { [unowned self] in events.append("modes:\($0["bracketedPaste"]!),\($0["search"]!)") }
    view.onTap.handler = { [unowned self] in events.append("tap:\($0["text"]!)@\($0["offset"]!)") }
    show()
    view.tapped(x: 1, y: 1)
    view.tapped(x: 199, y: 1)
    assertEvents(["modes:true,false", "tap:ab c@0", "tap:ab c@3"])
  }

  func testAScreenReaderReadsRows() {
    view.frame = CGRect(x: 0, y: 0, width: 200, height: 100)
    show()
    XCTAssertEqual(view.accessibilityElements?.compactMap { ($0 as? UIAccessibilityElement)?.accessibilityLabel }, ["ab c"])
  }

  func testPastedImagesRejectsNegativeRange() throws {
    let kept = try PastedImages.keep(Data([1, 2, 3]), mimeType: "image/png")
    defer { PastedImages.discard(kept.token) }
    XCTAssertThrowsError(try PastedImages.read(kept.token, offset: -1, length: 1))
    XCTAssertThrowsError(try PastedImages.read(kept.token, offset: 0, length: -1))
  }
}
