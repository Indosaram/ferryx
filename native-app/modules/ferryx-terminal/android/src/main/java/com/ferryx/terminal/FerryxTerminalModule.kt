package com.ferryx.terminal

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
}

class FerryxTerminalModule : Module() {
  override fun definition() = ModuleDefinition {
    Name("FerryxTerminal")

    View(TerminalView::class) {
      Events("onInput", "onPaste", "onGeometryChange")

      Prop("fontSize") { view: TerminalView, size: Float -> view.setFontSize(size) }
      Prop("theme") { view: TerminalView, theme: ThemeProp ->
        view.setTheme(
          Theme(
            foreground = ColorCompat.toArgb(theme.foreground),
            background = ColorCompat.toArgb(theme.background),
            cursor = ColorCompat.toArgb(theme.cursor)
          )
        )
      }

      AsyncFunction("applyFrame") Coroutine { view: TerminalView, frame: String -> view.applyFrame(frame) }
      AsyncFunction("reset") { view: TerminalView -> view.reset() }
      AsyncFunction("send") { view: TerminalView, text: String -> view.press(text) }
      AsyncFunction("focus") { view: TerminalView -> view.showKeyboard() }
      AsyncFunction("blur") { view: TerminalView -> view.hideKeyboard() }
    }
  }
}
