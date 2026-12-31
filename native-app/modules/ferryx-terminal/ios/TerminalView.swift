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
  /// Frames that were applied but are not on screen yet.
  private var undrawn: [Promise] = []

  /// What the keyboard edits. It holds recent text because keyboards look at what is before the cursor.
  private var field = NSMutableString()
  private var selection = NSRange(location: 0, length: 0)
  private var marked: NSRange?
  private var sink = InputSink()

  // What the view takes from the system; tests put their own in place.
  lazy var keyboardLanguage: () -> String? = { [unowned self] in textInputMode?.primaryLanguage }
  var deviceLanguages: () -> [String] = { Locale.preferredLanguages }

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
  }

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
    if window == nil || isHidden { return promise.resolve(nil as Double?) }
    undrawn.append(promise)
  }

  /// The row with its neighbours, whose tall letters may reach into it.
  private func rect(ofRow row: Int, hidden: CGFloat) -> CGRect {
    CGRect(x: 0, y: CGFloat(row - 1) * renderer.cellHeight - hidden, width: bounds.width, height: renderer.cellHeight * 3)
  }

  /// Forgets the screen, for a terminal that now shows another session.
  func reset() {
    generation += 1
    screen = nil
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
      drawn.forEach { $0.resolve(time) }
    }
  }

  public override func didMoveToWindow() {
    super.didMoveToWindow()
    if window == nil {
      undrawn.forEach { $0.resolve(nil as Double?) }
      undrawn = []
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

  public override func resignFirstResponder() -> Bool {
    press("")
    return super.resignFirstResponder()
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
    if let marked { return openWhileComposing(field as String, marked: marked.location, language: language) }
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
    if text == "\n" { return press(enter) }
    if text.contains("\n") {
      // Text in one piece, such as from the clipboard. What of it may be sent is not decided here.
      press("")
      onPaste(["text": text])
      return
    }
    replace(marked ?? selection, with: text)
    marked = nil
    fieldEdited()
  }

  public override func paste(_ sender: Any?) {
    guard let text = UIPasteboard.general.string else { return }
    press("")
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
    replace(range, with: text)
    marked = nil
    fieldEdited()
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

  private static let keys: [(input: String, shift: Bool, sends: String)] = [
    ("\t", false, "\t"), ("\t", true, "\u{1B}[Z"), (UIKeyCommand.inputEscape, false, "\u{1B}"),
    (UIKeyCommand.inputUpArrow, false, "\u{1B}[A"), (UIKeyCommand.inputDownArrow, false, "\u{1B}[B"),
    (UIKeyCommand.inputRightArrow, false, "\u{1B}[C"), (UIKeyCommand.inputLeftArrow, false, "\u{1B}[D"),
    (UIKeyCommand.inputHome, false, "\u{1B}[H"), (UIKeyCommand.inputEnd, false, "\u{1B}[F"),
    (UIKeyCommand.inputDelete, false, "\u{1B}[3~"), (UIKeyCommand.inputPageUp, false, "\u{1B}[5~"),
    (UIKeyCommand.inputPageDown, false, "\u{1B}[6~")
  ]

  public override var keyCommands: [UIKeyCommand]? {
    TerminalView.keys.map { key in
      let command = UIKeyCommand(input: key.input, modifierFlags: key.shift ? .shift : [], action: #selector(hardwareKey(_:)))
      command.wantsPriorityOverSystemBehavior = true
      return command
    }
  }

  @objc private func hardwareKey(_ command: UIKeyCommand) {
    let shift = command.modifierFlags.contains(.shift)
    if let key = TerminalView.keys.first(where: { $0.input == command.input && $0.shift == shift }) { press(key.sends) }
  }
}
