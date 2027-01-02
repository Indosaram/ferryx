import ExpoModulesCore
import UIKit
import UniformTypeIdentifiers

private let maxCols = 512
private let maxRows = 256
private let blinkSeconds = 0.53
/// Sent text the keyboard may look back at; typing without an Enter must not grow the field forever.
private let maxContext = 1000
/// The sizes that pinching gives.
private let fontSizes: ClosedRange<CGFloat> = 12...36
private let handleRadius: CGFloat = 7
private let handleReach: CGFloat = 24
/// What is left of a fling's speed after a millisecond, and the speed (per millisecond) at which it ends.
private let flingDecay: CGFloat = 0.998
private let flingEnd: CGFloat = 0.02
private let selectionMenu = "selection"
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
  let onPasteImage = EventDispatcher()
  let onGeometryChange = EventDispatcher()
  let onTap = EventDispatcher()
  let onScroll = EventDispatcher()
  let onSwipe = EventDispatcher()
  let onFontSize = EventDispatcher()
  let onModes = EventDispatcher()

  private let renderer = ScreenRenderer()
  private(set) var screen: Screen?
  private var viewport = Viewport()
  private var fontSize: CGFloat = 13
  /// The size when two fingers started to change it.
  private var pinchedFrom: CGFloat?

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
  /// The language of the keyboard that marked it.
  private var markedIn: String?
  private var sink = InputSink()

  // What the view takes from the system; tests put their own in place.
  lazy var keyboardLanguage: () -> String? = { [unowned self] in textInputMode?.primaryLanguage }
  var deviceLanguages: () -> [String] = { Locale.preferredLanguages }
  var clipboard: () -> String? = { UIPasteboard.general.string }
  /// A copied picture. Text that was copied with a picture of itself is text.
  var clipboardImage: () -> (Data, String)? = {
    let board = UIPasteboard.general
    guard board.hasImages, !board.hasStrings || board.hasURLs else { return nil }
    for type in [UTType.png, .jpeg, .gif, .webP] {
      if let data = board.data(forPasteboardType: type.identifier), let mime = type.preferredMIMEType { return (data, mime) }
    }
    return board.image?.pngData().map { ($0, "image/png") }
  }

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
    isMultipleTouchEnabled = true
    addInteraction(menu)
    let wheel = UIPanGestureRecognizer(target: self, action: #selector(wheelTurned(_:)))
    wheel.allowedScrollTypesMask = .all
    wheel.allowedTouchTypes = []
    addGestureRecognizer(wheel)
    let secondary = UITapGestureRecognizer(target: self, action: #selector(secondaryClicked(_:)))
    secondary.buttonMaskRequired = .secondary
    addGestureRecognizer(secondary)
    NotificationCenter.default.addObserver(self, selector: #selector(inputModeChanged), name: UITextInputMode.currentInputModeDidChangeNotification, object: nil)
    NotificationCenter.default.addObserver(self, selector: #selector(enteredBackground), name: UIApplication.didEnterBackgroundNotification, object: nil)
    // A held key must not go on repeating into a view that no longer hears it being let go.
    for name in [UIApplication.willResignActiveNotification, UIScene.willDeactivateNotification] {
      NotificationCenter.default.addObserver(self, selector: #selector(interrupted), name: name, object: nil)
    }
    NotificationCenter.default.addObserver(self, selector: #selector(windowResignedKey(_:)), name: UIWindow.didResignKeyNotification, object: nil)
    NotificationCenter.default.addObserver(self, selector: #selector(enteringForeground), name: UIApplication.willEnterForegroundNotification, object: nil)
  }

  deinit {
    stopRepeat?()
    fling?.invalidate()
  }

  // MARK: Screen

  func setTheme(_ theme: Theme) {
    renderer.theme = theme
    setNeedsDisplay()
  }

  func setFontSize(_ size: Double) {
    if pinchedFrom != nil { return }
    applyFontSize(CGFloat(size))
  }

  private func applyFontSize(_ size: CGFloat) {
    fontSize = size
    renderer.setTextSize(size, scale: UIScreen.main.scale)
    lettersChanged()
  }

  func setFontFamilies(_ families: [String]) {
    renderer.setFamilies(families, size: fontSize, scale: UIScreen.main.scale)
    lettersChanged()
  }

  private func lettersChanged() {
    viewport.fit(screen, in: bounds.size, cellWidth: renderer.cellWidth, cellHeight: renderer.cellHeight)
    reportGeometry()
    setNeedsDisplay()
  }

  /// What a search found, from the host or from `find`, and the row in view that the person is at.
  func setMatches(_ matches: [Match], current: Cell?) {
    marks.set(matches: matches, current: current)
    setNeedsDisplay()
  }

  private var marks = Marks()
  var menuLabels: [String: String] = [:]

  /// How much of the screen is out of view above.
  private var scrolledOff: CGFloat { screen.map { viewport.top($0, height: bounds.height, cellHeight: renderer.cellHeight) } ?? 0 }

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
    let before = scrolledOff
    let next = Screen(after: previous, frame)
    // A selection stands for its text. Output that changes it must not be copied in its place.
    if let range = marks.selection, previous?.text(in: range) != next.text(in: range) { select(nil) }
    screen = next
    if previous?.cols != next.cols || previous?.rows != next.rows { viewport.fit(next, in: bounds.size, cellWidth: renderer.cellWidth, cellHeight: renderer.cellHeight) }
    if previous?.bracketedPaste != next.bracketedPaste || previous?.search != next.search {
      onModes(["bracketedPaste": next.bracketedPaste, "search": next.search])
    }
    let scrolledOff = scrolledOff
    let partial = frame.isDiff && previous.map { $0.rows == next.rows && $0.cols == next.cols } == true && before == scrolledOff
    if partial {
      renderer.invalidate(rows: frame.lines.map(\.row))
      for row in frame.lines.map(\.row) + [previous!.cursor.row, next.cursor.row] { setNeedsDisplay(rect(ofRow: row, scrolledOff: scrolledOff)) }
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
  private func rect(ofRow row: Int, scrolledOff: CGFloat) -> CGRect {
    CGRect(x: 0, y: CGFloat(row - 1) * renderer.cellHeight - scrolledOff, width: bounds.width, height: renderer.cellHeight * 3)
  }

  /// Forgets the screen, for a terminal that now shows another session.
  func reset() {
    generation += 1
    stopFling()
    select(nil)
    screen = nil
    viewport.fit(screen, in: bounds.size, cellWidth: renderer.cellWidth, cellHeight: renderer.cellHeight)
    stopRepeating()
    renderer.invalidateAll()
    clearField()
    setNeedsDisplay()
  }

  public override func draw(_ rect: CGRect) {
    guard let context = UIGraphicsGetCurrentContext() else { return }
    renderer.draw(
      context, dirty: rect, origin: CGPoint(x: viewport.left, y: scrolledOff), screen: screen, marks: marks, pending: sink.pending, cursorShown: cursorShown
    )
    for handle in Handle.allCases { draw(handle, context) }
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
      stopFling()
      hold?.invalidate()
      fingers.removeAll()
      tracker.cancelled()
      select(nil)
    }
    updateAwake()
    restartBlink()
  }

  private var laidOut = CGSize.zero
  public override func layoutSubviews() {
    super.layoutSubviews()
    if bounds.size == laidOut { return }
    laidOut = bounds.size
    viewport.fit(screen, in: bounds.size, cellWidth: renderer.cellWidth, cellHeight: renderer.cellHeight)
    reportGeometry()
    setNeedsDisplay()
  }

  private var geometry: (Int, Int)?
  private func reportGeometry() {
    // The program would draw everything anew for each size between the fingers.
    if bounds.width == 0 || bounds.height == 0 || pinchedFrom != nil { return }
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
      self.setNeedsDisplay(self.rect(ofRow: screen.cursor.row, scrolledOff: self.scrolledOff))
    }
  }

  // MARK: Selection

  private lazy var menu = UIEditMenuInteraction(delegate: self)

  private func select(_ range: CellRange?) {
    if range == marks.selection { return }
    marks.selection = range
    if range == nil { menu.dismissMenu() }
    setNeedsDisplay()
  }

  /// The cell at a point of the view, the nearest one for a point outside the screen; nil without a screen.
  private func cell(x: CGFloat, y: CGFloat) -> Cell? {
    guard let screen else { return nil }
    return Cell(
      row: min(max(Int((y + scrolledOff) / renderer.cellHeight), 0), screen.lines.count - 1),
      column: min(max(Int((x + viewport.left) / renderer.cellWidth), 0), screen.cols - 1)
    )
  }

  fileprivate func bounds(ofRow row: Int) -> CGRect {
    CGRect(x: 0, y: CGFloat(row) * renderer.cellHeight - scrolledOff, width: bounds.width, height: renderer.cellHeight).intersection(bounds)
  }

  /// Where the round part of a handle is: below the edge of the selection that it moves.
  private func center(of handle: Handle) -> CGPoint? {
    guard let screen, let range = marks.selection else { return nil }
    let row = handle == .start ? range.start.row : range.end.row
    let column = handle == .start ? range.start.column : min(range.end.column, screen.cols - 1) + 1
    return CGPoint(x: CGFloat(column) * renderer.cellWidth - viewport.left, y: CGFloat(row + 1) * renderer.cellHeight - scrolledOff + handleRadius)
  }

  private func draw(_ handle: Handle, _ context: CGContext) {
    guard let center = center(of: handle) else { return }
    context.setFillColor(renderer.theme.selection.copy(alpha: 1)!)
    let top = center.y - handleRadius - renderer.cellHeight
    context.fill(CGRect(x: center.x - 1, y: top, width: 2, height: center.y - top))
    context.fillEllipse(in: CGRect(x: center.x - handleRadius, y: center.y - handleRadius, width: handleRadius * 2, height: handleRadius * 2))
  }

  private func handle(near point: CGPoint) -> Handle? {
    Handle.allCases
      .compactMap { handle in center(of: handle).map { (handle, hypot($0.x - point.x, $0.y - point.y)) } }
      .filter { $0.1 <= handleReach }
      .min { $0.1 < $1.1 }?.0
  }

  @objc private func secondaryClicked(_ recognizer: UITapGestureRecognizer) {
    menu.presentEditMenu(with: UIEditMenuConfiguration(identifier: nil, sourcePoint: recognizer.location(in: self)))
  }

  public override func copy(_ sender: Any?) {
    guard let screen, let range = marks.selection else { return }
    let text = screen.text(in: range)
    if !text.isEmpty { UIPasteboard.general.string = text }
    select(nil)
  }

  public override func selectAll(_ sender: Any?) {
    guard let screen else { return }
    select(screen.all)
    // The menu that was asked is still closing.
    DispatchQueue.main.async { [weak self] in self?.showSelectionMenu() }
  }

  /// False if there is nothing on the screen.
  func copyScreen() -> Bool {
    guard let screen else { return false }
    let text = screen.text(in: screen.all)
    if !text.isEmpty { UIPasteboard.general.string = text }
    return !text.isEmpty
  }

  func find(_ query: String) -> [Match] { screen?.find(query) ?? [] }

  // MARK: Touch

  private lazy var tracker = TouchTracker(self)
  /// The fingers on the view, in the order they came.
  private var fingers: [UITouch] = []
  private var hold: Timer?
  private var meter = ScrollMeter()
  private var sendScroll: Timer?
  private var fling: CADisplayLink?
  private var flingVelocity: CGFloat = 0
  /// The end of the selection that stays while the other one moves.
  private var anchor: CellRange?

  private func touches() -> [Touch] {
    fingers.map { finger in
      let point = finger.location(in: self)
      return Touch(id: finger.hash, x: point.x, y: point.y)
    }
  }

  public override func touchesBegan(_ touches: Set<UITouch>, with event: UIEvent?) {
    // The menu of a second button has its own recognizer.
    if event?.buttonMask.contains(.secondary) == true { return }
    let first = fingers.isEmpty
    fingers += touches.sorted { $0.timestamp < $1.timestamp }
    guard let touch = fingers.first else { return }
    stopFling()
    if first {
      let point = touch.location(in: self)
      tracker.began(
        Touch(id: touch.hash, x: point.x, y: point.y),
        time: touch.timestamp * 1000,
        precise: touch.type == .indirectPointer || touch.type == .pencil,
        handle: handle(near: point),
        pans: screen.map { viewport.pansSideways($0, width: bounds.width, cellWidth: renderer.cellWidth) } ?? false
      )
      let hold = Timer(timeInterval: longPressSeconds, repeats: false) { [weak self] _ in self?.tracker.held() }
      RunLoop.main.add(hold, forMode: .common)
      self.hold = hold
    }
    if fingers.count > 1 { tracker.joined(self.touches()) }
    if !tracker.canHold { hold?.invalidate() }
  }

  public override func touchesMoved(_ touches: Set<UITouch>, with event: UIEvent?) {
    guard let touch = touches.first(where: fingers.contains) else { return }
    tracker.moved(self.touches(), time: touch.timestamp * 1000)
    if !tracker.canHold { hold?.invalidate() }
  }

  public override func touchesEnded(_ touches: Set<UITouch>, with event: UIEvent?) {
    guard let touch = touches.first(where: fingers.contains) else { return }
    hold?.invalidate()
    let point = touch.location(in: self)
    tracker.ended(Touch(id: touch.hash, x: point.x, y: point.y), time: touch.timestamp * 1000)
    fingers.removeAll(where: touches.contains)
  }

  public override func touchesCancelled(_ touches: Set<UITouch>, with event: UIEvent?) {
    hold?.invalidate()
    fingers.removeAll(where: touches.contains)
    tracker.cancelled()
  }

  @objc private func wheelTurned(_ recognizer: UIPanGestureRecognizer) {
    scroll(recognizer.translation(in: self).y)
    recognizer.setTranslation(.zero, in: self)
  }

  /// Moves what is hidden into view first, then asks the host for other rows.
  private func scroll(_ distance: CGFloat) {
    guard let screen else { return }
    let rest = viewport.dragDown(distance, screen, height: bounds.height, cellHeight: renderer.cellHeight)
    if rest != distance { setNeedsDisplay() }
    if rest == 0 { return }
    meter.add(rest / renderer.cellHeight)
    flushScroll()
  }

  private func flushScroll() {
    sendScroll?.invalidate()
    sendScroll = nil
    let rows = meter.take(now())
    if rows != 0 { onScroll(["rows": rows]) }
    guard let wait = meter.waitFor(now()) else { return }
    let timer = Timer(timeInterval: max(wait, 1) / 1000, repeats: false) { [weak self] _ in self?.flushScroll() }
    RunLoop.main.add(timer, forMode: .common)
    sendScroll = timer
  }

  private func stopFling() {
    fling?.invalidate()
    fling = nil
    sendScroll?.invalidate()
    sendScroll = nil
    meter.clear()
  }

  fileprivate func flingStep(_ link: CADisplayLink) {
    let took = CGFloat((link.targetTimestamp - link.timestamp) * 1000)
    flingVelocity *= pow(flingDecay, took)
    scroll(flingVelocity * took)
    if abs(flingVelocity) <= flingEnd {
      fling?.invalidate()
      fling = nil
    }
  }

  private func showSelectionMenu() {
    guard marks.selection != nil else { return }
    let middle = CGPoint(x: bounds.midX, y: bounds.midY)
    menu.presentEditMenu(with: UIEditMenuConfiguration(identifier: selectionMenu, sourcePoint: center(of: .start) ?? middle))
  }

  // MARK: Staying awake

  var keepAwake = false { didSet { updateAwake() } }
  /// Another terminal may take this one's place before this one is gone.
  private static var awake = 0
  private var countsAsAwake = false

  private func updateAwake() {
    let counts = keepAwake && window != nil
    if counts == countsAsAwake { return }
    countsAsAwake = counts
    TerminalView.awake += counts ? 1 : -1
    UIApplication.shared.isIdleTimerDisabled = TerminalView.awake > 0
  }

  // MARK: Reading aloud

  private var rowElements: [RowElement] = []

  /// The rows that say something, each an element of its own that keeps its place while output comes.
  public override var accessibilityElements: [Any]? {
    get {
      let lines = screen?.lines ?? []
      while rowElements.count < lines.count { rowElements.append(RowElement(self, row: rowElements.count)) }
      return zip(rowElements, lines).filter { $1.cells > 0 && !$1.text.allSatisfy(\.isWhitespace) }.map(\.0)
    }
    set {}
  }

  // MARK: Input

  public override var canBecomeFirstResponder: Bool { true }

  /// Marked text a keyboard has not yet turned into Japanese or Chinese. A Korean syllable is what the
  /// user typed, and Latin text that was sent as it was typed is the program's already.
  /// A word of a keyboard that converts nothing is what the user typed too.
  private var holdsUnconverted: Bool { holdsUnconverted(of: keyboardLanguage()) }
  private func holdsUnconverted(of language: String?) -> Bool {
    guard let marked, !sink.pending.isEmpty, !isKorean(field.substring(with: marked)) else { return false }
    return converts(language: language, deviceLanguages: deviceLanguages())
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
    send(sink.finish(field as String) + text, written: true)
    clearField()
  }

  private func send(_ text: String, written: Bool = false) {
    if text.isEmpty { return }
    // Whoever types wants to see where.
    viewport.follow()
    select(nil)
    onInput(["data": text, "timeStamp": now(), "written": written])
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
    if holdsUnconverted(of: markedIn) { return clearField() }
    marked = nil
    send(sink.finish(field as String))
    redrawCursorRow()
  }

  private func redrawCursorRow() {
    guard let screen else { return setNeedsDisplay() }
    setNeedsDisplay(CGRect(x: 0, y: CGFloat(screen.cursor.row) * renderer.cellHeight - scrolledOff - renderer.cellHeight, width: bounds.width, height: renderer.cellHeight * 3))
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
    pasteClipboard()
  }

  /// Pastes what the clipboard holds. False if that is neither a text nor a picture.
  @discardableResult
  func pasteClipboard() -> Bool {
    if let (data, mimeType) = clipboardImage() {
      // What was typed before goes first, as with any paste.
      endComposition()
      let kept = try? PastedImages.keep(data, mimeType: mimeType)
      onPasteImage(kept.map { ["token": $0.token, "mimeType": $0.mimeType, "size": $0.size] } ?? [:])
      return true
    }
    guard let text = clipboard(), !text.isEmpty else { return false }
    paste(text: text)
    return true
  }

  /// Text that came in one piece, such as from the clipboard. What of it may be sent is not decided here.
  private func paste(text: String) {
    endComposition()
    onPaste(["text": text])
  }

  public override func canPerformAction(_ action: Selector, withSender sender: Any?) -> Bool {
    switch action {
    case #selector(paste(_:)): UIPasteboard.general.hasStrings || UIPasteboard.general.hasImages
    case #selector(copy(_:)): marks.selection != nil
    case #selector(selectAll(_:)): screen != nil
    default: false
    }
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
    let length = (text as NSString).length
    marked = text.isEmpty ? nil : NSRange(location: range.location, length: length)
    markedIn = keyboardLanguage()
    // A keyboard may name no place, or one outside of its text.
    let start = min(selectedRange.location, length)
    selection = NSRange(location: range.location + start, length: min(selectedRange.length, length - start))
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
    // The position may be from before the field got shorter.
    guard let offset = (position as? Position).map({ min($0.offset, field.length) }) else { return nil }
    return direction == .left || direction == .up
      ? Range(NSRange(location: 0, length: offset))
      : Range(NSRange(location: offset, length: field.length - offset))
  }

  public func baseWritingDirection(for position: UITextPosition, in direction: UITextStorageDirection) -> NSWritingDirection { .leftToRight }
  public func setBaseWritingDirection(_ writingDirection: NSWritingDirection, for range: UITextRange) {}

  /// Where the keyboard puts its own popups: at the terminal's cursor.
  private var cursorRect: CGRect {
    guard let screen else { return CGRect(x: 0, y: 0, width: 1, height: renderer.cellHeight) }
    return CGRect(x: CGFloat(screen.cursor.column) * renderer.cellWidth - viewport.left, y: CGFloat(screen.cursor.row) * renderer.cellHeight - scrolledOff, width: 1, height: renderer.cellHeight)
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
    if control && shift && plain.lowercased() == "c" {
      copy(nil)
      return true
    }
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

extension TerminalView: TouchActions {
  func tapped(x: CGFloat, y: CGFloat) {
    if marks.selection != nil { return select(nil) }
    // JavaScript decides what a tap means: it knows links, and shows the keyboard otherwise.
    guard let screen, let cell = cell(x: x, y: y) else { return onTap(["text": "", "offset": -1]) }
    let line = LogicalLine(screen, row: cell.row)
    onTap(["text": line.text, "offset": line.offset(of: cell) ?? -1])
  }

  func dragStarted() { select(nil) }

  func scrolled(_ distance: CGFloat) { scroll(distance) }

  func flung(_ velocity: CGFloat) {
    if UIAccessibility.isReduceMotionEnabled { return }
    flingVelocity = velocity
    let link = CADisplayLink(target: FlingTarget(self), selector: #selector(FlingTarget.step(_:)))
    link.add(to: .main, forMode: .common)
    fling = link
  }

  func panned(_ distance: CGFloat) {
    guard let screen else { return }
    viewport.dragSideways(distance, screen, width: bounds.width, cellWidth: renderer.cellWidth)
    setNeedsDisplay()
  }

  func swiped(forward: Bool) { onSwipe(["direction": forward ? "next" : "previous"]) }

  func scaled(_ factor: CGFloat) {
    let from = pinchedFrom ?? fontSize
    pinchedFrom = from
    let size = min(max((from * factor).rounded(), fontSizes.lowerBound), fontSizes.upperBound)
    if size == fontSize { return }
    applyFontSize(size)
    onFontSize(["size": Double(size), "done": false])
  }

  func scaleEnded() {
    if pinchedFrom == nil { return }
    pinchedFrom = nil
    reportGeometry()
    onFontSize(["size": Double(fontSize), "done": true])
  }

  func wordHeld(x: CGFloat, y: CGFloat) {
    guard let screen, let cell = cell(x: x, y: y) else { return }
    UIImpactFeedbackGenerator(style: .medium).impactOccurred()
    // A blank has nothing to copy, yet this is where people look for Paste.
    let word = screen.word(at: cell) ?? CellRange(start: cell, end: cell)
    anchor = word
    select(word)
  }

  func selectionStarted(x: CGFloat, y: CGFloat) {
    anchor = cell(x: x, y: y).map { CellRange(start: $0, end: $0) }
    select(anchor)
  }

  func selectionMoved(x: CGFloat, y: CGFloat) {
    guard let anchor, let cell = cell(x: x, y: y) else { return }
    select(CellRange(start: min(anchor.start, cell), end: max(anchor.end, cell)))
  }

  func handleMoved(_ handle: Handle, x: CGFloat, y: CGFloat) {
    // The finger is on the handle, which hangs below the row it stands for.
    guard let range = marks.selection, let cell = cell(x: x, y: y - handleRadius - renderer.cellHeight / 2) else { return }
    select(handle == .start ? CellRange(start: min(cell, range.end), end: range.end) : CellRange(start: range.start, end: max(range.start, cell)))
  }

  func selectionEnded() { showSelectionMenu() }
}

extension TerminalView: UIEditMenuInteractionDelegate {
  public func editMenuInteraction(_ interaction: UIEditMenuInteraction, menuFor configuration: UIEditMenuConfiguration, suggestedActions: [UIMenuElement]) -> UIMenu? {
    let selects = configuration.identifier as? String == selectionMenu
    func action(_ name: String, _ run: @escaping (TerminalView) -> Void) -> UIAction? {
      menuLabels[name].map { title in UIAction(title: title) { [weak self] _ in if let self { run(self) } } }
    }
    return UIMenu(children: [
      marks.selection == nil ? nil : action("copy") { $0.copy(nil) },
      selects ? nil : action("copyScreen") { _ = $0.copyScreen() },
      action("paste") { $0.pasteClipboard() },
      selects ? action("selectAll") { $0.selectAll(nil) } : action("resetFontSize") { $0.onFontSize(["size": NSNull(), "done": true]) }
    ].compactMap { $0 })
  }

  public func editMenuInteraction(_ interaction: UIEditMenuInteraction, targetRectFor configuration: UIEditMenuConfiguration) -> CGRect {
    guard configuration.identifier as? String == selectionMenu, let range = marks.selection else {
      return CGRect(origin: configuration.sourcePoint, size: .zero)
    }
    return bounds(ofRow: range.start.row).union(bounds(ofRow: range.end.row))
  }
}

/// A display link holds on to its target; the view must be able to go.
private final class FlingTarget {
  private weak var view: TerminalView?
  init(_ view: TerminalView) { self.view = view }

  @objc func step(_ link: CADisplayLink) {
    if let view { view.flingStep(link) } else { link.invalidate() }
  }
}

/// A row for a screen reader. Activating it is a tap on it, which the system makes by itself.
private final class RowElement: UIAccessibilityElement {
  private weak var view: TerminalView?
  private let row: Int

  init(_ view: TerminalView, row: Int) {
    self.view = view
    self.row = row
    super.init(accessibilityContainer: view)
    accessibilityTraits = .staticText
  }

  override var accessibilityLabel: String? {
    get {
      guard let lines = view?.screen?.lines, row < lines.count else { return nil }
      return lines[row].text
    }
    set {}
  }

  override var accessibilityFrameInContainerSpace: CGRect {
    get { view?.bounds(ofRow: row) ?? .zero }
    set {}
  }
}
