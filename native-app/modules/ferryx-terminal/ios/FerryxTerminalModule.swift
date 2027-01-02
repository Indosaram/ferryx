import ExpoModulesCore
import UIKit

struct ThemeProp: Record {
  @Field var foreground: UIColor = .white
  @Field var background: UIColor = .black
  @Field var cursor: UIColor = .white
  @Field var selection: UIColor = .gray
  @Field var match: UIColor = .yellow
  @Field var currentMatch: UIColor = .yellow
}

struct MatchProp: Record {
  @Field var row = 0
  @Field var text = ""
  @Field var startCol = 0
  @Field var endCol = 0
}

struct FoundProp: Record {
  @Field var matches: [MatchProp] = []
  /// The row in view of the match the person is at, and its first column.
  @Field var row: Int?
  @Field var startCol: Int?
}

public class FerryxTerminalModule: Module {
  public func definition() -> ModuleDefinition {
    Name("FerryxTerminal")

    OnCreate { PastedImages.clear() }

    AsyncFunction("copy") { (text: String) in UIPasteboard.general.string = text }.runOnQueue(.main)
    AsyncFunction("readImage") { (token: String, offset: Int, length: Int) in try PastedImages.read(token, offset: offset, length: length) }
    AsyncFunction("discardImage") { (token: String) in PastedImages.discard(token) }

    View(TerminalView.self) {
      Events("onInput", "onPaste", "onPasteImage", "onGeometryChange", "onTap", "onScroll", "onSwipe", "onFontSize", "onModes")

      Prop("fontSize") { (view: TerminalView, size: Double) in view.setFontSize(size) }
      Prop("optionAsMeta") { (view: TerminalView, meta: Bool?) in view.optionAsMeta = meta ?? false }
      Prop("theme") { (view: TerminalView, theme: ThemeProp) in
        view.setTheme(Theme(
          foreground: theme.foreground.cgColor, background: theme.background.cgColor, cursor: theme.cursor.cgColor,
          selection: theme.selection.cgColor, match: theme.match.cgColor, currentMatch: theme.currentMatch.cgColor
        ))
      }
      Prop("fontFamilies") { (view: TerminalView, families: [String]?) in view.setFontFamilies(families ?? []) }
      Prop("keepAwake") { (view: TerminalView, awake: Bool?) in view.keepAwake = awake ?? false }
      Prop("menuLabels") { (view: TerminalView, labels: [String: String]?) in view.menuLabels = labels ?? [:] }
      Prop("found") { (view: TerminalView, found: FoundProp?) in
        view.setMatches(
          (found?.matches ?? []).map { Match(row: $0.row, text: $0.text, first: $0.startCol, last: $0.endCol) },
          current: found.flatMap { found in found.row.flatMap { row in found.startCol.map { Cell(row: row, column: $0) } } }
        )
      }

      AsyncFunction("applyFrame") { (view: TerminalView, frame: String, promise: Promise) in view.applyFrame(frame, promise) }
      AsyncFunction("reset") { (view: TerminalView) in view.reset() }
      AsyncFunction("send") { (view: TerminalView, text: String) in view.press(text) }
      AsyncFunction("focus") { (view: TerminalView) in _ = view.becomeFirstResponder() }
      AsyncFunction("blur") { (view: TerminalView) in _ = view.resignFirstResponder() }
      AsyncFunction("copyScreen") { (view: TerminalView) in view.copyScreen() }
      AsyncFunction("pasteClipboard") { (view: TerminalView) in view.pasteClipboard() }
      AsyncFunction("find") { (view: TerminalView, query: String) in
        view.find(query).map { ["row": $0.row, "text": $0.text, "startCol": $0.first, "endCol": $0.last] as [String: Any] }
      }
    }

    View(LineKeys.self) { Events("onLineBreak") }
  }
}
