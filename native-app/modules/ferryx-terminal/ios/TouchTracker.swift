import CoreGraphics

// Distances are in points, times in milliseconds. TouchTracker.kt is the same, and both run
// fixtures/touches.json.

struct Touch: Equatable {
  let id: Int
  let x: CGFloat
  let y: CGFloat
}

enum Handle: String, CaseIterable { case start, end }

/// What fingers do to the terminal.
protocol TouchActions: AnyObject {
  func tapped(x: CGFloat, y: CGFloat)
  /// A drag began that is not about the selection.
  func dragStarted()
  func scrolled(_ distance: CGFloat)
  func flung(_ velocity: CGFloat)
  func panned(_ distance: CGFloat)
  func swiped(forward: Bool)
  func scaled(_ factor: CGFloat)
  func scaleEnded()
  func wordHeld(x: CGFloat, y: CGFloat)
  /// A mouse or a pen selects by dragging.
  func selectionStarted(x: CGFloat, y: CGFloat)
  func selectionMoved(x: CGFloat, y: CGFloat)
  func handleMoved(_ handle: Handle, x: CGFloat, y: CGFloat)
  func selectionEnded()
}

let longPressSeconds = 0.45
private let slop: CGFloat = 8
/// Two fingers mean nothing yet before one of them went this far.
private let decideAfter: CGFloat = 24
private let pinchScale: CGFloat = 1.15
/// Fingers that move apart this much more than they move along are pinching.
private let pinchLean: CGFloat = 2
private let swipeDistance: CGFloat = 40
/// Left of this the system's back gesture starts.
private let edge: CGFloat = 24
/// In distance per millisecond.
private let flingSpeed: CGFloat = 0.15
private let stillMilliseconds = 100.0

final class TouchTracker {
  private enum Mode { case none, system, undecided, scroll, pan, swipe, two, pinch, select, handle }

  private weak var actions: TouchActions?
  private var mode = Mode.none
  private var start: [Touch] = []
  private var last: [Touch] = []
  private var lastTime = 0.0
  private var velocity: CGFloat = 0
  private var precise = false
  private var pans = false
  private var handle = Handle.start

  init(_ actions: TouchActions) { self.actions = actions }

  /// Whether a long press would still select.
  var canHold: Bool { mode == .undecided }

  /// The first finger. `precise`: a mouse or a pen. `pans`: the screen is wider than the view.
  func began(_ touch: Touch, time: Double, precise: Bool = false, handle: Handle? = nil, pans: Bool = false) {
    start = [touch]
    last = start
    lastTime = time
    velocity = 0
    self.precise = precise
    self.pans = pans
    mode = .undecided
    if let handle {
      self.handle = handle
      mode = .handle
    }
  }

  /// One more finger; `touches` are all of them.
  func joined(_ touches: [Touch]) {
    if touches.count != 2 || mode == .system || mode == .handle || mode == .select || precise { return }
    start = touches
    last = touches
    velocity = 0
    mode = .two
  }

  func held() {
    guard canHold else { return }
    mode = .select
    actions?.wordHeld(x: start[0].x, y: start[0].y)
  }

  func moved(_ touches: [Touch], time: Double) {
    switch mode {
    case .none, .system: return
    case .undecided: decide(touches[0])
    case .two: decideTwo(touches)
    default: break
    }
    follow(touches, time: time)
    last = touches
    lastTime = time
  }

  private func decide(_ touch: Touch) {
    let x = touch.x - start[0].x
    let y = touch.y - start[0].y
    if hypot(x, y) <= slop { return }
    if precise {
      mode = .select
      actions?.selectionStarted(x: start[0].x, y: start[0].y)
      return
    }
    if abs(y) >= abs(x) {
      mode = .scroll
    } else if start[0].x <= edge {
      mode = .system
      return
    } else {
      mode = pans ? .pan : .swipe
    }
    actions?.dragStarted()
  }

  private func decideTwo(_ touches: [Touch]) {
    guard touches.count == 2 else { return }
    let travel = max(distance(start[0], touches[0]), distance(start[1], touches[1]))
    if travel < decideAfter { return }
    let before = distance(start[0], start[1])
    let now = distance(touches[0], touches[1])
    let scale = before > 0 ? now / before : 1
    let along = hypot(middleX(touches) - middleX(start), middleY(touches) - middleY(start))
    let pinches = scale > pinchScale || scale <= 1 / pinchScale || abs(now - before) > pinchLean * along
    mode = pinches ? .pinch : .scroll
    // What the fingers did until now was for finding out.
    last = touches
    if pinches { start = touches }
    actions?.dragStarted()
  }

  private func follow(_ touches: [Touch], time: Double) {
    switch mode {
    case .scroll:
      // The middle of more fingers is somewhere else, which is no movement.
      if touches.count != last.count { return }
      let distance = middleY(touches) - middleY(last)
      let took = time - lastTime
      if took >= stillMilliseconds {
        velocity = 0
      } else if took > 0 {
        let speed = distance / CGFloat(took)
        velocity = velocity == 0 ? speed : velocity * 0.35 + speed * 0.65
      }
      if distance != 0 { actions?.scrolled(distance) }
    case .pan: actions?.panned(touches[0].x - last[0].x)
    case .pinch: if touches.count == 2 { actions?.scaled(distance(touches[0], touches[1]) / max(1, distance(start[0], start[1]))) }
    case .select: if touches[0] != last[0] { actions?.selectionMoved(x: touches[0].x, y: touches[0].y) }
    case .handle: actions?.handleMoved(handle, x: touches[0].x, y: touches[0].y)
    default: break
    }
  }

  /// The first finger that goes up ends what all of them did.
  func ended(_ touch: Touch, time: Double) {
    let was = mode
    mode = .none
    switch was {
    case .undecided: actions?.tapped(x: touch.x, y: touch.y)
    case .scroll: if time - lastTime < stillMilliseconds && abs(velocity) >= flingSpeed { actions?.flung(velocity) }
    case .swipe:
      let x = touch.x - start[0].x
      if abs(x) >= swipeDistance && abs(x) > abs(touch.y - start[0].y) { actions?.swiped(forward: x < 0) }
    case .pinch: actions?.scaleEnded()
    case .select, .handle: actions?.selectionEnded()
    case .none, .system, .pan, .two: break
    }
  }

  func cancelled() {
    let was = mode
    mode = .none
    if was == .pinch { actions?.scaleEnded() }
    if was == .select || was == .handle { actions?.selectionEnded() }
  }

  private func distance(_ a: Touch, _ b: Touch) -> CGFloat { hypot(a.x - b.x, a.y - b.y) }
  private func middleX(_ touches: [Touch]) -> CGFloat { touches.reduce(0) { $0 + $1.x } / CGFloat(touches.count) }
  private func middleY(_ touches: [Touch]) -> CGFloat { touches.reduce(0) { $0 + $1.y } / CGFloat(touches.count) }
}

/// Turns distances into the rows the host scrolls by: whole rows, in messages that do not pile up.
struct ScrollMeter {
  private static let interval = 33.0
  private static let mostRows: CGFloat = 10
  private static let backlog: CGFloat = 120

  private var rows: CGFloat = 0
  private var sentAt: Double?

  /// `distance` in rows; down, which shows earlier output, is positive.
  mutating func add(_ distance: CGFloat) {
    rows = min(max(rows - distance, -Self.backlog), Self.backlog)
  }

  /// The rows to send now, or 0.
  mutating func take(_ time: Double) -> Int {
    if wait(time) > 0 { return 0 }
    let whole = min(max(rows.rounded(.towardZero), -Self.mostRows), Self.mostRows)
    if whole != 0 {
      rows -= whole
      sentAt = time
    }
    return Int(whole)
  }

  /// How long what is left has to wait, or nil if there is nothing to send.
  func waitFor(_ time: Double) -> Double? { abs(rows) < 1 ? nil : wait(time) }

  private func wait(_ time: Double) -> Double { sentAt.map { max(0, $0 + Self.interval - time) } ?? 0 }

  mutating func clear() { rows = 0 }
}
