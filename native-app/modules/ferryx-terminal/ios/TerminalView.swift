import ExpoModulesCore
import UIKit

private let maxCols = 512
private let maxRows = 256
private let blinkSeconds = 0.53
/// Sent text the keyboard may look back at; typing without an Enter must not grow the field forever.
private let maxContext = 1000
private let enter = "\r"
private let backspace = "\u{7F}"

private final class Position: UITextPosition {
  /// In UTF-16, as UIKit counts.
  let offset: Int
  init(_ offset: Int) { self.offset = offset }
}

private final class Range: UITextRange {
  let range: NSRange
  init(_ range: NSRange) { self.range = range }
  override var start: UITextPosition { Position(range.location) }
  override var end: UITextPosition { Position(NSMaxRange(range)) }
  override var isEmpty: Bool { range.length == 0 }
}

/// Shows the screen the host sends and turns what a keyboard does into the characters to send back.
public final class TerminalView: ExpoView, UITextInput {
  let onInput = EventDispatcher()
  let onPaste = EventDispatcher()
  let onGeometryChange = EventDispatcher()

  private let renderer = ScreenRenderer()
  private(set) var screen: Screen?
  private var fontSize: CGFloat = 13

  /// Serial, so frames are applied in the order they came.
  private let decoding = DispatchQueue(label: "com.ferryx.terminal.frames", qos: .userInteractive)
  /// Counts resets, so that a frame decoded before one is not shown after it.
  private var generation = 0
  /// Frames that were applied but are not on screen yet, numbered in the order they came.
  private var undrawn: [(number: Int, promise: Promise)] = []
  private var frames = 0
  private var inBackground = false

  /// What the keyboard edits. It holds recent text because keyboards look at what is before the cursor.
  private var field = NSMutableString()
  private var selection = NSRange(location: 0, length: 0)
  private var marked: NSRange?
  private var sink = InputSink()

  // What the view takes from the system; tests put their own in place.
  lazy var keyboardLanguage: () -> String? = { [unowned self] in textInputMode?.primaryLanguage }
  var deviceLanguages: () -> [String] = { Locale.preferredLanguages }
  var clipboard: () -> String? = { UIPasteboard.general.string }

  /// Option with a letter or digit is Meta. Off, it types what the keyboard layout has there.
  var optionAsMeta = false

  /// Calls `action` again and again while a key is held; returns what stops it. Tests put their own in place.
  var repeating: (@escaping () -> Void) -> () -> Void = { action in
    let timer = Timer(fire: Date(timeIntervalSinceNow: 0.5), interval: 0.05, repeats: true) { _ in action() }
    RunLoop.main.add(timer, forMode: .common)
    return { timer.invalidate() }
  }

  private var cursorShown = true
  private var blink: Timer?

  public weak var inputDelegate: UITextInputDelegate?
  public lazy var tokenizer: UITextInputTokenizer = UITextInputStringTokenizer(textInput: self)
  public var markedTextStyle: [NSAttributedString.Key: Any]?

  public var autocorrectionType: UITextAutocorrectionType = .no
  public var autocapitalizationType: UITextAutocapitalizationType = .none
  public var spellCheckingType: UITextSpellCheckingType = .no
  public var smartQuotesType: UITextSmartQuotesType = .no
  public var smartDashesType: UITextSmartDashesType = .no
  public var smartInsertDeleteType: UITextSmartInsertDeleteType = .no
  public var keyboardType: UIKeyboardType = .default
  public var returnKeyType: UIReturnKeyType = .default

  public required init(appContext: AppContext? = nil) {
    super.init(appContext: appContext)
    contentMode = .redraw
    isOpaque = true
    renderer.setTextSize(fontSize, scale: UIScreen.main.scale)
    addGestureRecognizer(UITapGestureRecognizer(target: self, action: #selector(tapped)))
    NotificationCenter.default.addObserver(self, selector: #selector(inputModeChanged), name: UITextInputMode.currentInputModeDidChangeNotification, object: nil)
    NotificationCenter.default.addObserver(self, selector: #selector(enteredBackground), name: UIApplication.didEnterBackgroundNotification, object: nil)
    // A held key must not go on repeating into a view that no longer hears it being let go.
    for name in [UIApplication.willResignActiveNotification, UIScene.willDeactivateNotification] {
      NotificationCenter.default.addObserver(self, selector: #selector(interrupted), name: name, object: nil)
    }
    NotificationCenter.default.addObserver(self, selector: #selector(windowResignedKey(_:)), name: UIWindow.didResignKeyNotification, object: nil)
    NotificationCenter.default.addObserver(self, selector: #selector(enteringForeground), name: UIApplication.willEnterForegroundNotification, object: nil)
  }

  deinit { stopRepeat?() }

  // MARK: Screen

  func setTheme(_ theme: Theme) {
    renderer.theme = theme
    setNeedsDisplay()
  }

  func setFontSize(_ size: Double) {
    fontSize = CGFloat(size)
    renderer.setTextSize(fontSize, scale: UIScreen.main.scale)
    reportGeometry()
    setNeedsDisplay()
  }

  /// Applies a `grid` or `gridDiff` frame. Resolves with the time it was drawn, on the clock of `now`,
  /// or with nil if the terminal is out of sight.
  func applyFrame(_ text: String, _ promise: Promise) {
    let asked = generation
    decoding.async { [weak self] in
      let decoded = Result { try GridFrame(text) }
      DispatchQueue.main.async {
        guard let self else { return promise.resolve(nil as Double?) }
        switch decoded {
        case .failure:
          promise.reject("ERR_INVALID_FRAME", "The host sent a terminal frame this app cannot read")
        case .success(let frame):
          if asked != self.generation { return promise.resolve(nil as Double?) }
          self.show(frame, promise)
        }
      }
    }
  }

  private func show(_ frame: GridFrame, _ promise: Promise) {
    let previous = screen
    let next = Screen(after: previous, frame)
    screen = next
    let partial = frame.isDiff && previous.map {
      $0.rows == next.rows && $0.cols == next.cols && renderer.hiddenHeight($0, height: bounds.height) == renderer.hiddenHeight(next, height: bounds.height)
    } == true
    if partial {
      renderer.invalidate(rows: frame.lines.map(\.row))
      let hidden = renderer.hiddenHeight(next, height: bounds.height)
      for row in frame.lines.map(\.row) + [previous!.cursor.row, next.cursor.row] { setNeedsDisplay(rect(ofRow: row, hidden: hidden)) }
    } else {
      renderer.invalidateAll()
      setNeedsDisplay()
    }
    restartBlink()
    awaitDrawing(promise)
  }

  private var onScreen: Bool {
    guard let window, !inBackground, window.windowScene?.activationState != .background else { return false }
    return sequence(first: self as UIView, next: \.superview).allSatisfy { !$0.isHidden }
  }

  private func awaitDrawing(_ promise: Promise) {
    guard onScreen else { return promise.resolve(nil as Double?) }
    frames += 1
    let number = frames
    undrawn.append((number, promise))
    // Core Animation draws as the run loop is about to sleep, in an observer of order 2000000. A frame
    // that still waits after that is not going to be drawn: something hid the view in the meantime.
    let observer = CFRunLoopObserverCreateWithHandler(nil, CFRunLoopActivity.beforeWaiting.rawValue, false, 2_000_001) { [weak self] _, _ in
      self?.abandon(upTo: number)
    }
    CFRunLoopAddObserver(CFRunLoopGetMain(), observer, .commonModes)
  }

  private func abandon(upTo number: Int) {
    let hidden = undrawn.filter { $0.number <= number }
    undrawn.removeAll { $0.number <= number }
    hidden.forEach { $0.promise.resolve(nil as Double?) }
  }

  @objc private func enteredBackground() {
    inBackground = true
    stopRepeating()
    abandon(upTo: frames)
  }

  @objc private func interrupted() { stopRepeating() }

  @objc private func windowResignedKey(_ notification: Notification) {
    if notification.object as? UIWindow === window { stopRepeating() }
  }

  @objc private func enteringForeground() {
    inBackground = false
    setNeedsDisplay()
  }

  /// The row with its neighbours, whose tall letters may reach into it.
  private func rect(ofRow row: Int, hidden: CGFloat) -> CGRect {
    CGRect(x: 0, y: CGFloat(row - 1) * renderer.cellHeight - hidden, width: bounds.width, height: renderer.cellHeight * 3)
  }

  /// Forgets the screen, for a terminal that now shows another session.
  func reset() {
    generation += 1
    screen = nil
    stopRepeating()
    renderer.invalidateAll()
    clearField()
    setNeedsDisplay()
  }

  public override func draw(_ rect: CGRect) {
    guard let context = UIGraphicsGetCurrentContext() else { return }
    renderer.draw(context, bounds: bounds, dirty: rect, screen: screen, pending: sink.pending, cursorShown: cursorShown)
    guard !undrawn.isEmpty else { return }
    let drawn = undrawn
    undrawn = []
    // After this turn of the run loop the layer has been committed.
    DispatchQueue.main.async { [weak self] in
      let time = self?.now()
      drawn.forEach { $0.promise.resolve(time) }
    }
  }

  public override func didMoveToWindow() {
    super.didMoveToWindow()
    if window == nil {
      abandon(upTo: frames)
      stopRepeating()
    }
    restartBlink()
  }

  private var laidOut = CGSize.zero
  public override func layoutSubviews() {
    super.layoutSubviews()
    if bounds.size == laidOut { return }
    laidOut = bounds.size
    reportGeometry()
    setNeedsDisplay()
  }

  private var geometry: (Int, Int)?
  private func reportGeometry() {
    if bounds.width == 0 || bounds.height == 0 { return }
    let cols = min(max(Int(bounds.width / renderer.cellWidth), 1), maxCols)
    let rows = min(max(Int(bounds.height / renderer.cellHeight), 1), maxRows)
    if let geometry, geometry == (cols, rows) { return }
    geometry = (cols, rows)
    onGeometryChange(["cols": cols, "rows": rows])
  }

  private func restartBlink() {
    blink?.invalidate()
    blink = nil
    cursorShown = true
    guard let cursor = screen?.cursor, window != nil, cursor.visible, cursor.blinking, !UIAccessibility.isReduceMotionEnabled else { return }
    blink = Timer.scheduledTimer(withTimeInterval: blinkSeconds, repeats: true) { [weak self] _ in
      guard let self, let screen = self.screen else { return }
      self.cursorShown.toggle()
      self.setNeedsDisplay(self.rect(ofRow: screen.cursor.row, hidden: self.renderer.hiddenHeight(screen, height: self.bounds.height)))
    }
  }

  // MARK: Input

  public override var canBecomeFirstResponder: Bool { true }

  @objc private func tapped() {
    _ = becomeFirstResponder()
  }

  /// Marked text a keyboard has not yet turned into Japanese or Chinese. A Korean syllable is what the
  /// user typed, and Latin text that was sent as it was typed is the program's already.
  /// A word of a keyboard that converts nothing is what the user typed too.
  private var holdsUnconverted: Bool {
    guard let marked, !sink.pending.isEmpty, !isKorean(field.substring(with: marked)) else { return false }
    return converts(language: keyboardLanguage(), deviceLanguages: deviceLanguages())
  }

  public override func resignFirstResponder() -> Bool {
    stopRepeating()
    endComposition()
    return super.resignFirstResponder()
  }

  /// Unconverted text was never meant for the program, so what ends a composition from outside (losing
  /// focus, a paste) drops what of it was not sent. Anything else the keyboard holds is sent.
  private func endComposition() {
    if holdsUnconverted { clearField() } else { press("") }
  }

  /// Sends `text` after everything typed before it, also what the keyboard was still composing.
  func press(_ text: String) {
    send(sink.finish(field as String) + text)
    clearField()
  }

  private func send(_ text: String) {
    if !text.isEmpty { onInput(["data": text, "timeStamp": now()]) }
  }

  /// Milliseconds on the clock of input and drawing times.
  private func now() -> Double { CACurrentMediaTime() * 1000 }

  private func clearField() {
    inputDelegate?.selectionWillChange(self)
    inputDelegate?.textWillChange(self)
    field = NSMutableString()
    selection = NSRange(location: 0, length: 0)
    marked = nil
    sink.reset()
    inputDelegate?.textDidChange(self)
    inputDelegate?.selectionDidChange(self)
    redrawCursorRow()
  }

  /// The keyboard changed `field`.
  private func fieldEdited() {
    send(sink.update(field as String, open: openFrom()))
    if marked == nil && sink.pending.isEmpty && field.length > maxContext { clearField() } else { redrawCursorRow() }
  }

  /// The Korean keyboard marks no text: it keeps replacing what it wrote last, which is therefore held back.
  private func openFrom() -> Int {
    let language = keyboardLanguage()
    if let marked { return openWhileComposing(field as String, marked: marked.location, language: language, deviceLanguages: deviceLanguages()) }
    return language?.hasPrefix("ko") == true ? settledWithoutComposing(field as String) : field.length
  }

  /// Another keyboard cannot go on with what the last one composed.
  @objc private func inputModeChanged() {
    guard isFirstResponder, field.length > 0 else { return }
    marked = nil
    send(sink.finish(field as String))
    redrawCursorRow()
  }

  private func redrawCursorRow() {
    guard let screen else { return setNeedsDisplay() }
    let hidden = renderer.hiddenHeight(screen, height: bounds.height)
    setNeedsDisplay(CGRect(x: 0, y: CGFloat(screen.cursor.row) * renderer.cellHeight - hidden - renderer.cellHeight, width: bounds.width, height: renderer.cellHeight * 3))
  }

  private func replace(_ range: NSRange, with text: String) {
    field.replaceCharacters(in: range, with: text)
    selection = NSRange(location: range.location + (text as NSString).length, length: 0)
  }

  public var hasText: Bool { true }

  public func insertText(_ text: String) {
    insert(text, over: marked ?? selection)
  }

  private func insert(_ text: String, over range: NSRange) {
    if text.unicodeScalars.contains(where: { $0 == "\n" || $0 == "\r" }) { return commitLines(text, over: range) }
    replace(range, with: text)
    marked = nil
    fieldEdited()
  }

  /// Inserted text that has line breaks. A bare break is the Enter key. So is one break after the word
  /// the keyboard was composing, which it may have corrected while inserting it (see `corrects`). Anything else is
  /// pasted, as it may come from the clipboard and must not run by itself, after what was composing.
  private func commitLines(_ text: String, over range: NSRange) {
    var head = Substring(text).unicodeScalars
    let last = head.popLast()
    if last == "\n" && head.last == "\r" { head.removeLast() }
    if last == "\n" || last == "\r" {
      if head.isEmpty { return press(enter) }
      if let marked, marked == range, corrects(field.substring(with: marked), String(head)) {
        replace(range, with: String(head))
        return press(enter)
      }
    }
    // What was composing is the user's: it is sent and stays on the line. A selection is replaced.
    if range.length > 0 && range != marked {
      replace(range, with: "")
      marked = nil
    }
    paste(text: text)
  }

  public override func paste(_ sender: Any?) {
    guard let text = clipboard() else { return }
    paste(text: text)
  }

  /// Text that came in one piece, such as from the clipboard. What of it may be sent is not decided here.
  private func paste(text: String) {
    endComposition()
    onPaste(["text": text])
  }

  public override func canPerformAction(_ action: Selector, withSender sender: Any?) -> Bool {
    action == #selector(paste(_:)) && UIPasteboard.general.hasStrings
  }

  public func deleteBackward() {
    var range = marked ?? selection
    if range.length == 0 {
      // With nothing of the keyboard's own left to delete, a backspace is for the program.
      if range.location == 0 { return press(backspace) }
      range = field.rangeOfComposedCharacterSequence(at: range.location - 1)
    }
    replace(range, with: "")
    marked = nil
    fieldEdited()
  }

  public func text(in range: UITextRange) -> String? {
    guard let range = (range as? Range)?.range, NSMaxRange(range) <= field.length else { return nil }
    return field.substring(with: range)
  }

  public func replace(_ range: UITextRange, withText text: String) {
    guard let range = (range as? Range)?.range, NSMaxRange(range) <= field.length else { return }
    insert(text, over: range)
  }

  public var selectedTextRange: UITextRange? {
    get { Range(selection) }
    set { if let range = (newValue as? Range)?.range, NSMaxRange(range) <= field.length { selection = range } }
  }

  public var markedTextRange: UITextRange? { marked.map { Range($0) } }

  public func setMarkedText(_ markedText: String?, selectedRange: NSRange) {
    let range = marked ?? selection
    let text = markedText ?? ""
    field.replaceCharacters(in: range, with: text)
    marked = text.isEmpty ? nil : NSRange(location: range.location, length: (text as NSString).length)
    selection = NSRange(location: range.location + selectedRange.location, length: selectedRange.length)
    fieldEdited()
  }

  public func unmarkText() {
    if marked == nil { return }
    marked = nil
    fieldEdited()
  }

  public var beginningOfDocument: UITextPosition { Position(0) }
  public var endOfDocument: UITextPosition { Position(field.length) }

  public func textRange(from fromPosition: UITextPosition, to toPosition: UITextPosition) -> UITextRange? {
    guard let from = (fromPosition as? Position)?.offset, let to = (toPosition as? Position)?.offset else { return nil }
    return Range(NSRange(location: min(from, to), length: abs(to - from)))
  }

  public func position(from position: UITextPosition, offset: Int) -> UITextPosition? {
    guard let start = (position as? Position)?.offset else { return nil }
    let target = start + offset
    return target >= 0 && target <= field.length ? Position(target) : nil
  }

  public func position(from position: UITextPosition, in direction: UITextLayoutDirection, offset: Int) -> UITextPosition? {
    self.position(from: position, offset: direction == .left || direction == .up ? -offset : offset)
  }

  public func compare(_ position: UITextPosition, to other: UITextPosition) -> ComparisonResult {
    let a = (position as? Position)?.offset ?? 0
    let b = (other as? Position)?.offset ?? 0
    return a == b ? .orderedSame : a < b ? .orderedAscending : .orderedDescending
  }

  public func offset(from: UITextPosition, to toPosition: UITextPosition) -> Int {
    ((toPosition as? Position)?.offset ?? 0) - ((from as? Position)?.offset ?? 0)
  }

  public func position(within range: UITextRange, farthestIn direction: UITextLayoutDirection) -> UITextPosition? {
    direction == .left || direction == .up ? range.start : range.end
  }

  public func characterRange(byExtending position: UITextPosition, in direction: UITextLayoutDirection) -> UITextRange? {
    guard let offset = (position as? Position)?.offset else { return nil }
    return direction == .left || direction == .up
      ? Range(NSRange(location: 0, length: offset))
      : Range(NSRange(location: offset, length: field.length - offset))
  }

  public func baseWritingDirection(for position: UITextPosition, in direction: UITextStorageDirection) -> NSWritingDirection { .leftToRight }
  public func setBaseWritingDirection(_ writingDirection: NSWritingDirection, for range: UITextRange) {}

  /// Where the keyboard puts its own popups: at the terminal's cursor.
  private var cursorRect: CGRect {
    guard let screen else { return CGRect(x: 0, y: 0, width: 1, height: renderer.cellHeight) }
    let hidden = renderer.hiddenHeight(screen, height: bounds.height)
    return CGRect(x: CGFloat(screen.cursor.column) * renderer.cellWidth, y: CGFloat(screen.cursor.row) * renderer.cellHeight - hidden, width: 1, height: renderer.cellHeight)
  }

  public func firstRect(for range: UITextRange) -> CGRect { cursorRect }
  public func caretRect(for position: UITextPosition) -> CGRect { cursorRect }
  public func selectionRects(for range: UITextRange) -> [UITextSelectionRect] { [] }
  public func closestPosition(to point: CGPoint) -> UITextPosition? { endOfDocument }
  public func closestPosition(to point: CGPoint, within range: UITextRange) -> UITextPosition? { range.end }
  public func characterRange(at point: CGPoint) -> UITextRange? { nil }

  // MARK: Hardware keys

  // The bytes are those of ui/src/remote/RemoteTerminal.tsx, and of TerminalKeys.kt.

  private static let cursorKeys = [
    UIKeyCommand.inputUpArrow: "A", UIKeyCommand.inputDownArrow: "B", UIKeyCommand.inputRightArrow: "C",
    UIKeyCommand.inputLeftArrow: "D", UIKeyCommand.inputHome: "H", UIKeyCommand.inputEnd: "F"
  ]
  private static let fixedKeys = [
    UIKeyCommand.inputEscape: "\u{1B}",
    UIKeyCommand.inputPageUp: "\u{1B}[5~", UIKeyCommand.inputPageDown: "\u{1B}[6~"
  ]
  private typealias Command = (input: String, flags: UIKeyModifierFlags)

  /// The keys that type no character. Ctrl and Meta with a character are handled as presses only, so
  /// that each chord is sent from one place.
  private static let commands: [Command] = {
    let modified: [UIKeyModifierFlags] = [
      .control, [.control, .shift], .alternate, [.alternate, .shift], [.control, .alternate], [.control, .alternate, .shift]
    ]
    let plain: [UIKeyModifierFlags] = [[], .shift]
    var commands: [Command] = []
    var special: [String] = ["\t"]
    special.append(contentsOf: cursorKeys.keys)
    special.append(contentsOf: fixedKeys.keys)
    for input in special {
      for flags in plain + modified { commands.append((input, flags)) }
    }
    // Without Ctrl or Alt, Enter and Backspace arrive as text.
    for input in ["\r", "\u{8}"] {
      for flags in modified { commands.append((input, flags)) }
    }
    return commands
  }()

  public override var keyCommands: [UIKeyCommand]? {
    // Arrows, Tab and Esc choose among the candidates of a keyboard that is still converting.
    if holdsUnconverted { return [] }
    return TerminalView.commands.map { key in
      let command = UIKeyCommand(input: key.input, modifierFlags: key.flags, action: #selector(hardwareKey(_:)))
      command.wantsPriorityOverSystemBehavior = true
      return command
    }
  }

  @objc private func hardwareKey(_ command: UIKeyCommand) {
    guard let input = command.input else { return }
    let shift = command.modifierFlags.contains(.shift)
    let control = command.modifierFlags.contains(.control)
    let alternate = command.modifierFlags.contains(.alternate)
    if let final = TerminalView.cursorKeys[input] {
      let modifier = 1 + (alternate ? 2 : 0) + (control ? 4 : 0)
      return press(modifier == 1 ? "\u{1B}[\(final)" : "\u{1B}[1;\(modifier)\(final)")
    }
    if let sequence = TerminalView.fixedKeys[input] { return press(sequence) }
    switch input {
    case "\t": return press(shift ? "\u{1B}[Z" : "\t")
    case "\r": return press(enter)
    case "\u{8}": return press(backspace)
    default: break
    }
  }

  public override func pressesBegan(_ presses: Set<UIPress>, with event: UIPressesEvent?) {
    let others = presses.filter { !forwardDelete($0) && !chord($0) }
    handled.formUnion(presses.subtracting(others))
    if !others.isEmpty { super.pressesBegan(others, with: event) }
  }

  public override func pressesEnded(_ presses: Set<UIPress>, with event: UIPressesEvent?) {
    // Letting go of a modifier ends the chord too.
    let modifiers = UIKeyboardHIDUsage.keyboardLeftControl.rawValue...UIKeyboardHIDUsage.keyboardRightGUI.rawValue
    if presses.contains(where: { $0.key.map { $0.keyCode == repeatedKey || modifiers.contains($0.keyCode.rawValue) } == true }) { stopRepeating() }
    let others = presses.subtracting(handled)
    handled.subtract(presses)
    if !others.isEmpty { super.pressesEnded(others, with: event) }
  }

  public override func pressesCancelled(_ presses: Set<UIPress>, with event: UIPressesEvent?) {
    stopRepeating()
    let others = presses.subtracting(handled)
    handled.subtract(presses)
    if !others.isEmpty { super.pressesCancelled(others, with: event) }
  }

  /// Presses the view sent itself, whose end is nobody else's either.
  private var handled: Set<UIPress> = []

  private var stopRepeat: (() -> Void)?
  private var repeatedKey: UIKeyboardHIDUsage?

  private func stopRepeating() {
    stopRepeat?()
    stopRepeat = nil
    repeatedKey = nil
  }

  /// Sends `sequence`, and again while the key is held: a press comes once, unlike a key command.
  private func hold(_ key: UIKeyboardHIDUsage, _ sequence: String) {
    press(sequence)
    stopRepeating()
    repeatedKey = key
    stopRepeat = repeating { [weak self] in self?.press(sequence) }
  }

  /// Backspace is `inputDelete` to a key command; the key that deletes forwards has no name there.
  private func forwardDelete(_ pressed: UIPress) -> Bool {
    guard !holdsUnconverted, let key = pressed.key, key.keyCode == .keyboardDeleteForward, !key.modifierFlags.contains(.command) else { return false }
    hold(key.keyCode, "\u{1B}[3~")
    return true
  }

  /// Ctrl, or Option as Meta, with a character.
  private func chord(_ pressed: UIPress) -> Bool {
    guard !holdsUnconverted, let key = pressed.key, !key.modifierFlags.contains(.command) else { return false }
    let control = key.modifierFlags.contains(.control)
    let alternate = key.modifierFlags.contains(.alternate)
    guard control != alternate, control || optionAsMeta else { return false }
    let shift = key.modifierFlags.contains(.shift)
    var plain = key.charactersIgnoringModifiers
    // A Korean or Russian layout: the letter or digit printed on the key.
    let foreign = !plain.unicodeScalars.allSatisfy(\.isASCII)
    if foreign, let printed = latinKey(key.keyCode) { plain = printed }
    // Keys that type nothing have key commands, which send them.
    guard plain.unicodeScalars.count == 1, !isControl(plain) else { return false }
    // Ctrl+Shift+C is left for copying.
    if control && shift && plain.lowercased() == "c" { return false }
    // The layout may have made the control character itself, such as U+001F of Ctrl+Shift+-.
    if control && isControl(key.characters) && plain.lowercased() != "v" {
      hold(key.keyCode, key.characters)
      return true
    }
    // A shifted letter is its capital. What Shift makes of another key shows only in what was typed,
    // which Ctrl or Option may have turned into something else.
    let letter = plain.unicodeScalars.allSatisfy { $0.isASCII && $0.properties.isAlphabetic }
    let typed = !shift ? plain : letter ? plain.uppercased() : isPrintable(key.characters) ? key.characters : plain
    guard isPrintable(typed) else { return false }
    if alternate {
      hold(key.keyCode, "\u{1B}" + typed)
    } else if typed.lowercased() == "v" {
      paste(nil)
    } else if let sequence = controlCharacter(typed) {
      hold(key.keyCode, sequence)
    } else {
      return false
    }
    return true
  }

  private func isControl(_ text: String) -> Bool {
    text.unicodeScalars.count == 1 && text.unicodeScalars.allSatisfy { $0.value < 0x20 || $0.value == 0x7F }
  }

  private func latinKey(_ code: UIKeyboardHIDUsage) -> String? {
    let letters = UIKeyboardHIDUsage.keyboardA.rawValue...UIKeyboardHIDUsage.keyboardZ.rawValue
    if letters.contains(code.rawValue) { return String(UnicodeScalar(UInt8(97 + code.rawValue - letters.lowerBound))) }
    // The digit row runs from 1 to 9, then 0.
    let digits = UIKeyboardHIDUsage.keyboard1.rawValue...UIKeyboardHIDUsage.keyboard0.rawValue
    return digits.contains(code.rawValue) ? String((code.rawValue - digits.lowerBound + 1) % 10) : nil
  }

  private func isPrintable(_ text: String) -> Bool {
    text.unicodeScalars.count == 1 && text.unicodeScalars.allSatisfy { (0x20...0x7E).contains($0.value) }
  }
}
