package com.ferryx.terminal

import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.graphics.Color
import expo.modules.kotlin.functions.Coroutine
import expo.modules.kotlin.modules.Module
import expo.modules.kotlin.modules.ModuleDefinition
import expo.modules.kotlin.records.Field
import expo.modules.kotlin.records.Record
import expo.modules.kotlin.types.ColorCompat

internal class ThemeProp : Record {
  @Field val foreground: Color = ColorCompat.valueOf(Color.WHITE)
  @Field val background: Color = ColorCompat.valueOf(Color.BLACK)
  @Field val cursor: Color = ColorCompat.valueOf(Color.WHITE)
  @Field val selection: Color = ColorCompat.valueOf(Color.GRAY)
  @Field val match: Color = ColorCompat.valueOf(Color.YELLOW)
  @Field val currentMatch: Color = ColorCompat.valueOf(Color.YELLOW)
}

internal class MatchProp : Record {
  @Field val row: Int = 0
  @Field val text: String = ""
  @Field val startCol: Int = 0
  @Field val endCol: Int = 0
}

internal class FoundProp : Record {
  @Field val matches: List<MatchProp> = emptyList()
  /** The row in view of the match the person is at, and its first column. */
  @Field val row: Int? = null
  @Field val startCol: Int? = null
}

internal fun copy(context: Context, text: String) {
  val clipboard = context.getSystemService(Context.CLIPBOARD_SERVICE) as ClipboardManager
  clipboard.setPrimaryClip(ClipData.newPlainText("", text))
}

class FerryxTerminalModule : Module() {
  override fun definition() = ModuleDefinition {
    Name("FerryxTerminal")

    OnCreate { appContext.reactContext?.let(PastedImages::clear) }

    AsyncFunction("copy") { text: String -> copy(requireNotNull(appContext.reactContext), text) }
    AsyncFunction("readImage") { token: String, offset: Double, length: Int -> PastedImages.read(token, offset.toLong(), length) }
    AsyncFunction("discardImage") { token: String -> PastedImages.discard(token) }

    View(TerminalView::class) {
      Events("onInput", "onPaste", "onPasteImage", "onGeometryChange", "onTap", "onScroll", "onSwipe", "onFontSize", "onModes")

      OnViewDestroys { view: TerminalView -> view.dispose() }

      Prop("fontSize") { view: TerminalView, size: Float -> view.setFontSize(size) }
      Prop("theme") { view: TerminalView, theme: ThemeProp ->
        view.setTheme(
          Theme(
            foreground = ColorCompat.toArgb(theme.foreground),
            background = ColorCompat.toArgb(theme.background),
            cursor = ColorCompat.toArgb(theme.cursor),
            selection = ColorCompat.toArgb(theme.selection),
            match = ColorCompat.toArgb(theme.match),
            currentMatch = ColorCompat.toArgb(theme.currentMatch)
          )
        )
      }
      Prop("fontFamilies") { view: TerminalView, families: List<String>? -> view.setFontFamilies(families.orEmpty()) }
      Prop("keepAwake") { view: TerminalView, awake: Boolean? -> view.keepScreenOn = awake == true }
      Prop("menuLabels") { view: TerminalView, labels: Map<String, String>? -> view.menuLabels = labels.orEmpty() }
      Prop("found") { view: TerminalView, found: FoundProp? ->
        view.setMatches(
          found?.matches.orEmpty().map { Match(it.row, it.text, it.startCol, it.endCol) },
          found?.row?.let { row -> found.startCol?.let { Cell(row, it) } }
        )
      }

      AsyncFunction("applyFrame") Coroutine { view: TerminalView, frame: String -> view.applyFrame(frame) }
      AsyncFunction("reset") { view: TerminalView -> view.reset() }
      AsyncFunction("send") { view: TerminalView, text: String -> view.press(text) }
      AsyncFunction("focus") { view: TerminalView -> view.showKeyboard() }
      AsyncFunction("blur") { view: TerminalView -> view.hideKeyboard() }
      AsyncFunction("copyScreen") { view: TerminalView -> view.copyScreen() }
      AsyncFunction("pasteClipboard") { view: TerminalView -> view.pasteClipboard() }
      AsyncFunction("find") { view: TerminalView, query: String ->
        view.find(query).map { mapOf("row" to it.row, "text" to it.text, "startCol" to it.first, "endCol" to it.last) }
      }
    }

    View(LineKeys::class) { Events("onLineBreak") }
  }
}
