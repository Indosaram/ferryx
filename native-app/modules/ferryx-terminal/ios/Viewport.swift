import CoreGraphics

/// Which part of the screen the view shows. A screen that is higher than the view, as while the
/// keyboard is open, follows the cursor until someone drags it. The same as Viewport.kt.
struct Viewport {
  private(set) var left: CGFloat = 0
  private var draggedTop: CGFloat?

  func top(_ screen: Screen, height: CGFloat, cellHeight: CGFloat) -> CGFloat {
    let most = most(screen.rows, cellHeight, height)
    return draggedTop.map { min($0, most) } ?? followed(screen, height, cellHeight)
  }

  private func followed(_ screen: Screen, _ height: CGFloat, _ cellHeight: CGFloat) -> CGFloat {
    min(most(screen.rows, cellHeight, height), max(0, CGFloat(screen.cursor.row + 1) * cellHeight - height))
  }

  /// Moves the content by `distance`; returns what of it there was no room for.
  mutating func dragDown(_ distance: CGFloat, _ screen: Screen, height: CGFloat, cellHeight: CGFloat) -> CGFloat {
    let before = top(screen, height: height, cellHeight: cellHeight)
    let after = min(max(before - distance, 0), most(screen.rows, cellHeight, height))
    draggedTop = after == followed(screen, height, cellHeight) ? nil : after
    return distance - (before - after)
  }

  func pansSideways(_ screen: Screen, width: CGFloat, cellWidth: CGFloat) -> Bool { most(screen.cols, cellWidth, width) > 0 }

  mutating func dragSideways(_ distance: CGFloat, _ screen: Screen, width: CGFloat, cellWidth: CGFloat) {
    left = min(max(left - distance, 0), most(screen.cols, cellWidth, width))
  }

  /// After the view, the letters or the screen changed their size.
  mutating func fit(_ screen: Screen?, in size: CGSize, cellWidth: CGFloat, cellHeight: CGFloat) {
    if screen.map({ most($0.rows, cellHeight, size.height) == 0 }) ?? true { follow() }
    left = screen.map { min(left, most($0.cols, cellWidth, size.width)) } ?? 0
  }

  /// Shows the cursor again.
  mutating func follow() { draggedTop = nil }

  private func most(_ count: Int, _ cell: CGFloat, _ room: CGFloat) -> CGFloat { max(0, CGFloat(count) * cell - room) }
}
