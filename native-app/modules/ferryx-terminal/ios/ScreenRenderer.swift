import CoreText
import UIKit

struct Theme: Equatable {
  let foreground: CGColor
  let background: CGColor
  let cursor: CGColor
}

/// Draws a `Screen` on a grid of whole pixels, with the rules of the Android renderer.
final class ScreenRenderer {
  var theme = Theme(foreground: UIColor.white.cgColor, background: UIColor.black.cgColor, cursor: UIColor.white.cgColor) {
    didSet { if theme != oldValue { rows.removeAll() } }
  }

  private(set) var cellWidth: CGFloat = 1
  private(set) var cellHeight: CGFloat = 1

  private var baseline: CGFloat = 0
  private var fonts: [UIFont] = []
  /// Stretches the font's letters, whose width is a fraction of a pixel, to exactly one cell.
  private var letterScale: CGFloat = 1

  private struct Glyphs {
    let line: CTLine
    let x: CGFloat
    let scale: CGFloat
  }

  /// The laid out text of each row, so that a row that stays the same is not laid out again.
  private var rows: [Int: [Glyphs]] = [:]

  func setTextSize(_ size: CGFloat, scale: CGFloat) {
    let regular = UIFont.monospacedSystemFont(ofSize: size, weight: .regular)
    let bold = UIFont.monospacedSystemFont(ofSize: size, weight: .bold)
    fonts = [regular, bold, italic(regular), italic(bold)]
    let letter = width(of: CTLineCreateWithAttributedString(NSAttributedString(string: "0", attributes: [.font: regular])))
    cellWidth = max(1, (letter * scale).rounded()) / scale
    cellHeight = max(1, (size * scale).rounded()) / scale
    letterScale = cellWidth / letter
    // As CSS places text in a line as high as the font size: with equal parts of the font cut off.
    baseline = (cellHeight + regular.ascender + regular.descender) / 2
    rows.removeAll()
  }

  /// Forgets the layout of rows whose content changed.
  func invalidate(rows changed: some Sequence<Int>) {
    for row in changed { rows[row] = nil }
  }

  func invalidateAll() {
    rows.removeAll()
  }

  /// How much of the top is out of view when the keyboard leaves less room than the screen needs: as much as shows the cursor.
  func hiddenHeight(_ screen: Screen, height: CGFloat) -> CGFloat {
    max(0, CGFloat(screen.cursor.row + 1) * cellHeight - height)
  }

  /// Draws the part of `screen` inside `dirty`, and `pending` at the cursor: what the keyboard is still composing.
  func draw(_ context: CGContext, bounds: CGRect, dirty: CGRect, screen: Screen?, pending: String, cursorShown: Bool) {
    context.setFillColor(theme.background)
    context.fill(dirty)
    // Typing before the first frame is shown too, at the top left.
    guard let screen else {
      if !pending.isEmpty { drawPending(context, pending, at: Cursor(column: 0, row: 0, visible: false, blinking: false, style: .bar)) }
      return
    }
    context.saveGState()
    let hidden = hiddenHeight(screen, height: bounds.height)
    context.translateBy(x: 0, y: -hidden)
    let first = max(0, Int((dirty.minY + hidden) / cellHeight) - 1)
    let last = min(screen.lines.count, Int((dirty.maxY + hidden) / cellHeight) + 2)
    if first < last {
      for row in first..<last { drawBackgrounds(context, screen.lines[row], row: row) }
      for row in first..<last { drawRow(context, screen.lines[row], row: row) }
    }
    if cursorShown && screen.cursor.visible { drawCursor(context, screen.cursor) }
    if !pending.isEmpty { drawPending(context, pending, at: screen.cursor) }
    context.restoreGState()
  }

  private func drawBackgrounds(_ context: CGContext, _ runs: [Run], row: Int) {
    for run in runs {
      let color = run.inverse ? color(run.foreground, or: theme.foreground) : run.background.map(cgColor)
      if let color { fill(context, column: run.column, row: row, cells: run.cells, color) }
    }
  }

  private func drawRow(_ context: CGContext, _ runs: [Run], row: Int) {
    let glyphs = rows[row] ?? layout(runs)
    rows[row] = glyphs
    draw(context, glyphs, row: row)
    for run in runs where run.underline { drawUnderline(context, run, row: row) }
  }

  private func draw(_ context: CGContext, _ glyphs: [Glyphs], row: Int) {
    let y = CGFloat(row) * cellHeight + baseline
    for glyph in glyphs {
      // UIKit's context grows downwards, Core Text's letters upwards.
      context.textMatrix = CGAffineTransform(scaleX: glyph.scale, y: -1)
      context.textPosition = CGPoint(x: glyph.x, y: y)
      CTLineDraw(glyph.line, context)
    }
  }

  private func layout(_ runs: [Run]) -> [Glyphs] {
    var glyphs: [Glyphs] = []
    for run in runs {
      let font = fonts[(run.bold ? 1 : 0) + (run.italic ? 2 : 0)]
      let color = run.inverse ? self.color(run.background, or: theme.background) : self.color(run.foreground, or: theme.foreground)
      for span in run.spans {
        let ascii = span.text.utf8.count == span.cells && span.text.utf8.allSatisfy { $0 < 0x7F }
        if ascii && span.text.allSatisfy({ $0 == " " }) { continue }
        let line = CTLineCreateWithAttributedString(NSAttributedString(string: span.text, attributes: [
          .font: font,
          NSAttributedString.Key(kCTForegroundColorAttributeName as String): color
        ]))
        let left = CGFloat(span.column) * cellWidth
        if ascii {
          glyphs.append(Glyphs(line: line, x: left, scale: letterScale))
          continue
        }
        let natural = width(of: line)
        let room = CGFloat(span.cells) * cellWidth
        let first = span.text.unicodeScalars.first!.value
        // Lines and blocks have to touch those in the next cell.
        if natural > room || (natural > 0 && (0x2500...0x259F).contains(first)) {
          glyphs.append(Glyphs(line: line, x: left, scale: room / natural))
        } else {
          glyphs.append(Glyphs(line: line, x: left + (room - natural) / 2, scale: 1))
        }
      }
    }
    return glyphs
  }

  private func drawUnderline(_ context: CGContext, _ run: Run, row: Int) {
    let color = run.inverse ? self.color(run.background, or: theme.background) : self.color(run.foreground, or: theme.foreground)
    let thickness = max(1, cellHeight / 14)
    let top = min(baseline + cellHeight * 0.1, cellHeight - thickness)
    context.setFillColor(color)
    context.fill(CGRect(x: CGFloat(run.column) * cellWidth, y: CGFloat(row) * cellHeight + top, width: CGFloat(run.cells) * cellWidth, height: thickness))
  }

  private func drawCursor(_ context: CGContext, _ cursor: Cursor) {
    let cell = CGRect(x: CGFloat(cursor.column) * cellWidth, y: CGFloat(cursor.row) * cellHeight, width: cellWidth, height: cellHeight)
    context.setFillColor(theme.cursor)
    switch cursor.style {
    case .bar:
      context.fill(CGRect(x: cell.minX, y: cell.minY, width: max(1, cellWidth * 0.12), height: cell.height))
    case .underline:
      let height = max(1, cellHeight * 0.12)
      context.fill(CGRect(x: cell.minX, y: cell.maxY - height, width: cell.width, height: height))
    case .block:
      context.setFillColor(theme.cursor.copy(alpha: 0.5)!)
      context.fill(cell)
    case .blockHollow:
      let line = max(1, cellWidth / 10)
      context.setStrokeColor(theme.cursor)
      context.stroke(cell.insetBy(dx: line / 2, dy: line / 2), width: line)
    }
  }

  private func drawPending(_ context: CGContext, _ pending: String, at cursor: Cursor) {
    let spans = layoutCells(pending, cells: nil, column: cursor.column)
    let run = Run(spans: spans, column: cursor.column, cells: spans.reduce(0) { $0 + $1.cells }, attributes: 4)
    fill(context, column: run.column, row: cursor.row, cells: run.cells, theme.background)
    draw(context, layout([run]), row: cursor.row)
    drawUnderline(context, run, row: cursor.row)
  }

  private func fill(_ context: CGContext, column: Int, row: Int, cells: Int, _ color: CGColor) {
    context.setFillColor(color)
    context.fill(CGRect(x: CGFloat(column) * cellWidth, y: CGFloat(row) * cellHeight, width: CGFloat(cells) * cellWidth, height: cellHeight))
  }

  private func color(_ color: RGB?, or themed: CGColor) -> CGColor {
    color.map(cgColor) ?? themed
  }

  private func cgColor(_ color: RGB) -> CGColor {
    UIColor(red: CGFloat(color.red) / 255, green: CGFloat(color.green) / 255, blue: CGFloat(color.blue) / 255, alpha: 1).cgColor
  }

  private func italic(_ font: UIFont) -> UIFont {
    guard let descriptor = font.fontDescriptor.withSymbolicTraits(font.fontDescriptor.symbolicTraits.union(.traitItalic)) else { return font }
    return UIFont(descriptor: descriptor, size: font.pointSize)
  }

  private func width(of line: CTLine) -> CGFloat {
    CGFloat(CTLineGetTypographicBounds(line, nil, nil, nil))
  }
}
